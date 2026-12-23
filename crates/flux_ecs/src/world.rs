//! The world: entities, components and resources, and what may be done to
//! them with exclusive access.

mod deferred;

pub use deferred::DeferredWorld;

use crate::bundle::{Bundle, BundleId};
use crate::command::CommandQueue;
use crate::component::{Component, ComponentId, Hook, Hooks, WritesInPlace};
use crate::entity::Entity;
use crate::event::Events;
use crate::hash::FastMap;
use crate::query::{QueryData, QueryFilter, QueryState};
use crate::relation::{OnTargetDespawn, Relation};
use crate::resource::{Resource, Resources};
use crate::structure::{Replaced, Structure};
use crate::tick::{Mut, Run, Tick};
use std::sync::atomic::{AtomicU64, Ordering};

/// Tells worlds apart, so that nothing prepared for one is used on another.
#[derive(Copy, Clone, PartialEq, Eq, Debug)]
pub struct WorldId(u64);

impl WorldId {
    fn next() -> Self {
        static NEXT: AtomicU64 = AtomicU64::new(0);
        Self(NEXT.fetch_add(1, Ordering::Relaxed))
    }
}

/// How deep reactions may trigger further reactions before it is taken for a
/// loop.
const MAX_REACTION_DEPTH: u32 = 64;

/// Entities with their components, and resources.
///
/// ```
/// use flux_ecs::{Component, World};
///
/// #[derive(Component, Debug, PartialEq)]
/// struct Health(u32);
///
/// #[derive(Component)]
/// struct Name(&'static str);
///
/// let mut world = World::new();
/// let player = world.spawn((Name("player"), Health(100)));
/// world.get_mut::<Health>(player).unwrap().0 -= 30;
/// assert_eq!(world.get::<Health>(player), Some(&Health(70)));
///
/// for (name, health) in &mut world.query::<(&Name, &Health)>().on(&mut world) {
///     println!("{} has {} health", name.0, health.0);
/// }
/// ```
pub struct World {
    id: WorldId,
    /// What hooks recorded while an operation was under way.
    queue: CommandQueue,
    reaction_depth: u32,
    /// Stamped on writes. Moves on whenever a reader runs, so that whatever
    /// is written afterwards is new to it.
    tick: Tick,
    // Fields drop in order: components may refer to resources, such as the
    // allocator their memory came from.
    pub(crate) structure: Structure,
    pub(crate) resources: Resources,
    /// Ends the frame of every event type in use.
    end_frame: Vec<fn(&mut Self)>,
}

impl Default for World {
    fn default() -> Self {
        Self::new()
    }
}

/// # Entities
impl World {
    #[must_use]
    pub fn new() -> Self {
        Self {
            id: WorldId::next(),
            queue: CommandQueue::default(),
            reaction_depth: 0,
            tick: Tick::ZERO.after(1),
            structure: Structure::default(),
            resources: Resources::default(),
            end_frame: Vec::new(),
        }
    }

    pub(crate) const fn id(&self) -> WorldId {
        self.id
    }

    /// Creates an entity with the bundle's components.
    pub fn spawn<B: Bundle>(&mut self, bundle: B) -> Entity {
        let id = self.structure.register_bundle::<B>();
        let mut spawned = None;
        let bundle = std::iter::once(bundle);
        self.structure
            .spawn(id, bundle, self.tick, |entity| spawned = Some(entity));
        let entity = spawned.expect("one entity per bundle");
        self.arrived(id, &[entity], Replaced::default());
        entity
    }

    /// Creates an entity per bundle, faster than one [`spawn`](Self::spawn)
    /// at a time. Hooks see all of them at once.
    pub fn spawn_batch<B: Bundle>(&mut self, bundles: impl IntoIterator<Item = B>) -> Vec<Entity> {
        let id = self.structure.register_bundle::<B>();
        let bundles = bundles.into_iter();
        let mut entities = Vec::with_capacity(bundles.size_hint().0);
        self.structure
            .spawn(id, bundles, self.tick, |entity| entities.push(entity));
        self.arrived(id, &entities, Replaced::default());
        entities
    }

    /// Makes room for `count` more entities with exactly the components of
    /// `B`, so that spawning them does not have to grow storage.
    pub fn reserve<B: Bundle>(&mut self, count: usize) {
        let id = self.structure.register_bundle::<B>();
        self.structure.reserve(id, count);
    }

    /// Destroys `entity` and its components. Relations to it end as
    /// [`Relation::ON_TARGET_DESPAWN`] says, sources first.
    ///
    /// Returns false if it was dead already.
    pub fn despawn(&mut self, entity: Entity) -> bool {
        if !self.is_alive(entity) {
            return false;
        }
        let relations = self.structure.relations();
        if relations
            .iter()
            .all(|relation| relation.links.sources(entity).is_empty())
        {
            self.despawn_one(entity);
        } else {
            self.despawn_with_sources(entity);
        }
        self.react();
        true
    }

    fn despawn_with_sources(&mut self, entity: Entity) {
        let mut doomed = vec![entity];
        let mut seen: FastMap<Entity, ()> = FastMap::default();
        seen.insert(entity, ());
        let mut unlinked = Vec::new();
        let mut next = 0;
        while let Some(&target) = doomed.get(next) {
            next += 1;
            for relation in self.structure.relations() {
                let sources = relation.links.sources(target);
                match relation.kind.on_target_despawn {
                    OnTargetDespawn::Despawn => doomed.extend(
                        sources
                            .iter()
                            .filter(|&&source| seen.insert(source, ()).is_none()),
                    ),
                    OnTargetDespawn::Unlink => {
                        unlinked.extend(sources.iter().map(|&source| (source, relation.id)));
                    }
                }
            }
        }
        for (source, relation) in unlinked {
            if !seen.contains_key(&source) {
                self.remove_component(source, relation);
            }
        }
        for &entity in doomed.iter().rev() {
            self.despawn_one(entity);
        }
    }

    fn despawn_one(&mut self, entity: Entity) {
        let structure = &self.structure;
        if let Some(at) = structure.entities.location(entity) {
            let mut leaving = structure.tables.get(at.table).on_remove().to_vec();
            leaving.extend(structure.sparse_of(entity));
            for id in leaving {
                self.call_hook(id, &[entity], |hooks| hooks.on_remove);
            }
        }
        self.structure.despawn(entity);
    }

    #[must_use]
    pub fn is_alive(&self, entity: Entity) -> bool {
        self.structure.entities.is_alive(entity)
    }

    /// The number of living entities.
    #[must_use]
    pub const fn len(&self) -> usize {
        self.structure.entities.len()
    }

    #[must_use]
    pub const fn is_empty(&self) -> bool {
        self.len() == 0
    }

    /// The names of `entity`'s components, for debugging.
    pub fn component_names(&self, entity: Entity) -> impl Iterator<Item = &'static str> {
        let ids = self.structure.components_of(entity);
        ids.map(|id| self.structure.components.info(id).name)
    }
}

/// # Components
impl World {
    /// Adds the bundle's components to `entity`, replacing those it has.
    ///
    /// Returns false, and drops the bundle, if the entity is dead.
    pub fn insert<B: Bundle>(&mut self, entity: Entity, bundle: B) -> bool {
        if !self.is_alive(entity) {
            return false;
        }
        let id = self.structure.register_bundle::<B>();
        let replaced = self.structure.insert(entity, id, bundle, self.tick);
        self.arrived(id, &[entity], replaced);
        true
    }

    /// Removes and drops those of the bundle's components that `entity` has.
    ///
    /// Returns false if the entity is dead.
    pub fn remove<B: Bundle>(&mut self, entity: Entity) -> bool {
        if !self.is_alive(entity) {
            return false;
        }
        let id = self.structure.register_bundle::<B>();
        self.departing(entity, id);
        self.structure.remove(entity, id);
        self.react();
        true
    }

    /// Removes `entity`'s `T` and returns it.
    pub fn take<T: Component>(&mut self, entity: Entity) -> Option<T> {
        let id = self.structure.register::<T>();
        self.structure.find(entity, id)?;
        let bundle = self.structure.register_bundle::<T>();
        self.departing(entity, bundle);
        let value = self.structure.take(entity, id, bundle);
        self.react();
        value
    }

    fn remove_component(&mut self, entity: Entity, id: ComponentId) {
        let structure = &mut self.structure;
        let bundle = structure.bundles.register_single(id, &structure.components);
        self.departing(entity, bundle);
        self.structure.remove(entity, bundle);
    }

    #[must_use]
    pub fn get<T: Component>(&self, entity: Entity) -> Option<&T> {
        let id = self.structure.components.get::<T>()?;
        let (table, column, row) = self.structure.find(entity, id)?;
        // SAFETY: the row exists, the column holds `T`s, and every writer
        // needs the world mutably.
        Some(unsafe { &*table.column(column).ptr(row).cast::<T>() })
    }

    /// Mutable access to `entity`'s `T`: a `&mut T`, or a [`Mut`] if `T` is
    /// tracked.
    pub fn get_mut<T: Component<Writes: WritesInPlace>>(
        &mut self,
        entity: Entity,
    ) -> Option<<T::Writes as WritesInPlace>::Mut<'_, T>> {
        let id = self.structure.components.get::<T>()?;
        let (table, column, row) = self.structure.find(entity, id)?;
        let column = table.column(column);
        if !<T::Writes as crate::component::Writes>::TRACKS_ROWS {
            column.set_changed(row, self.tick);
        }
        // SAFETY: the row exists, the column holds `T`s, and the world is
        // borrowed mutably.
        let value = unsafe { &mut *column.ptr(row).cast::<T>() };
        let run = Run {
            last: Tick::ZERO,
            this: self.tick,
        };
        Some(T::Writes::wrap(value, || column.stamp(row, run)))
    }

    #[must_use]
    pub fn has<T: Component>(&self, entity: Entity) -> bool {
        self.get::<T>(entity).is_some()
    }

    /// The entities whose `R` points at `target`, in no particular order.
    #[must_use]
    pub fn sources<R: Relation>(&self, target: Entity) -> &[Entity] {
        let links = self
            .structure
            .components
            .get::<R>()
            .and_then(|id| self.structure.links(id));
        links.map_or(&[], |links| links.sources(target))
    }
}

/// # Resources and events
impl World {
    /// Stores the world's `T`, and returns the one it replaces.
    pub fn insert_resource<T: Resource>(&mut self, value: T) -> Option<T> {
        self.resources.insert(value, self.tick)
    }

    pub fn remove_resource<T: Resource>(&mut self) -> Option<T> {
        self.resources.remove()
    }

    #[must_use]
    pub fn resource<T: Resource>(&self) -> Option<&T> {
        let id = self.resources.get_id::<T>()?;
        // SAFETY: every writer needs the world mutably.
        unsafe { self.resources.get(id) }.map(|(value, _)| value)
    }

    pub fn resource_mut<T: Resource>(&mut self) -> Option<Mut<'_, T>> {
        let id = self.resources.get_id::<T>()?;
        let run = Run {
            last: Tick::ZERO,
            this: self.tick,
        };
        // SAFETY: the world is borrowed mutably.
        let (value, ticks) = unsafe { self.resources.get_mut(id) }?;
        Some(Mut::new(
            value,
            crate::tick::Stamp {
                own: ticks,
                block: None,
                run,
            },
        ))
    }

    /// Sends an event to every [`EventReader`](crate::EventReader).
    pub fn send_event<E: Send + Sync + 'static>(&mut self, event: E) {
        self.events().send(event);
    }

    /// The events of type `E`, set up on first use.
    pub(crate) fn events<E: Send + Sync + 'static>(&mut self) -> &mut Events<E> {
        if self.resource::<Events<E>>().is_none() {
            self.insert_resource(Events::<E>::default());
            self.end_frame.push(|world| world.events::<E>().end_frame());
        }
        let events = self.resource_mut::<Events<E>>().expect("inserted above");
        events.into_inner()
    }

    /// Marks the end of a frame: events sent before the previous call are
    /// dropped, read or not. Call it once per frame.
    pub fn end_frame(&mut self) {
        for index in 0..self.end_frame.len() {
            self.end_frame[index](self);
        }
    }
}

/// # Queries
impl World {
    /// Prepares a query. Keep the result to use it again: preparing costs
    /// more than running.
    pub fn query<D: QueryData>(&mut self) -> QueryState<D> {
        QueryState::new(self)
    }

    /// [`query`](Self::query) with a filter.
    pub fn query_filtered<D: QueryData, F: QueryFilter>(&mut self) -> QueryState<D, F> {
        QueryState::new(self)
    }

    /// Reserves the next `count` ticks for readers and returns the first.
    pub(crate) const fn advance(&mut self, count: usize) -> Tick {
        let first = self.tick;
        self.tick = first.after(count as u64);
        first
    }
}

/// # Reactions
impl World {
    /// Links relations and calls hooks after `entities` received bundle `id`,
    /// then applies what the hooks recorded.
    fn arrived(&mut self, id: BundleId, entities: &[Entity], replaced: Replaced) {
        if !self.structure.bundles.info(id).reactive {
            return;
        }
        let components = self.structure.bundles.info(id).components.clone();
        for &component in &components {
            if let Some(kind) = self.structure.components.info(component).relation {
                for &entity in entities {
                    let target = self.structure.link(entity, component);
                    if !self.is_alive(target) || target == entity {
                        self.target_is_gone(entity, component, target, kind.on_target_despawn);
                    }
                }
            }
        }
        for (position, &component) in components.iter().enumerate() {
            self.call_hook(component, entities, |hooks| {
                if replaced.contains(position) {
                    hooks.on_replace
                } else {
                    hooks.on_add
                }
            });
        }
        self.react();
    }

    /// Queues what would have happened had the target died just now. An
    /// entity that points at itself merely loses the relation.
    fn target_is_gone(
        &mut self,
        source: Entity,
        relation: ComponentId,
        target: Entity,
        policy: OnTargetDespawn,
    ) {
        self.queue.push(move |world| {
            if policy == OnTargetDespawn::Despawn && source != target {
                world.despawn(source);
            } else if world.is_alive(source) {
                world.remove_component(source, relation);
                world.react();
            }
        });
    }

    /// Calls the remove hooks of those components of bundle `id` that
    /// `entity` has.
    fn departing(&mut self, entity: Entity, id: BundleId) {
        if !self.structure.bundles.info(id).reactive {
            return;
        }
        for component in self.structure.bundles.info(id).components.clone() {
            if self.structure.find(entity, component).is_some() {
                self.call_hook(component, &[entity], |hooks| hooks.on_remove);
            }
        }
    }

    fn call_hook(
        &mut self,
        id: ComponentId,
        entities: &[Entity],
        select: impl FnOnce(&Hooks) -> Option<Hook>,
    ) {
        if let Some(hook) = select(&self.structure.components.info(id).hooks) {
            hook(&mut DeferredWorld::new(self), entities);
        }
    }

    /// Applies what hooks recorded during the operation that just completed.
    fn react(&mut self) {
        /// Restores the depth even if a reaction panics.
        struct Nested<'w>(&'w mut World);
        impl Drop for Nested<'_> {
            fn drop(&mut self) {
                self.0.reaction_depth -= 1;
            }
        }

        if self.queue.is_empty() {
            return;
        }
        assert!(
            self.reaction_depth < MAX_REACTION_DEPTH,
            "component hooks keep triggering each other"
        );
        self.reaction_depth += 1;
        let nested = Nested(self);
        let mut queue = std::mem::take(&mut nested.0.queue);
        queue.apply(nested.0);
    }
}
