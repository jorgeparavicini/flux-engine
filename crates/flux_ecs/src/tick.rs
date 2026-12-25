//! The world's clock, and values that know when they changed.

use std::fmt;
use std::ops::{Deref, DerefMut};
use std::sync::atomic::{AtomicU64, Ordering};

/// A point in a world's history. Every write is stamped with the tick it
/// happened at, and every reader remembers the tick it last ran at.
#[derive(Copy, Clone, PartialEq, Eq, PartialOrd, Ord, Debug, Default)]
pub struct Tick(u64);

impl Tick {
    /// Before anything happened: a reader that last ran here sees every write.
    pub const ZERO: Self = Self(0);

    #[must_use]
    pub(crate) const fn after(self, steps: u64) -> Self {
        Self(self.0 + steps)
    }
}

/// When one execution last looked at the world, and when it is happening.
#[derive(Copy, Clone, Debug)]
pub struct Run {
    pub last: Tick,
    pub this: Tick,
}

/// How far something a system reads by itself has got: the next event, say, or
/// when it last looked. If a run fails, the next one starts where that one did.
pub struct Kept<T> {
    pub value: T,
    /// The value the latest run started with, and when that was.
    started: (T, Tick),
}

impl<T: Copy> Kept<T> {
    pub const fn new(value: T) -> Self {
        Self {
            value,
            started: (value, Tick::ZERO),
        }
    }

    /// Call this in every run, before using the value. Returns whether it is the
    /// first time in this run.
    pub fn begin(&mut self, run: Run) -> bool {
        let (value, tick) = self.started;
        if tick == run.this {
            return false;
        }
        // A system only remembers runs that did not fail.
        if tick > run.last {
            self.value = value;
        }
        self.started = (self.value, run.this);
        true
    }
}

/// A tick that several threads may use at once. Nothing else hangs on when they
/// see each other's writes, so relaxed operations are enough.
#[derive(Debug, Default)]
pub struct AtomicTick(AtomicU64);

impl AtomicTick {
    pub const fn new(tick: Tick) -> Self {
        Self(AtomicU64::new(tick.0))
    }

    #[inline]
    pub fn get(&self) -> Tick {
        Tick(self.0.load(Ordering::Relaxed))
    }

    #[inline]
    pub fn set(&self, tick: Tick) {
        self.0.store(tick.0, Ordering::Relaxed);
    }

    /// Records `tick` unless there is a newer one. For ticks shared by values
    /// that several threads may write at once.
    #[inline]
    pub fn raise(&self, tick: Tick) {
        // Usually somebody has been here in the same run, or nobody else is.
        if self.get() < tick {
            self.0.fetch_max(tick.0, Ordering::Relaxed);
        }
    }

    /// Takes over `other` if it is newer.
    #[inline]
    fn merge(&mut self, other: &Self) {
        let other = other.get().0;
        let own = self.0.get_mut();
        if other > *own {
            *own = other;
        }
    }
}

/// When something was added, and when it was last written.
#[derive(Debug, Default)]
pub struct Ticks {
    pub added: AtomicTick,
    pub changed: AtomicTick,
}

impl Ticks {
    pub const fn added_at(tick: Tick) -> Self {
        Self {
            added: AtomicTick::new(tick),
            changed: AtomicTick::new(tick),
        }
    }

    pub fn copy_of(ticks: TicksRef<'_>) -> Self {
        Self {
            added: AtomicTick::new(ticks.added.get()),
            changed: AtomicTick::new(ticks.changed.get()),
        }
    }

    pub const fn by_ref(&self) -> TicksRef<'_> {
        TicksRef {
            added: &self.added,
            changed: &self.changed,
        }
    }

    /// Takes the newer of each tick, so nothing recorded by either is missed.
    pub fn merge(&mut self, other: TicksRef<'_>) {
        self.added.merge(other.added);
        self.changed.merge(other.changed);
    }
}

/// [`Ticks`], wherever each of the two is.
#[derive(Copy, Clone)]
pub struct TicksRef<'w> {
    pub added: &'w AtomicTick,
    pub changed: &'w AtomicTick,
}

/// The [`Ticks`] of many rows. The two are apart, as whoever goes through all
/// of them usually wants one.
#[derive(Default)]
pub struct RowTicks {
    pub added: Vec<AtomicTick>,
    pub changed: Vec<AtomicTick>,
}

impl RowTicks {
    #[inline]
    pub fn get(&self, row: usize) -> TicksRef<'_> {
        TicksRef {
            added: &self.added[row],
            changed: &self.changed[row],
        }
    }

    #[inline]
    pub fn push(&mut self, ticks: TicksRef<'_>) {
        self.added.push(AtomicTick::new(ticks.added.get()));
        self.changed.push(AtomicTick::new(ticks.changed.get()));
    }

    /// Adds rows up to `end`, all added at `now`.
    pub fn extend_to(&mut self, end: usize, now: Tick) {
        for ticks in [&mut self.added, &mut self.changed] {
            ticks.resize_with(end, || AtomicTick::new(now));
        }
    }

    #[inline]
    pub fn swap_remove(&mut self, row: usize) {
        self.added.swap_remove(row);
        self.changed.swap_remove(row);
    }

    pub fn shrink_to_fit(&mut self) {
        self.added.shrink_to_fit();
        self.changed.shrink_to_fit();
    }
}

/// Where a write to one value is recorded.
#[derive(Copy, Clone)]
pub struct Stamp<'w> {
    /// The value's own ticks.
    pub own: TicksRef<'w>,
    /// The tick it shares with its block, if it is part of one.
    pub block: Option<&'w AtomicTick>,
    pub run: Run,
}

impl<'w> Stamp<'w> {
    pub const fn of_resource(ticks: &'w Ticks, run: Run) -> Self {
        Self {
            own: ticks.by_ref(),
            block: None,
            run,
        }
    }

    #[inline]
    fn set(&self) {
        self.own.changed.set(self.run.this);
        if let Some(block) = self.block {
            block.raise(self.run.this);
        }
    }
}

/// Shared access to a component or resource, with what is known about its
/// changes. As a system parameter it is called [`Res`](crate::Res); in a query,
/// ask for it in place of `&T`:
///
/// ```
/// use flux_ecs::{Component, Query, Ref, World};
///
/// #[derive(Component)]
/// #[component(tracked)]
/// struct Health(u32);
///
/// fn draw_bars(healths: Query<Ref<Health>>) {
///     for health in &healths {
///         let color = if health.is_changed() { "red" } else { "green" };
///         println!("{} in {color}", health.0);
///     }
/// }
/// # let mut world = World::new();
/// # world.spawn(Health(3));
/// # world.run_system(draw_bars).unwrap();
/// ```
///
/// Only for components that are [`Tracked`](crate::Tracked) or
/// [`Immutable`](crate::Immutable), and for resources.
pub struct Ref<'w, T> {
    value: &'w T,
    ticks: TicksRef<'w>,
    run: Run,
}

impl<T> Copy for Ref<'_, T> {}

impl<T> Clone for Ref<'_, T> {
    fn clone(&self) -> Self {
        *self
    }
}

impl<'w, T> Ref<'w, T> {
    pub(crate) const fn new(value: &'w T, ticks: TicksRef<'w>, run: Run) -> Self {
        Self { value, ticks, run }
    }

    /// The value, for as long as the world is borrowed.
    #[must_use]
    pub const fn into_inner(self) -> &'w T {
        self.value
    }

    /// Whether it was added since this system last ran.
    #[must_use]
    pub fn is_added(&self) -> bool {
        self.ticks.added.get() > self.run.last
    }

    /// Whether it was added or written since this system last ran.
    #[must_use]
    pub fn is_changed(&self) -> bool {
        self.ticks.changed.get() > self.run.last
    }
}

impl<T: fmt::Debug> fmt::Debug for Ref<'_, T> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        self.value.fmt(f)
    }
}

impl<T> Deref for Ref<'_, T> {
    type Target = T;

    #[inline]
    fn deref(&self) -> &T {
        self.value
    }
}

/// Mutable access that records a change only when it is used to write.
///
/// Reading through it, or fetching it and doing nothing, changes nothing.
pub struct Mut<'w, T> {
    value: &'w mut T,
    stamp: Stamp<'w>,
}

impl<'w, T> Mut<'w, T> {
    pub(crate) const fn new(value: &'w mut T, stamp: Stamp<'w>) -> Self {
        Self { value, stamp }
    }

    /// Whether the value was added since the reader's last run.
    #[must_use]
    pub fn is_added(&self) -> bool {
        self.stamp.own.added.get() > self.stamp.run.last
    }

    /// Whether the value was added or written since the reader's last run.
    #[must_use]
    pub fn is_changed(&self) -> bool {
        self.stamp.own.changed.get() > self.stamp.run.last
    }

    /// Writes `value` only if it differs, so that nothing else reacts to a
    /// change that was none. Returns whether it wrote.
    pub fn set_if_neq(&mut self, value: T) -> bool
    where
        T: PartialEq,
    {
        let differs = *self.value != value;
        if differs {
            **self = value;
        }
        differs
    }

    /// Records a change without making one, for values that change in ways that
    /// are not seen, such as behind a lock.
    pub fn set_changed(&mut self) {
        self.stamp.set();
    }

    /// Mutable access that records nothing.
    pub const fn bypass_change_detection(&mut self) -> &mut T {
        self.value
    }

    /// The plain reference, recorded as a change.
    #[must_use]
    pub fn into_inner(self) -> &'w mut T {
        self.stamp.set();
        self.value
    }
}

impl<T> Deref for Mut<'_, T> {
    type Target = T;

    #[inline]
    fn deref(&self) -> &T {
        self.value
    }
}

impl<T> DerefMut for Mut<'_, T> {
    #[inline]
    fn deref_mut(&mut self) -> &mut T {
        self.stamp.set();
        self.value
    }
}

impl<T: fmt::Debug> fmt::Debug for Mut<'_, T> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        self.value.fmt(f)
    }
}
