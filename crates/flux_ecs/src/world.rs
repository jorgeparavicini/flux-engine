//! The world: entities, components and resources, and what may be done to
//! them with exclusive access.

mod deferred;
mod reactions;

pub use deferred::DeferredWorld;
pub use reactions::{ObserverId, WORLD_REPLACED};

use reactions::{Observers, UnderWay};

use crate::bundle::{Bundle, BundleId};
use crate::component::{Component, ComponentId, ComponentInfo, WritesInPlace};
use crate::entity::{Entity, Location, Ties};
use crate::event::Events;
use crate::hash::FastSet;
use crate::query::{QueryData, QueryFilter, QueryState};
use crate::relation::{OnTargetDespawn, Relation};
use crate::resource::{Resource, Resources};
use crate::structure::Structure;
use crate::tick::{Mut, Run, Stamp, Tick};
use std::any::Any;
use std::fmt;
use std::panic::{AssertUnwindSafe, catch_unwind, resume_unwind};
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
    observers: Observers,
    /// Where commands wait to be applied.
    under_way: UnderWay,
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

impl fmt::Debug for World {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "World with {} entities", self.len())
    }
}

/// # Entities
impl World {
    /// An empty world.
    #[must_use]
    pub fn new() -> Self {
        Self {
            id: WorldId::next(),
            observers: Observers::default(),
            under_way: UnderWay::default(),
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
        let mut spawner = self.structure.spawner(id, self.tick);
        let entity = spawner.spawn(spawner.complete(bundle));
        if self.structure.bundles.info(id).is_reactive {
            self.structure.link(entity, id);
            self.reacting(|world| world.arrived_new(id, &[entity]));
        }
        entity
    }

    /// Creates an entity per bundle, faster than one [`spawn`](Self::spawn)
    /// at a time. Hooks and observers are told of all of them at once.
    ///
    /// If the iterator panics, what it yielded before is spawned all the same.
    pub fn spawn_batch<B: Bundle>(&mut self, bundles: impl IntoIterator<Item = B>) -> Vec<Entity> {
        let id = self.structure.register_bundle::<B>();
        let is_reactive = self.structure.bundles.info(id).is_reactive;
        let mut spawner = self.structure.spawner(id, self.tick);
        let bundles = bundles.into_iter();
        if !is_reactive {
            return spawner.spawn_all(bundles);
        }
        // Completed first: user code in between would find entities that
        // nothing has reacted to.
        let mut complete = Vec::with_capacity(bundles.size_hint().0);
        let result = catch_unwind(AssertUnwindSafe(|| {
            bundles.for_each(|bundle| complete.push(spawner.complete(bundle)));
        }));
        spawner.reserve(complete.len());
        let complete = complete.into_iter();
        let entities: Vec<Entity> = complete.map(|bundle| spawner.spawn(bundle)).collect();
        for &entity in &entities {
            self.structure.link(entity, id);
        }
        if !entities.is_empty() {
            self.reacting(|world| world.arrived_new(id, &entities));
        }
        result.unwrap_or_else(|panic| resume_unwind(panic));
        entities
    }

    /// Returns memory that storage does not need for the entities there are.
    /// Without this it keeps what it needed at its peak.
    pub fn shrink_to_fit(&mut self) {
        self.structure.shrink_to_fit();
    }

    /// Makes room for `count` more entities with exactly the components of
    /// `B`, so that spawning them does not have to grow storage.
    pub fn reserve<B: Bundle>(&mut self, count: usize) {
        let id = self.structure.register_bundle::<B>();
        self.structure.spawner(id, self.tick).reserve(count);
    }

    /// Destroys `entity` and its components. Relations to it end as
    /// [`Relation::ON_TARGET_DESPAWN`] says, sources first.
    ///
    /// Returns false if it was dead already.
    pub fn despawn(&mut self, entity: Entity) -> bool {
        let Some((location, ties)) = self.structure.entities.whereabouts(entity) else {
            return false;
        };
        if self.structure.may_react_to_despawn(location, ties) {
            self.reacting(|world| {
                if ties.meet(Ties::TARGET) {
                    world.despawn_with_sources(entity);
                } else {
                    world.despawn_one(entity);
                }
            });
        } else {
            self.structure.despawn(entity);
        }
        true
    }

    fn despawn_with_sources(&mut self, entity: Entity) {
        // Depth first, noting each entity once all its sources are.
        let mut doomed = Vec::new();
        let mut seen = FastSet::default();
        let mut unlinked = Vec::new();
        let mut open = vec![(entity, false)];
        while let Some((target, is_done)) = open.pop() {
            if is_done {
                doomed.push(target);
                continue;
            }
            if !seen.insert(target) {
                continue;
            }
            open.push((target, true));
            for relation in self.structure.relations() {
                let sources = relation.links.sources(target).iter();
                match relation.kind.on_target_despawn {
                    OnTargetDespawn::Despawn => open.extend(sources.map(|&source| (source, false))),
                    OnTargetDespawn::Unlink => {
                        unlinked.extend(sources.map(|&source| (source, relation.id)));
                    }
                }
            }
        }
        // Even those of entities that are about to die, which would outlive
        // their target otherwise.
        for (source, relation) in unlinked {
            self.remove_component(source, relation);
        }
        for entity in doomed {
            self.despawn_one(entity);
        }
    }

    fn despawn_one(&mut self, entity: Entity) {
        for id in self.structure.reacting_to_despawn(entity) {
            self.notify_leaving(id, entity, true);
        }
        if self.structure.entities.ties(entity).meet(Ties::OBSERVED) {
            self.forget_observers_of(entity);
        }
        self.structure.despawn(entity);
    }

    /// Destroys all entities there are now, as [`despawn`](Self::despawn) does.
    /// Resources and observers stay.
    pub fn despawn_all(&mut self) {
        let entities: Vec<Entity> = self.entities().collect();
        self.reacting(|world| {
            for entity in entities {
                world.despawn(entity);
            }
        });
    }

    /// All entities there are, in no particular order, for save files and the
    /// like. To find some of them use a [query](Self::query).
    pub fn entities(&self) -> impl Iterator<Item = Entity> {
        let tables = self.structure.tables.iter_from(0);
        tables.flat_map(|(_, table)| table.entities()).copied()
    }

    /// Whether `entity` exists.
    #[must_use]
    pub fn is_alive(&self, entity: Entity) -> bool {
        self.structure.entities.is_alive(entity)
    }

    /// The number of living entities.
    #[must_use]
    pub const fn len(&self) -> usize {
        self.structure.entities.len()
    }

    /// Whether no entity is alive.
    #[must_use]
    pub const fn is_empty(&self) -> bool {
        self.len() == 0
    }

    /// Everything there is to know about `entity`, for printing. Components show
    /// their values if they ask for it, and their names otherwise. Relations
    /// always show their target.
    ///
    /// ```
    /// use flux_ecs::{Component, World};
    ///
    /// #[derive(Component, Debug)]
    /// #[component(debug)]
    /// struct Health(u32);
    ///
    /// let mut world = World::new();
    /// let player = world.spawn(Health(3));
    /// assert_eq!(format!("{:?}", world.debug(player)), "0v1 {Health(3)}");
    /// ```
    #[must_use]
    pub fn debug(&self, entity: Entity) -> impl fmt::Debug {
        struct Inspected<'w> {
            world: &'w World,
            entity: Entity,
        }
        impl fmt::Debug for Inspected<'_> {
            fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                let Self { world, entity } = self;
                write!(f, "{entity:?} ")?;
                if !world.is_alive(*entity) {
                    return f.write_str("(dead)");
                }
                let mut set = f.debug_set();
                for (info, value) in world.values(*entity) {
                    // SAFETY: `values` yields values of what `info` describes,
                    // and the world stays borrowed.
                    let (printed, target) = unsafe {
                        let printed = (info.debug)(value).map(|value| &*value);
                        (printed, info.relation.map(|kind| kind.target(value)))
                    };
                    match (printed, target) {
                        (Some(value), _) => set.entry(value),
                        (None, Some(target)) => {
                            set.entry(&format_args!("{}({target:?})", info.name))
                        }
                        (None, None) => set.entry(&format_args!("{}", info.name)),
                    };
                }
                set.finish()
            }
        }
        Inspected {
            world: self,
            entity,
        }
    }

    /// `entity`'s components, and where their values are.
    fn values(&self, entity: Entity) -> impl Iterator<Item = (&ComponentInfo, *const u8)> {
        let ids = self.structure.components_of(entity);
        ids.filter_map(move |id| {
            let (column, row) = self.structure.find(entity, id)?;
            // SAFETY: the row exists.
            let value = unsafe { column.ptr(row) };
            Some((self.structure.components.info(id), value.cast_const()))
        })
    }

    /// The names and values of `entity`'s components, whatever they are: for
    /// inspectors, save files and debugging.
    ///
    /// ```
    /// use flux_ecs::{Component, World};
    ///
    /// #[derive(Component)]
    /// struct Name(&'static str);
    ///
    /// let mut world = World::new();
    /// let entity = world.spawn(Name("Ada"));
    /// for (type_name, value) in world.components(entity) {
    ///     let name: &Name = value.downcast_ref().unwrap();
    ///     println!("{type_name}: {}", name.0);
    /// }
    /// ```
    pub fn components(&self, entity: Entity) -> impl Iterator<Item = (&'static str, &dyn Any)> {
        let values = self.values(entity);
        values.map(|(info, value)| {
            // SAFETY: `values` yields values of what `info` describes, and
            // every writer needs the world mutably.
            (info.name, unsafe { &*(info.as_any)(value) })
        })
    }
}

/// # Components
impl World {
    /// Adds the bundle's components to `entity`, replacing those it has.
    ///
    /// Returns false, and drops the bundle, if the entity is dead.
    pub fn insert<B: Bundle>(&mut self, entity: Entity, bundle: B) -> bool {
        let Some(whereabouts) = self.structure.entities.whereabouts(entity) else {
            return false;
        };
        let id = self.structure.register_bundle::<B>();
        // Replaced values are dropped with this, at the very end.
        let mut incoming = self.structure.complete(entity, whereabouts.0, id, bundle);
        if self.structure.bundles.info(id).is_reactive {
            self.reacting(|world| {
                world.leaving(entity, id, false);
                let tick = world.tick;
                let defaults = world
                    .structure
                    .insert(entity, whereabouts, id, &mut incoming, tick);
                world.arrived(id, &[entity], incoming.held(), &defaults);
            });
        } else {
            let tick = self.tick;
            self.structure
                .insert(entity, whereabouts, id, &mut incoming, tick);
        }
        true
    }

    /// Removes and drops those of the bundle's components that `entity` has.
    ///
    /// Returns false if the entity is dead.
    pub fn remove<B: Bundle>(&mut self, entity: Entity) -> bool {
        let Some((location, _)) = self.structure.entities.whereabouts(entity) else {
            return false;
        };
        let id = self.structure.register_bundle::<B>();
        if let Some(location) = location {
            self.remove_bundle(entity, location, id);
        }
        true
    }

    /// Removes `entity`'s `T` and returns it.
    pub fn take<T: Component>(&mut self, entity: Entity) -> Option<T> {
        let id = self.structure.register::<T>();
        self.structure.find(entity, id)?;
        let bundle = self.structure.register_bundle::<T>();
        if self.structure.bundles.info(bundle).is_reactive {
            self.reacting(|world| {
                world.leaving(entity, bundle, true);
                world.structure.take(entity, id, bundle, world.tick)
            })
        } else {
            self.structure.take(entity, id, bundle, self.tick)
        }
    }

    fn remove_bundle(&mut self, entity: Entity, location: Location, id: BundleId) {
        if self.structure.bundles.info(id).is_reactive {
            self.reacting(|world| {
                world.leaving(entity, id, true);
                world.structure.remove(entity, location, id, world.tick);
            });
        } else {
            self.structure.remove(entity, location, id, self.tick);
        }
    }

    fn remove_component(&mut self, entity: Entity, id: ComponentId) {
        let structure = &mut self.structure;
        let bundle = structure.bundles.register_single(id, &structure.components);
        if let Some(location) = structure.entities.location(entity) {
            self.remove_bundle(entity, location, bundle);
        }
    }

    /// `entity`'s `T`, if it has one.
    #[must_use]
    pub fn get<T: Component>(&self, entity: Entity) -> Option<&T> {
        let id = self.structure.components.get::<T>()?;
        let (column, row) = self.structure.find(entity, id)?;
        // SAFETY: the row exists, the column holds `T`s, and every writer
        // needs the world mutably.
        Some(unsafe { &*column.ptr(row).cast::<T>() })
    }

    /// Mutable access to `entity`'s `T`: a `&mut T`, or a [`Mut`] if `T` is
    /// tracked.
    pub fn get_mut<T: Component<Writes: WritesInPlace>>(
        &mut self,
        entity: Entity,
    ) -> Option<<T::Writes as WritesInPlace>::Mut<'_, T>> {
        let id = self.structure.components.get::<T>()?;
        let (column, row) = self.structure.find(entity, id)?;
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

    /// Whether `entity` has a `T`.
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

    /// Removes the world's `T` and returns it.
    pub fn remove_resource<T: Resource>(&mut self) -> Option<T> {
        self.resources.remove()
    }

    /// The world's `T`, if there is one.
    #[must_use]
    pub fn resource<T: Resource>(&self) -> Option<&T> {
        let id = self.resources.get_id::<T>()?;
        // SAFETY: every writer needs the world mutably.
        unsafe { self.resources.get(id) }.map(|(value, _)| value)
    }

    /// Mutable access to the world's `T`, if there is one.
    pub fn resource_mut<T: Resource>(&mut self) -> Option<Mut<'_, T>> {
        let id = self.resources.get_id::<T>()?;
        let run = Run {
            last: Tick::ZERO,
            this: self.tick,
        };
        // SAFETY: the world is borrowed mutably.
        let (value, ticks) = unsafe { self.resources.get_mut(id) }?;
        Some(Mut::new(value, Stamp::of_resource(ticks, run)))
    }

    /// Lends the world's `T` to `scope`, next to the rest of the world. For
    /// everyone else, the world has no `T` meanwhile; one that is inserted is
    /// overwritten afterwards. If systems ran in the scope, it counts as
    /// changed, as none of them could look.
    ///
    /// Returns `None` if there is none.
    ///
    /// ```
    /// use flux_ecs::{Component, Resource, World};
    ///
    /// #[derive(Resource)]
    /// struct Wave(u32);
    /// #[derive(Component)]
    /// struct Enemy;
    ///
    /// let mut world = World::new();
    /// world.insert_resource(Wave(3));
    /// world.resource_scope::<Wave, _>(|world, mut wave| {
    ///     world.spawn_batch((0..wave.0).map(|_| Enemy));
    ///     wave.0 += 1;
    /// });
    /// assert_eq!((world.len(), world.resource::<Wave>().unwrap().0), (3, 4));
    /// ```
    pub fn resource_scope<T: Resource, R>(
        &mut self,
        scope: impl FnOnce(&mut Self, Mut<'_, T>) -> R,
    ) -> Option<R> {
        let mut cell = self.resources.lend::<T>()?;
        let run = Run {
            last: Tick::ZERO,
            this: self.tick,
        };
        let result = catch_unwind(AssertUnwindSafe(|| scope(self, cell.get_mut(run))));
        let replaced = self.resources.put_back::<T>(cell, run.this, self.tick);
        drop(replaced);
        Some(result.unwrap_or_else(|panic| resume_unwind(panic)))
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
