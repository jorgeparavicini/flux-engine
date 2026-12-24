//! Values a world has one of.

use crate::hash::FastMap;
use crate::tick::{Mut, Run, Stamp, Tick, Ticks};
use std::any::{Any, TypeId, type_name};
use std::cell::UnsafeCell;
use std::ops::Deref;

/// A value a world has at most one of, such as the time or a device handle.
///
/// Implement it with `#[derive(Resource)]`. Resources are not entities:
/// despawning everything leaves them alone. When a world is dropped its
/// entities go first, then its resources, the last inserted first; replacing
/// a resource keeps its place in that order.
#[diagnostic::on_unimplemented(
    message = "`{Self}` is not a resource",
    note = "add `#[derive(Resource)]`; a value that is not `Send + Sync` belongs in `NonSendResources` instead"
)]
pub trait Resource: Send + Sync + 'static {}

/// Dense index of a resource type in one world.
#[derive(Copy, Clone, PartialEq, Eq, PartialOrd, Ord, Hash, Debug)]
pub struct ResourceId(u32);

impl ResourceId {
    pub const fn index(self) -> usize {
        self.0 as usize
    }
}

/// A resource's value and when it changed.
pub struct Cell {
    /// Its place in line: newer ones are dropped first.
    number: u64,
    value: UnsafeCell<Box<dyn Any>>,
    ticks: Ticks,
}

impl Cell {
    /// Mutable access to the value, which is a `T`.
    pub fn get_mut<T: Resource>(&mut self, run: Run) -> Mut<'_, T> {
        let value = self.value.get_mut().downcast_mut();
        let stamp = Stamp::of_resource(&self.ticks, run);
        Mut::new(value.expect("keyed by type"), stamp)
    }
}

/// The resources of a world.
#[derive(Default)]
pub struct Resources {
    slots: Vec<(&'static str, Option<Cell>)>,
    by_type: FastMap<TypeId, ResourceId>,
    /// How many values were ever added.
    added: u64,
}

#[expect(
    clippy::non_send_fields_in_send_ty,
    reason = "the fields' types do not say that the values are thread-safe"
)]
// SAFETY: only `Resource`s are inserted, and those are `Send + Sync`. Values
// are written through a shared store only by a system whose declared access
// excludes every other user of the same resource.
unsafe impl Send for Resources {}
// SAFETY: as above.
unsafe impl Sync for Resources {}

impl Resources {
    /// `T`'s id, assigned on first use whether or not a value is present.
    /// Also numbers non-send values, whose accesses are told apart the same
    /// way.
    pub fn register<T: 'static>(&mut self) -> ResourceId {
        *self.by_type.entry(TypeId::of::<T>()).or_insert_with(|| {
            let id = u32::try_from(self.slots.len()).expect("out of resource ids");
            self.slots.push((type_name::<T>(), None));
            ResourceId(id)
        })
    }

    pub fn get_id<T: Resource>(&self) -> Option<ResourceId> {
        self.by_type.get(&TypeId::of::<T>()).copied()
    }

    pub fn name(&self, id: ResourceId) -> &'static str {
        self.slots[id.index()].0
    }

    /// Stores `value` and returns the one it replaces.
    pub fn insert<T: Resource>(&mut self, value: T, tick: Tick) -> Option<T> {
        let id = self.register::<T>();
        let slot = &mut self.slots[id.index()].1;
        if let Some(cell) = slot {
            cell.ticks.changed.set(tick);
            let old = cell
                .value
                .get_mut()
                .downcast_mut::<T>()
                .expect("keyed by type");
            return Some(std::mem::replace(old, value));
        }
        self.added += 1;
        *slot = Some(Cell {
            number: self.added,
            value: UnsafeCell::new(Box::new(value)),
            ticks: Ticks::added_at(tick),
        });
        None
    }

    pub fn remove<T: Resource>(&mut self) -> Option<T> {
        let id = self.get_id::<T>()?;
        let cell = self.slots[id.index()].1.take()?;
        let value = cell.value.into_inner().downcast::<T>();
        Some(*value.expect("keyed by type"))
    }

    /// Takes a value out that is about to be [put back](Self::put_back).
    pub fn lend<T: Resource>(&mut self) -> Option<Cell> {
        let id = self.get_id::<T>()?;
        self.slots[id.index()].1.take()
    }

    /// Puts back what [`lend`](Self::lend) took out at `lent`, over anything
    /// that took its place meanwhile, and returns that.
    pub fn put_back<T: Resource>(&mut self, cell: Cell, lent: Tick, now: Tick) -> Option<Cell> {
        // Whoever looked for changes meanwhile found no resource, and will not
        // look that far back again.
        if now > lent {
            cell.ticks.changed.set(now);
        }
        let id = self.register::<T>();
        self.slots[id.index()].1.replace(cell)
    }

    /// # Safety
    ///
    /// Nothing writes the resource while the reference lives.
    #[inline]
    pub unsafe fn get<T: Resource>(&self, id: ResourceId) -> Option<(&T, &Ticks)> {
        let cell = self.slots.get(id.index())?.1.as_ref()?;
        // SAFETY: guaranteed by the caller.
        let value = unsafe { &*cell.value.get() };
        Some((value.downcast_ref().expect("the id of `T`"), &cell.ticks))
    }

    /// # Safety
    ///
    /// Nothing else uses the resource while the reference lives.
    #[inline]
    #[expect(
        clippy::mut_from_ref,
        reason = "the value is in a cell, and the caller guarantees exclusive use"
    )]
    pub unsafe fn get_mut<T: Resource>(&self, id: ResourceId) -> Option<(&mut T, &Ticks)> {
        let cell = self.slots.get(id.index())?.1.as_ref()?;
        // SAFETY: guaranteed by the caller.
        let value = unsafe { &mut *cell.value.get() };
        Some((value.downcast_mut().expect("the id of `T`"), &cell.ticks))
    }
}

impl Drop for Resources {
    fn drop(&mut self) {
        let present = self.slots.iter_mut().filter_map(|(_, slot)| slot.take());
        let mut present: Vec<Cell> = present.collect();
        present.sort_by_key(|cell| cell.number);
        while let Some(newest) = present.pop() {
            drop(newest);
        }
    }
}

/// Shared access to a [`Resource`], as a system parameter.
///
/// The system fails to run if the resource is missing; ask for
/// `Option<Res<T>>` if that is expected.
///
/// ```
/// use flux_ecs::{IntoSystems, Res, ResMut, Resource, Schedule, World};
///
/// #[derive(Resource)]
/// struct Score(u32);
///
/// fn win(mut score: ResMut<Score>) {
///     score.0 += 10;
/// }
/// fn show(score: Res<Score>) {
///     if score.is_changed() {
///         println!("{} points", score.0);
///     }
/// }
///
/// let mut world = World::new();
/// world.insert_resource(Score(0));
/// Schedule::new().add((win, show).chain()).run(&mut world).unwrap();
/// assert_eq!(world.resource::<Score>().unwrap().0, 10);
/// ```
pub struct Res<'w, T: Resource> {
    value: &'w T,
    ticks: &'w Ticks,
    run: Run,
}

impl<'w, T: Resource> Res<'w, T> {
    pub(crate) const fn new(value: &'w T, ticks: &'w Ticks, run: Run) -> Self {
        Self { value, ticks, run }
    }

    /// Whether the resource was inserted since this system last ran.
    #[must_use]
    pub fn is_added(&self) -> bool {
        self.ticks.added.get() > self.run.last
    }

    /// Whether the resource was inserted or written since this system last
    /// ran.
    #[must_use]
    pub fn is_changed(&self) -> bool {
        self.ticks.changed.get() > self.run.last
    }
}

impl<T: Resource> Deref for Res<'_, T> {
    type Target = T;

    #[inline]
    fn deref(&self) -> &T {
        self.value
    }
}

/// Mutable access to a [`Resource`], as a system parameter. It records a
/// change only when it is used to write.
///
/// This is just [`Mut`]. The detour makes the compiler say so if `T` is no
/// resource.
pub type ResMut<'w, T> = <T as Writable>::Mut<'w>;

/// See [`ResMut`].
#[diagnostic::on_unimplemented(
    message = "`{Self}` is not a resource",
    note = "add `#[derive(Resource)]`; a value that is not `Send + Sync` belongs in `NonSendResources` instead"
)]
pub trait Writable {
    /// Mutable access.
    type Mut<'w>
    where
        Self: 'w;
}

impl<T: Resource> Writable for T {
    type Mut<'w> = Mut<'w, T>;
}

/// Values that must stay on one thread, such as a window.
///
/// They live beside a world rather than in it, which is what lets a world be
/// sent to other threads. Pass them to
/// [`Schedule::run_with`](crate::Schedule::run_with); systems reach them with
/// [`NonSend`](crate::NonSend) and [`NonSendMut`](crate::NonSendMut), and run
/// on the calling thread if they do.
#[derive(Default)]
pub struct NonSendResources {
    values: FastMap<TypeId, UnsafeCell<Box<dyn Any>>>,
}

impl NonSendResources {
    /// No values.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Stores `value`, replacing the previous `T`.
    pub fn insert<T: 'static>(&mut self, value: T) {
        self.values
            .insert(TypeId::of::<T>(), UnsafeCell::new(Box::new(value)));
    }

    /// The `T`, if there is one.
    #[must_use]
    pub fn get<T: 'static>(&self) -> Option<&T> {
        // SAFETY: the store is `!Sync`, so systems only reach it through the
        // cell while a schedule borrows it mutably.
        unsafe { self.get_unchecked() }
    }

    /// Mutable access to the `T`, if there is one.
    pub fn get_mut<T: 'static>(&mut self) -> Option<&mut T> {
        self.values
            .get_mut(&TypeId::of::<T>())?
            .get_mut()
            .downcast_mut()
    }

    /// # Safety
    ///
    /// Nothing writes the value while the reference lives.
    pub(crate) unsafe fn get_unchecked<T: 'static>(&self) -> Option<&T> {
        let cell = self.values.get(&TypeId::of::<T>())?;
        // SAFETY: guaranteed by the caller.
        unsafe { &*cell.get() }.downcast_ref()
    }

    /// # Safety
    ///
    /// Nothing else uses the value while the reference lives.
    #[expect(
        clippy::mut_from_ref,
        reason = "the value is in a cell, and the caller guarantees exclusive use"
    )]
    pub(crate) unsafe fn get_mut_unchecked<T: 'static>(&self) -> Option<&mut T> {
        let cell = self.values.get(&TypeId::of::<T>())?;
        // SAFETY: guaranteed by the caller.
        unsafe { &mut *cell.get() }.downcast_mut()
    }
}
