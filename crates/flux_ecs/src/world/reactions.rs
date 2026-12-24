//! Calling hooks and observers, and applying what they recorded.

use super::{DeferredWorld, World};
use crate::Entity;
use crate::bundle::BundleId;
use crate::command::CommandQueue;
use crate::component::ComponentId;
use crate::entity::Lane;
use crate::hash::FastMap;
use crate::reaction::{Lifecycle, Trigger};
use crate::relation::OnTargetDespawn;
use crate::structure::Replaced;
use crate::system::{Host, IntoSystem, SystemRunner};

/// How many commands may follow from one operation before it is taken for an
/// endless loop.
const MAX_REACTIONS: usize = 1_000_000;

/// The observers of a world, and what is still to be done about past changes.
#[derive(Default)]
pub struct Observers {
    by_trigger: FastMap<Trigger, Vec<SystemRunner<()>>>,
    /// What hooks and observers recorded during the operation under way.
    pub queue: CommandQueue,
    /// Whether the queue is being worked off further up the stack.
    is_reacting: bool,
}

/// # Observers
impl World {
    /// Adds a system that reacts whenever a component arrives or leaves. Its
    /// [`On`](crate::On) parameter says which, and when.
    ///
    /// Observers may read anything, write values and queue commands. Like
    /// those of [hooks](crate::Hooks), the commands apply once the operation
    /// that caused them is complete.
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
    /// # Panics
    ///
    /// If the system has no `On` parameter, or more than one, or takes the
    /// whole world, uses non-send values, or has parameters that conflict.
    pub fn observe<M>(&mut self, observer: impl IntoSystem<M, ()>) {
        let runner = SystemRunner::new(Box::new(observer.into_system()), self);
        let access = runner.access();
        assert!(
            !access.is_exclusive() && !access.uses_non_send(),
            "observer `{}` runs in the middle of a change, where it can use neither `&mut World` nor non-send values",
            runner.name()
        );
        let [trigger] = *access.triggers() else {
            panic!(
                "observer `{}` needs exactly one `On` parameter to say what it reacts to",
                runner.name()
            );
        };
        self.structure.observe(trigger.component, trigger.lifecycle);
        self.observers
            .by_trigger
            .entry(trigger)
            .or_default()
            .push(runner);
    }

    /// Reacts to `entities` having received bundle `id`.
    pub(super) fn arrived(&mut self, id: BundleId, entities: &[Entity], replaced: Replaced) {
        if entities.is_empty() || !self.structure.bundles.info(id).is_reactive {
            return;
        }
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
        self.react();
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
                world.react();
            }
        });
    }

    /// Reacts to those components of bundle `id` that `entity` has being
    /// about to be replaced or, if `for_good`, removed.
    pub(super) fn leaving(&mut self, entity: Entity, id: BundleId, for_good: bool) {
        if !self.structure.bundles.info(id).is_reactive {
            return;
        }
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
        let trigger = Trigger {
            component,
            lifecycle,
        };
        // Taken out while they run. They cannot trigger themselves, because
        // structure does not change before their commands apply.
        let Some(mut observers) = self.observers.by_trigger.remove(&trigger) else {
            return;
        };
        for observer in &mut observers {
            self.run_observer(observer, entities);
        }
        self.observers.by_trigger.insert(trigger, observers);
    }

    fn run_observer(&mut self, observer: &mut SystemRunner<()>, entities: &[Entity]) {
        let tick = self.advance(1);
        let lane = Lane {
            index: 0,
            count: observer.access().commands(),
        };
        // SAFETY: the world is borrowed mutably, and `observe` made sure that
        // the system gets by with a shared host.
        let result = unsafe {
            observer.run(
                Host::Shared {
                    world: self,
                    non_send: None,
                    triggered_by: entities,
                },
                tick,
                lane,
            )
        };
        let (queues, _) = self.adopt(&mut [(observer.deferred_mut(), result.is_ok())]);
        for mut queue in queues {
            self.observers.queue.append(&mut queue);
        }
        match result {
            Err(error) if !error.is_benign() => panic!("{error}"),
            _ => {}
        }
    }

    /// Applies what was recorded during the operation that just completed,
    /// and what follows from that.
    ///
    /// Each command's consequences come before the next command. Changes made
    /// by a command do not nest: the outermost call does all the work, so a
    /// chain of reactions may be of any length.
    pub(super) fn react(&mut self) {
        /// Ends the reaction even if a command panics.
        struct Reacting<'w>(&'w mut World);
        impl Drop for Reacting<'_> {
            fn drop(&mut self) {
                self.0.observers.is_reacting = false;
                self.0.observers.queue.clear();
            }
        }

        if self.observers.is_reacting || self.observers.queue.is_empty() {
            return;
        }
        self.observers.is_reacting = true;
        let reacting = Reacting(self);
        let world = &mut *reacting.0;
        let mut pending = vec![std::mem::take(&mut world.observers.queue)];
        let mut reactions = 0;
        while let Some(queue) = pending.last_mut() {
            if !queue.apply_next(world) {
                pending.pop();
                continue;
            }
            reactions += 1;
            assert!(
                reactions < MAX_REACTIONS,
                "component hooks or observers keep triggering each other"
            );
            if !world.observers.queue.is_empty() {
                pending.push(std::mem::take(&mut world.observers.queue));
            }
        }
    }
}
