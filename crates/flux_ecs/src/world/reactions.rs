//! Calling hooks and observers, and applying what they recorded.

use super::{DeferredWorld, World, WorldId};
use crate::Entity;
use crate::bundle::BundleId;
use crate::command::CommandQueue;
use crate::component::ComponentId;
use crate::entity::{Lane, Tie};
use crate::hash::FastMap;
use crate::observer::{Cause, Signal, Trigger};
use crate::reaction::Lifecycle;
use crate::relation::OnTargetDespawn;
use crate::structure::Positions;
use crate::system::{Adopted, Fallible, Host, IntoSystem, SystemError, SystemOutput, SystemRunner};
use std::panic::{AssertUnwindSafe, catch_unwind, resume_unwind};

/// How long a chain of commands, each caused by the previous one, may get
/// before it is taken for an endless loop.
const MAX_CHAIN: usize = 1_000_000;

/// The observers of a world, and what is still to be done about past changes.
#[derive(Default)]
pub struct Observers {
    by_trigger: FastMap<Trigger, Vec<Observer>>,
    /// Those that watch a single entity.
    by_entity: FastMap<Entity, Vec<Observer>>,
    next_number: u64,
    /// What hooks and observers recorded and is not applied yet.
    pub queue: CommandQueue,
    /// The entities that commands of the operation under way spawned. Some may
    /// still be waiting for their components.
    pub spawned: Vec<Entity>,
    /// Whether an operation is under way that will see to the queue.
    is_reacting: bool,
    /// The observers that failed, while someone collects them.
    failures: Option<Vec<SystemError>>,
}

struct Observer {
    number: u64,
    trigger: Trigger,
    system: SystemRunner<()>,
}

/// Names an observer, to [remove](World::unobserve) it.
#[derive(Copy, Clone, PartialEq, Eq, Debug)]
pub struct ObserverId {
    world: WorldId,
    number: u64,
    place: Place,
}

#[derive(Copy, Clone, PartialEq, Eq, Debug)]
enum Place {
    Everywhere(Trigger),
    At(Entity),
}

/// # Observers
impl World {
    /// Adds a system that reacts whenever a component arrives or leaves, or a
    /// [`Signal`] is sent. Its [`On`](crate::On) parameter says which.
    ///
    /// Observers may read anything, write values and queue commands. Like
    /// those of [hooks](crate::Hooks), the commands apply once the operation
    /// that caused them is complete.
    ///
    /// An observer that fails is reported by the schedule that is running. If
    /// there is none, it panics, as there is nobody to tell.
    ///
    /// ```
    /// use flux_ecs::{Add, Commands, Component, On, Query, World};
    ///
    /// #[derive(Component)]
    /// struct Player;
    /// #[derive(Component)]
    /// struct Inventory(Vec<&'static str>);
    ///
    /// let mut world = World::new();
    /// world.observe(|on: On<Add, Player>, mut commands: Commands| {
    ///     for &player in on.entities() {
    ///         commands.entity(player).insert(Inventory(vec!["sword"]));
    ///     }
    /// });
    /// let player = world.spawn(Player);
    /// assert_eq!(world.get::<Inventory>(player).unwrap().0, ["sword"]);
    /// ```
    ///
    /// A system without exactly one `On` parameter does not compile, though
    /// `cargo check` misses it:
    ///
    /// ```compile_fail,E0080
    /// # use flux_ecs::{Commands, World};
    /// World::new().observe(|commands: Commands| {});
    /// ```
    ///
    /// # Panics
    ///
    /// If the system takes the whole world, uses non-send values, or has
    /// parameters that conflict.
    pub fn observe<M, Out: SystemOutput, S: IntoSystem<M, Out>>(
        &mut self,
        observer: S,
    ) -> ObserverId {
        let observer = self.make_observer(observer);
        let place = Place::Everywhere(observer.trigger);
        let id = self.name_observer(&observer, place);
        let observers = self.observers.by_trigger.entry(observer.trigger);
        observers.or_default().push(observer);
        id
    }

    /// [Observes](Self::observe) only what happens to `entity`. The observer
    /// goes when the entity does.
    ///
    /// Returns `None` if the entity is dead.
    pub fn observe_at<M, Out: SystemOutput, S: IntoSystem<M, Out>>(
        &mut self,
        entity: Entity,
        observer: S,
    ) -> Option<ObserverId> {
        if !self.is_alive(entity) {
            return None;
        }
        let observer = self.make_observer(observer);
        let id = self.name_observer(&observer, Place::At(entity));
        self.structure.entities.tie(entity, Tie::Observed);
        let observers = self.observers.by_entity.entry(entity);
        observers.or_default().push(observer);
        Some(id)
    }

    fn make_observer<M, Out: SystemOutput, S: IntoSystem<M, Out>>(
        &mut self,
        system: S,
    ) -> Observer {
        const {
            assert!(
                S::OBSERVES == 1,
                "an observer needs exactly one `On` parameter to say what it reacts to"
            );
        }
        let system = SystemRunner::new(Box::new(Fallible(system.into_system())), self);
        let access = system.access();
        assert!(
            !access.is_exclusive() && !access.uses_non_send(),
            "observer `{}` runs in the middle of a change, where it can use neither `&mut World` nor non-send values",
            system.name()
        );
        let trigger = access.trigger().expect("counted above");
        if let Trigger::Component(component, lifecycle) = trigger {
            self.structure.observe(component, lifecycle);
        }
        let number = self.observers.next_number;
        self.observers.next_number += 1;
        Observer {
            number,
            trigger,
            system,
        }
    }

    const fn name_observer(&self, observer: &Observer, place: Place) -> ObserverId {
        ObserverId {
            world: self.id(),
            number: observer.number,
            place,
        }
    }

    /// Removes an observer. Returns false if it is gone already.
    pub fn unobserve(&mut self, id: ObserverId) -> bool {
        if id.world != self.id() {
            return false;
        }
        let observers = match id.place {
            Place::Everywhere(trigger) => self.observers.by_trigger.get_mut(&trigger),
            Place::At(entity) => self.observers.by_entity.get_mut(&entity),
        };
        observers.is_some_and(|observers| {
            let position = observers.iter().position(|other| other.number == id.number);
            position
                .map(|position| observers.remove(position))
                .is_some()
        })
    }

    /// Tells the observers of `S` what happened, and applies their commands.
    pub fn signal<S: Signal>(&mut self, signal: S) {
        self.send(&signal, &[]);
    }

    /// Tells the observers of `S` what happened to `entity`, and applies their
    /// commands.
    ///
    /// Returns false, and tells nobody, if the entity is dead.
    pub fn signal_at<S: Signal>(&mut self, entity: Entity, signal: S) -> bool {
        let is_alive = self.is_alive(entity);
        if is_alive {
            self.send(&signal, &[entity]);
        }
        is_alive
    }

    fn send<S: Signal>(&mut self, signal: &S, entities: &[Entity]) {
        let trigger = Trigger::Signal(std::any::TypeId::of::<S>());
        let cause = Cause {
            entities,
            signal: Some(signal),
        };
        self.reacting(|world| world.run_observers(trigger, cause));
    }

    /// Runs `operation`, then applies what hooks and observers recorded
    /// meanwhile, and what follows from that.
    ///
    /// Each command's consequences come before the next command. Operations
    /// that are part of another leave their reactions to it, so a chain of
    /// them does not nest and may be of any length.
    ///
    /// If anything panics, whatever is not applied yet is given up, along with
    /// the entities it was to fill.
    pub(super) fn reacting<R>(&mut self, operation: impl FnOnce(&mut Self) -> R) -> R {
        if self.observers.is_reacting {
            return operation(self);
        }
        self.observers.is_reacting = true;
        // Kept out here, so that a panic does not drop user values while it
        // unwinds.
        let mut pending = Vec::new();
        let result = catch_unwind(AssertUnwindSafe(|| {
            let result = operation(self);
            self.apply_reactions(&mut pending);
            result
        }));
        self.observers.is_reacting = false;
        let spawned = std::mem::take(&mut self.observers.spawned);
        result.unwrap_or_else(|panic| {
            pending.push(std::mem::take(&mut self.observers.queue));
            self.despawn_unplaced(&spawned);
            drop(pending);
            resume_unwind(panic)
        })
    }

    fn apply_reactions(&mut self, pending: &mut Vec<CommandQueue>) {
        loop {
            if !self.observers.queue.is_empty() {
                assert!(
                    pending.len() < MAX_CHAIN,
                    "component hooks or observers keep triggering each other"
                );
                pending.push(std::mem::take(&mut self.observers.queue));
            }
            let Some(queue) = pending.last_mut() else {
                return;
            };
            if !queue.apply_next(self) {
                pending.pop();
            }
        }
    }

    /// Despawns those of `entities` that never got their components.
    pub(crate) fn despawn_unplaced(&mut self, entities: &[Entity]) {
        for &entity in entities {
            if self.is_alive(entity) && self.structure.entities.location(entity).is_none() {
                self.despawn(entity);
            }
        }
    }

    /// Runs `run`, and returns the observers that failed meanwhile.
    pub(crate) fn collecting_failures<R>(
        &mut self,
        run: impl FnOnce(&mut Self) -> R,
    ) -> (R, Vec<SystemError>) {
        let outer = self.observers.failures.replace(Vec::new());
        let result = catch_unwind(AssertUnwindSafe(|| run(self)));
        let failures = std::mem::replace(&mut self.observers.failures, outer);
        match result {
            Ok(result) => (result, failures.unwrap_or_default()),
            Err(panic) => resume_unwind(panic),
        }
    }

    /// Reacts to `entities` having been spawned with bundle `id`.
    pub(super) fn arrived_new(&mut self, id: BundleId, entities: &[Entity]) {
        let required = self.structure.bundles.info(id).required.iter();
        let required: Vec<ComponentId> = required.map(|requirement| requirement.id).collect();
        self.arrived(id, entities, Positions::NONE, &required);
    }

    /// Reacts to `entities` having received bundle `id`, except that the
    /// components at `replaced` were there before, and `defaults` along with
    /// it.
    pub(super) fn arrived(
        &mut self,
        id: BundleId,
        entities: &[Entity],
        replaced: Positions,
        defaults: &[ComponentId],
    ) {
        for position in 0..self.structure.bundles.info(id).relations.len() {
            let relation = self.structure.bundles.info(id).relations[position];
            for &entity in entities {
                self.check_target(entity, relation);
            }
        }
        for position in 0..self.structure.bundles.info(id).components.len() {
            let component = self.structure.bundles.info(id).components[position];
            if !replaced.contains(position) {
                self.notify(component, Lifecycle::Add, entities);
            }
            self.notify(component, Lifecycle::Insert, entities);
        }
        for &component in defaults {
            self.notify(component, Lifecycle::Add, entities);
            self.notify(component, Lifecycle::Insert, entities);
        }
    }

    /// If `source` points at a dead entity, queues what would have happened
    /// had the target died just now. An entity that points at itself merely
    /// loses the relation.
    fn check_target(&mut self, source: Entity, relation: ComponentId) {
        let target = self.structure.target_of(source, relation);
        let target = target.expect("just received");
        if target != source && self.is_alive(target) {
            return;
        }
        let kind = self.structure.components.info(relation).relation;
        let policy = kind.expect("a relation").on_target_despawn;
        self.observers.queue.push(move |world| {
            if policy == OnTargetDespawn::Despawn && source != target {
                world.despawn(source);
            } else if world.is_alive(source) {
                world.remove_component(source, relation);
            }
        });
    }

    /// Reacts to those components of bundle `id` that `entity` has being
    /// about to be replaced or, if `for_good`, removed.
    pub(super) fn leaving(&mut self, entity: Entity, id: BundleId, for_good: bool) {
        for position in 0..self.structure.bundles.info(id).components.len() {
            let component = self.structure.bundles.info(id).components[position];
            if self.structure.find(entity, component).is_some() {
                self.notify_leaving(component, entity, for_good);
            }
        }
    }

    pub(super) fn notify_leaving(&mut self, id: ComponentId, entity: Entity, for_good: bool) {
        self.notify(id, Lifecycle::Discard, &[entity]);
        if for_good {
            self.notify(id, Lifecycle::Remove, &[entity]);
        }
    }

    /// Calls the hook and the observers of one moment.
    fn notify(&mut self, component: ComponentId, lifecycle: Lifecycle, entities: &[Entity]) {
        let info = self.structure.components.info(component);
        if !info.reactions.has(lifecycle) {
            return;
        }
        if let Some(hook) = info.hooks.get(lifecycle) {
            hook(&mut DeferredWorld::new(self), entities);
        }
        let cause = Cause {
            entities,
            signal: None,
        };
        self.run_observers(Trigger::Component(component, lifecycle), cause);
    }

    /// Runs the observers of `trigger`: first those that watch everything,
    /// then those that watch one of the entities.
    ///
    /// They are taken out of the world while they run. They cannot miss
    /// anything: whatever they cause happens after all of them are done.
    fn run_observers(&mut self, trigger: Trigger, cause: Cause<'_>) {
        if let Some(mut observers) = self.observers.by_trigger.remove(&trigger) {
            let run = || self.run_each(&mut observers, trigger, cause);
            let result = catch_unwind(AssertUnwindSafe(run));
            self.observers.by_trigger.insert(trigger, observers);
            result.unwrap_or_else(|panic| resume_unwind(panic));
        }
        for entity in cause.entities {
            if !self.structure.entities.ties(*entity).has(Tie::Observed) {
                continue;
            }
            let Some(mut observers) = self.observers.by_entity.remove(entity) else {
                continue;
            };
            let cause = Cause {
                entities: std::slice::from_ref(entity),
                ..cause
            };
            let run = || self.run_each(&mut observers, trigger, cause);
            let result = catch_unwind(AssertUnwindSafe(run));
            self.observers.by_entity.insert(*entity, observers);
            result.unwrap_or_else(|panic| resume_unwind(panic));
        }
    }

    fn run_each(&mut self, observers: &mut [Observer], trigger: Trigger, cause: Cause<'_>) {
        for observer in observers {
            if observer.trigger == trigger {
                self.run_observer(&mut observer.system, cause);
            }
        }
    }

    fn run_observer(&mut self, observer: &mut SystemRunner<()>, cause: Cause<'_>) {
        let tick = self.advance(1);
        let lane = Lane {
            index: 0,
            count: observer.access().commands(),
        };
        let host = Host {
            cause,
            ..Host::shared(self)
        };
        // SAFETY: the world is borrowed mutably, and `make_observer` checked
        // that the system gets by with a shared host.
        let run = || unsafe { observer.run(host, tick, lane) };
        let result = catch_unwind(AssertUnwindSafe(run));
        let succeeded = matches!(result, Ok(Ok(())));
        let Adopted {
            queues,
            reserved,
            discarded,
        } = self.adopt(&mut [(observer.deferred_mut(), succeeded)]);
        for mut queue in queues {
            self.observers.queue.append(&mut queue);
        }
        self.observers.spawned.extend(reserved);
        drop(discarded);
        match result {
            Err(panic) => resume_unwind(panic),
            Ok(Err(error)) if !error.is_benign() => match &mut self.observers.failures {
                Some(failures) => failures.push(error),
                None => panic!("{error}"),
            },
            Ok(_) => {}
        }
    }

    /// Drops the observers that watched `entity`, which is gone.
    pub(super) fn forget_observers_of(&mut self, entity: Entity) {
        self.observers.by_entity.remove(&entity);
    }
}
