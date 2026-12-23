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

/// When something was added, and when it was last written.
///
/// Atomic because a system may stamp a block from several threads at once.
/// They all write the same tick, and whoever compares it is ordered after
/// them, so relaxed operations are enough.
#[derive(Debug, Default)]
pub struct Ticks {
    added: AtomicU64,
    changed: AtomicU64,
}

impl Ticks {
    pub const fn added_at(tick: Tick) -> Self {
        Self {
            added: AtomicU64::new(tick.0),
            changed: AtomicU64::new(tick.0),
        }
    }

    #[inline]
    pub fn added(&self) -> Tick {
        Tick(self.added.load(Ordering::Relaxed))
    }

    #[inline]
    pub fn changed(&self) -> Tick {
        Tick(self.changed.load(Ordering::Relaxed))
    }

    #[inline]
    pub fn set_changed(&self, tick: Tick) {
        self.changed.store(tick.0, Ordering::Relaxed);
    }

    /// Takes the newer of each tick, so nothing recorded by either is missed.
    pub fn merge(&mut self, other: &Self) {
        let added = self.added.get_mut();
        *added = (*added).max(other.added().0);
        let changed = self.changed.get_mut();
        *changed = (*changed).max(other.changed().0);
    }
}

impl Clone for Ticks {
    fn clone(&self) -> Self {
        Self {
            added: AtomicU64::new(self.added().0),
            changed: AtomicU64::new(self.changed().0),
        }
    }
}

/// Where a write to one value is recorded.
#[derive(Copy, Clone)]
pub struct Stamp<'w> {
    /// The value's own ticks.
    pub own: &'w Ticks,
    /// The ticks it shares with its block, if it is part of one.
    pub block: Option<&'w Ticks>,
    pub run: Run,
}

impl<'w> Stamp<'w> {
    pub const fn of_resource(ticks: &'w Ticks, run: Run) -> Self {
        Self {
            own: ticks,
            block: None,
            run,
        }
    }

    #[inline]
    fn set(&self) {
        self.own.set_changed(self.run.this);
        if let Some(block) = self.block {
            block.set_changed(self.run.this);
        }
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
        self.stamp.own.added() > self.stamp.run.last
    }

    /// Whether the value was added or written since the reader's last run.
    #[must_use]
    pub fn is_changed(&self) -> bool {
        self.stamp.own.changed() > self.stamp.run.last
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
