//! The world: entities, components and resources, and what may be done to
//! them with exclusive access.

mod attempts;
mod deferred;
mod query_state;
mod reactions;

pub use deferred::DeferredWorld;
pub use query_state::QueryState;
pub use reactions::{ObserverId, WORLD_REPLACED};

use attempts::Attempts;
use reactions::{Observers, UnderWay};

use crate::bundle::{Bundle, BundleId};
use crate::component::{Component, ComponentId, ComponentRef, WritesInPlace};
use crate::entity::{Entity, Ties};
use crate::event::Events;
use crate::hash::FastSet;
use crate::query::{QueryData, QueryFilter};
use crate::relation::{OnTargetDespawn, Relation};
use crate::resource::{Resource, Resources};
use crate::storage::Place;
use crate::structure::{Structure, WorldId};
use crate::tick::{Mut, Run, Stamp, Tick};
use std::fmt;
use std::panic::{AssertUnwindSafe, catch_unwind, resume_unwind};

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
            observers: Observers::default(),
            under_way: UnderWay::default(),
            tick: Tick::ZERO.after(1),
            structure: Structure::default(),
            resources: Resources::default(),
            end_frame: Vec::new(),
        }
    }

    pub(crate) const fn id(&self) -> WorldId {
        self.structure.world
    }

    /// Creates an entity with the bundle's components.
    pub fn spawn<B: Bundle>(&mut self, bundle: B) -> Entity {
        let of_type = self.structure.register_bundle::<B>();
        let id = of_type.id;
        let mut spawner = self.structure.spawner(of_type, self.tick);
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
        let of_type = self.structure.register_bundle::<B>();
        let id = of_type.id;
        let is_reactive = self.structure.bundles.info(id).is_reactive;
        let mut spawner = self.structure.spawner(of_type, self.tick);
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
        let of_type = self.structure.register_bundle::<B>();
        self.structure.spawner(of_type, self.tick).reserve(count);
    }

    /// Destroys `entity` and its components. Relations to it end as
    /// [`Relation::ON_TARGET_DESPAWN`] says, sources first.
    ///
    /// Returns false if it was dead already.
    ///
    /// If a hook or an observer panics, or a value when it is dropped, all that is
    /// to be destroyed is, before the panic goes on.
    pub fn despawn(&mut self, entity: Entity) -> bool {
        let Some((location, ties)) = self.structure.entities.whereabouts(entity) else {
            return false;
        };
        if self.structure.may_react_to_despawn(location, ties) {
            self.reacting(|world| {
                let mut attempts = Attempts::new();
                if ties.intersects(Ties::TARGET) {
                    world.despawn_with_sources(entity, &mut attempts);
                } else {
                    world.despawn_one(entity, &mut attempts);
                }
                attempts.finish();
            });
        } else {
            self.structure.despawn(entity);
        }
        true
    }

    fn despawn_with_sources(&mut self, entity: Entity, attempts: &mut Attempts) {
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
            let structure = &mut self.structure;
            let bundle = structure
                .bundles
                .register_single(relation, &structure.components);
            attempts.attempt(|| self.leaving(source, bundle, true));
            attempts.attempt(|| {
                self.structure.remove(source, bundle, self.tick);
            });
        }
        for entity in doomed {
            self.despawn_one(entity, attempts);
        }
    }

    fn despawn_one(&mut self, entity: Entity, attempts: &mut Attempts) {
        for id in self.structure.reacting_to_despawn(entity) {
            attempts.attempt(|| self.notify_leaving(id, entity, true));
        }
        let is_observed = self.structure.entities.ties(entity);
        let is_observed = is_observed.intersects(Ties::OBSERVED);
        let observers = is_observed.then(|| self.forget_observers_of(entity));
        attempts.attempt(|| self.structure.despawn(entity));
        attempts.attempt(|| drop(observers));
    }

    /// Destroys all entities there are now, as [`despawn`](Self::despawn) does.
    /// Resources and observers stay.
    pub fn despawn_all(&mut self) {
        let entities: Vec<Entity> = self.entities().collect();
        self.reacting(|world| {
            let mut attempts = Attempts::new();
            for entity in entities {
                attempts.attempt(|| {
                    world.despawn(entity);
                });
            }
            attempts.finish();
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

    /// The number of [`entities`](Self::entities). One that commands are about to
    /// fill is not there yet.
    #[must_use]
    pub fn len(&self) -> usize {
        let tables = self.structure.tables.iter_from(0);
        tables.map(|(_, table)| table.len()).sum()
    }

    /// Whether there are no [`entities`](Self::entities).
    #[must_use]
    pub fn is_empty(&self) -> bool {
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
                if world.is_alive(*entity) {
                    let components = world.components(*entity);
                    f.debug_set().entries(components).finish()
                } else {
                    f.write_str("(dead)")
                }
            }
        }
        Inspected {
            world: self,
            entity,
        }
    }

    /// `entity`'s components, whatever they are: for inspectors, save files and
    /// debugging.
    ///
    /// ```
    /// use flux_ecs::{Component, World};
    ///
    /// #[derive(Component)]
    /// struct Name(&'static str);
    ///
    /// let mut world = World::new();
    /// let entity = world.spawn(Name("Ada"));
    /// for component in world.components(entity) {
    ///     let name: &Name = component.value().downcast_ref().unwrap();
    ///     println!("{}: {}", component.type_name(), name.0);
    /// }
    /// ```
    pub fn components(&self, entity: Entity) -> impl Iterator<Item = ComponentRef<'_>> {
        let ids = self.structure.components_of(entity);
        ids.filter_map(move |id| {
            let place = self.structure.find(entity, id)?;
            // SAFETY: it is a value of what the info describes, and every writer
            // needs the world mutably.
            Some(unsafe { ComponentRef::new(self.structure.components.info(id), place.value) })
        })
    }
}

/// # Components
impl World {
    /// Adds the bundle's components to `entity`, replacing those it has.
    ///
    /// Returns false, and drops the bundle, if the entity is dead.
    pub fn insert<B: Bundle>(&mut self, entity: Entity, bundle: B) -> bool {
        let of_type = self.structure.register_bundle::<B>();
        let Some(insertion) = self.structure.prepare(entity, of_type, bundle) else {
            return false;
        };
        let id = of_type.id;
        let inserted = if self.structure.bundles.info(id).is_reactive {
            self.reacting(|world| {
                world.leaving(entity, id, false);
                let inserted = world.structure.insert(insertion, world.tick);
                let replaced = inserted.replaced.held();
                world.arrived(id, &[entity], replaced, &inserted.required);
                inserted
            })
        } else {
            self.structure.insert(insertion, self.tick)
        };
        // Runs user code, so it comes last.
        drop(inserted);
        true
    }

    /// Removes and drops those of the bundle's components that `entity` has.
    ///
    /// Returns false if the entity is dead.
    pub fn remove<B: Bundle>(&mut self, entity: Entity) -> bool {
        let of_type = self.structure.register_bundle::<B>();
        self.remove_bundle(entity, of_type.id)
    }

    /// Removes `entity`'s `T` and returns it.
    pub fn take<T: Component>(&mut self, entity: Entity) -> Option<T> {
        let bundle = self.structure.register_bundle::<T>();
        if self.structure.bundles.info(bundle.id).is_reactive {
            self.reacting(|world| {
                world.leaving(entity, bundle.id, true);
                world.structure.take(entity, bundle, world.tick)
            })
        } else {
            self.structure.take(entity, bundle, self.tick)
        }
    }

    /// Returns false if the entity is dead.
    fn remove_bundle(&mut self, entity: Entity, id: BundleId) -> bool {
        if self.structure.bundles.info(id).is_reactive {
            self.reacting(|world| {
                world.leaving(entity, id, true);
                world.structure.remove(entity, id, world.tick)
            })
        } else {
            self.structure.remove(entity, id, self.tick)
        }
    }

    fn remove_component(&mut self, entity: Entity, id: ComponentId) {
        let structure = &mut self.structure;
        let bundle = structure.bundles.register_single(id, &structure.components);
        self.remove_bundle(entity, bundle);
    }

    /// `entity`'s `T`, if it has one.
    #[must_use]
    pub fn get<T: Component>(&self, entity: Entity) -> Option<&T> {
        let id = self.structure.components.get::<T>()?;
        let place = self.structure.find(entity, id)?;
        // SAFETY: it holds a `T`, and every writer needs the world mutably.
        Some(unsafe { &*place.value.cast::<T>() })
    }

    /// Mutable access to `entity`'s `T`: a `&mut T`, or a [`Mut`] if `T` is
    /// tracked.
    pub fn get_mut<T: Component<Writes: WritesInPlace>>(
        &mut self,
        entity: Entity,
    ) -> Option<<T::Writes as WritesInPlace>::Mut<'_, T>> {
        let id = self.structure.components.get::<T>()?;
        let Place {
            value,
            row,
            changes,
        } = self.structure.find(entity, id)?;
        if !<T::Writes as crate::component::Writes>::TRACKS_ROWS {
            changes.write(row, self.tick);
        }
        // SAFETY: it holds a `T`, and the world is borrowed mutably.
        let value = unsafe { &mut *value.cast::<T>() };
        let run = Run {
            last: Tick::ZERO,
            this: self.tick,
        };
        Some(T::Writes::wrap(value, || changes.stamp(row, run)))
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

    /// Stores a default `T` unless there is a `T` already, for plugins that must
    /// not overwrite what the program has set.
    pub fn init_resource<T: Resource + Default>(&mut self) {
        if self.resource::<T>().is_none() {
            self.insert_resource(T::default());
        }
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
    ///
    /// If some schedules run in fixed steps, call it only once each of them has run
    /// since the previous call. Otherwise events may be gone before the next step
    /// gets to read them:
    ///
    /// ```
    /// use flux_ecs::{EventReader, EventWriter, ResMut, Resource, Schedule, World};
    ///
    /// struct Jump;
    /// #[derive(Resource, Default)]
    /// struct Jumps(usize);
    ///
    /// let mut world = World::new();
    /// world.init_resource::<Jumps>();
    /// let (mut frame, mut step) = (Schedule::new(), Schedule::new());
    /// frame.add(|mut jumps: EventWriter<Jump>| jumps.send(Jump));
    /// step.add(|mut jumps: EventReader<Jump>, mut all: ResMut<Jumps>| all.0 += jumps.read().count());
    /// for number in 1..=9 {
    ///     frame.run(&mut world).unwrap();
    ///     // Three frames to a step.
    ///     if number % 3 == 0 {
    ///         step.run(&mut world).unwrap();
    ///         world.end_frame();
    ///     }
    /// }
    /// assert_eq!(world.resource::<Jumps>().unwrap().0, 9);
    /// ```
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
