//! Changes recorded now and applied later.

use crate::Entity;
use crate::World;
use crate::bundle::Bundle;
use crate::entity::{Entities, Lane};
use crate::observer::Signal;
use crate::panics::{attempt, both, go_on, ignore};
use crate::resource::Resource;
use crate::system::{IntoSystem, SystemOutput};
use crate::world::ObserverId;
use std::mem::MaybeUninit;
use std::thread;

/// Recorded changes to a world, in order.
///
/// Closures are stored inline, one after another, so recording a change
/// allocates only when the buffer grows.
#[derive(Default)]
pub struct CommandQueue {
    /// A [`Header`] and the closure it describes, repeated; neither is
    /// aligned.
    bytes: Vec<MaybeUninit<u8>>,
    /// Where the first closure not yet run starts.
    next: usize,
}

struct Header {
    /// Moves the closure out of the buffer, and calls it with the world or,
    /// without one, drops it.
    consume: unsafe fn(*const u8, Option<&mut World>),
    size: usize,
}

// SAFETY: the buffer only holds closures that are `Send`.
unsafe impl Send for CommandQueue {}
// SAFETY: a shared queue gives no access to its closures.
unsafe impl Sync for CommandQueue {}

impl CommandQueue {
    pub const fn is_empty(&self) -> bool {
        self.next == self.bytes.len()
    }

    pub fn push<C: FnOnce(&mut World) + Send + 'static>(&mut self, command: C) {
        /// # Safety
        ///
        /// `at` points at a `C` that is not used again.
        unsafe fn consume<C: FnOnce(&mut World)>(at: *const u8, world: Option<&mut World>) {
            // SAFETY: guaranteed by the caller.
            let command = unsafe { at.cast::<C>().read_unaligned() };
            if let Some(world) = world {
                command(world);
            }
        }

        let header = Header {
            consume: consume::<C>,
            size: size_of::<C>(),
        };
        let start = self.bytes.len();
        self.bytes.reserve(size_of::<Header>() + size_of::<C>());
        // SAFETY: the space was just reserved, and the bytes need no
        // initialisation.
        unsafe {
            let at = self.bytes.as_mut_ptr().add(start);
            at.cast::<Header>().write_unaligned(header);
            at.add(size_of::<Header>())
                .cast::<C>()
                .write_unaligned(command);
            self.bytes
                .set_len(start + size_of::<Header>() + size_of::<C>());
        }
    }

    /// Moves everything recorded in `other` to the end of this queue.
    pub fn append(&mut self, other: &mut Self) {
        self.bytes.extend_from_slice(&other.bytes[other.next..]);
        other.bytes.clear();
        other.next = 0;
    }

    /// Runs the next closure. Returns false if there is none.
    pub fn apply_next(&mut self, world: &mut World) -> bool {
        self.consume_next(Some(world))
    }

    /// Consumes the next closure. Returns false if there is none.
    fn consume_next(&mut self, world: Option<&mut World>) -> bool {
        if self.is_empty() {
            return false;
        }
        // SAFETY: `next` is the start of a header followed by its closure.
        // It moves on before the closure runs, so even one that panics is
        // consumed only once.
        unsafe {
            let at = self.bytes.as_ptr().add(self.next).cast::<u8>();
            let Header { consume, size } = at.cast::<Header>().read_unaligned();
            self.next += size_of::<Header>() + size;
            consume(at.add(size_of::<Header>()), world);
        }
        true
    }

    /// Drops everything recorded.
    ///
    /// # Panics
    ///
    /// If something does when it is dropped, but only after all is, and not during
    /// another panic.
    pub fn clear(&mut self) {
        let mut result = Ok(());
        while !self.is_empty() {
            let dropped = attempt(|| self.consume_next(None));
            result = both(result, dropped).map(drop);
        }
        self.bytes.clear();
        self.next = 0;
        match result {
            Err(panic) if thread::panicking() => ignore(panic),
            result => go_on(result),
        }
    }
}

impl Drop for CommandQueue {
    fn drop(&mut self) {
        self.clear();
    }
}

/// What one [`Commands`] parameter of a system recorded during a run.
#[derive(Default)]
pub struct Deferred {
    pub queue: CommandQueue,
    /// How many entities it reserved.
    pub reserved: usize,
}

/// Where the ids of entities spawned by commands come from.
enum Ids<'w, 's> {
    /// Shared with the other systems of a stage: reserved, and brought to
    /// life when the stage ends.
    Reserved {
        entities: &'w Entities,
        lane: Lane,
        taken: &'s mut usize,
    },
    /// With the world to ourselves: alive at once, and noted down in case the
    /// commands never apply.
    Allocated(&'s mut Entities, &'s mut Vec<Entity>),
}

/// Records changes to the world, to be applied when nothing is looking.
///
/// As a system parameter, the changes apply before any system ordered after
/// this one runs, in the order they were recorded. If the system fails they
/// are discarded.
///
/// Changes to an entity that is dead by the time they apply do nothing.
///
/// ```
/// use flux_ecs::{ChildOf, Commands, Component, Entity, Query, With, World};
///
/// #[derive(Component)]
/// struct Ship;
/// #[derive(Component)]
/// struct Turret;
///
/// fn arm(ships: Query<Entity, With<Ship>>, mut commands: Commands) {
///     for ship in &ships {
///         let turret = commands.spawn((Turret, ChildOf(ship))).id();
///         println!("{turret:?} is on its way");
///     }
/// }
/// # let mut world = World::new();
/// # world.spawn(Ship);
/// # world.run_system(arm).unwrap();
/// # assert_eq!(world.len(), 2);
/// ```
pub struct Commands<'w, 's> {
    queue: &'s mut CommandQueue,
    ids: Ids<'w, 's>,
}

impl<'w, 's> Commands<'w, 's> {
    pub(crate) const fn reserving(
        deferred: &'s mut Deferred,
        entities: &'w Entities,
        lane: Lane,
    ) -> Self {
        Self {
            queue: &mut deferred.queue,
            ids: Ids::Reserved {
                entities,
                lane,
                taken: &mut deferred.reserved,
            },
        }
    }

    pub(crate) const fn allocating(
        queue: &'s mut CommandQueue,
        entities: &'s mut Entities,
        spawned: &'s mut Vec<Entity>,
    ) -> Self {
        Self {
            queue,
            ids: Ids::Allocated(entities, spawned),
        }
    }

    /// Spawns an entity. Its id can be used right away, for instance inside
    /// other components.
    pub fn spawn<B: Bundle>(&mut self, bundle: B) -> EntityCommands<'_, 'w, 's> {
        let entity = match &mut self.ids {
            Ids::Reserved {
                entities,
                lane,
                taken,
            } => {
                let entity = entities.reserve(*lane, **taken);
                **taken += 1;
                entity
            }
            Ids::Allocated(entities, spawned) => {
                let entity = entities.alloc();
                spawned.push(entity);
                entity
            }
        };
        self.queue.push(move |world| {
            world.insert(entity, bundle);
        });
        self.entity(entity)
    }

    /// Spawns one entity per bundle, faster than one at a time.
    pub fn spawn_batch<B: Bundle>(
        &mut self,
        bundles: impl IntoIterator<Item = B> + Send + 'static,
    ) {
        self.queue.push(|world| {
            world.spawn_batch(bundles);
        });
    }

    /// Commands for one entity.
    pub const fn entity(&mut self, entity: Entity) -> EntityCommands<'_, 'w, 's> {
        EntityCommands {
            commands: self,
            entity,
        }
    }

    /// Stores the world's `T`, replacing the previous one.
    pub fn insert_resource<T: Resource>(&mut self, value: T) {
        self.queue.push(|world| {
            world.insert_resource(value);
        });
    }

    /// Removes and drops the world's `T`.
    pub fn remove_resource<T: Resource>(&mut self) {
        self.queue.push(|world| {
            world.remove_resource::<T>();
        });
    }

    /// Tells observers what happened; see [`World::signal`].
    pub fn signal<S: Signal>(&mut self, signal: S) {
        self.queue.push(|world| world.signal(signal));
    }

    /// Adds an observer; see [`World::observe`]. To remove it, it can ask
    /// [`On::observer`](crate::On::observer) for its id. If somebody else is to,
    /// [`queue`](Self::queue) a change that observes and stores the id.
    pub fn observe<M, Out: SystemOutput, S: IntoSystem<M, Out> + Send>(&mut self, observer: S) {
        self.queue.push(|world| {
            world.observe(observer);
        });
    }

    /// Removes an observer; see [`World::unobserve`].
    pub fn unobserve(&mut self, observer: ObserverId) {
        self.queue.push(move |world| {
            world.unobserve(observer);
        });
    }

    /// Records any other change.
    ///
    /// What hooks and observers do about `change` applies once it returns. It must
    /// not put another world in place of the one it is given.
    pub fn queue(&mut self, change: impl FnOnce(&mut World) + Send + 'static) {
        self.queue.push(change);
    }
}

/// [`Commands`] for one entity.
pub struct EntityCommands<'c, 'w, 's> {
    commands: &'c mut Commands<'w, 's>,
    entity: Entity,
}

impl EntityCommands<'_, '_, '_> {
    /// The entity these commands are for.
    #[must_use]
    pub const fn id(&self) -> Entity {
        self.entity
    }

    /// Adds the bundle's components, replacing those the entity has.
    pub fn insert<B: Bundle>(&mut self, bundle: B) -> &mut Self {
        let entity = self.entity;
        self.commands.queue.push(move |world| {
            world.insert(entity, bundle);
        });
        self
    }

    /// Removes those of the bundle's components that the entity has.
    pub fn remove<B: Bundle>(&mut self) -> &mut Self {
        let entity = self.entity;
        self.commands.queue.push(move |world| {
            world.remove::<B>(entity);
        });
        self
    }

    /// Tells observers what happened to the entity; see [`World::signal_at`].
    pub fn signal<S: Signal>(&mut self, signal: S) -> &mut Self {
        let entity = self.entity;
        self.commands.queue.push(move |world| {
            world.signal_at(entity, signal);
        });
        self
    }

    /// Adds a system that reacts to what happens to the entity; see
    /// [`World::observe_at`].
    ///
    /// ```
    /// use flux_ecs::{Commands, On, Signal, World};
    ///
    /// struct Pressed;
    /// impl Signal for Pressed {}
    ///
    /// fn add_button(mut commands: Commands) {
    ///     commands.spawn(()).observe(|on: On<Pressed>, mut commands: Commands| {
    ///         println!("once is enough");
    ///         commands.unobserve(on.observer());
    ///     });
    /// }
    /// # World::new().run_system(add_button).unwrap();
    /// ```
    pub fn observe<M, Out: SystemOutput, S: IntoSystem<M, Out> + Send>(
        &mut self,
        observer: S,
    ) -> &mut Self {
        let entity = self.entity;
        self.commands.queue.push(move |world| {
            world.observe_at(entity, observer);
        });
        self
    }

    /// Destroys the entity and its components; see [`World::despawn`].
    pub fn despawn(&mut self) {
        let entity = self.entity;
        self.commands.queue.push(move |world| {
            world.despawn(entity);
        });
    }
}
