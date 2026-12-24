//! Entity handles, and the allocator that knows where each entity's data is.

use crate::entity_map::{EntityMap, PAGE};
use std::fmt;
use std::num::NonZeroU32;
use std::ops::Range;

/// A handle to one entity of one world.
///
/// Handles are never reused: once the entity is despawned its handle stays
/// dead, even though the storage behind it is recycled.
#[derive(Copy, Clone, PartialEq, Eq, PartialOrd, Ord)]
pub struct Entity {
    index: u32,
    generation: NonZeroU32,
}

impl Entity {
    /// The handle as an integer, for save files and network messages.
    ///
    /// It means something only to the world that made it. Another world, even
    /// one filled from the save file, may give the same handle to a different
    /// entity, so whoever loads a file keeps a map from old handles to new ones.
    #[must_use]
    pub const fn to_bits(self) -> u64 {
        ((self.generation.get() as u64) << 32) | self.index as u64
    }

    /// The handle [`to_bits`](Self::to_bits) produced, or `None` for an
    /// integer it cannot have produced.
    #[must_use]
    pub const fn from_bits(bits: u64) -> Option<Self> {
        #[expect(clippy::cast_possible_truncation, reason = "takes the halves apart")]
        let (generation, index) = ((bits >> 32) as u32, bits as u32);
        match NonZeroU32::new(generation) {
            Some(generation) => Some(Self { index, generation }),
            None => None,
        }
    }

    /// Position in tables indexed by entity.
    pub(crate) const fn index(self) -> usize {
        self.index as usize
    }
}

impl std::hash::Hash for Entity {
    fn hash<H: std::hash::Hasher>(&self, state: &mut H) {
        state.write_u64(self.to_bits());
    }
}

impl fmt::Debug for Entity {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}v{}", self.index, self.generation)
    }
}

/// Index of a table in its world.
#[derive(Copy, Clone, PartialEq, Eq, PartialOrd, Ord, Hash, Debug)]
pub struct TableId(pub(crate) u32);

impl TableId {
    /// The table of entities without table components; it always exists.
    pub const EMPTY: Self = Self(0);

    /// No table has this id or a higher one.
    pub const END: Self = Self(u32::MAX - 1);

    #[inline]
    pub const fn index(self) -> usize {
        self.0 as usize
    }
}

/// Where an entity's row is.
#[derive(Copy, Clone, PartialEq, Eq, Debug)]
pub struct Location {
    pub table: TableId,
    pub row: u32,
}

/// A [`Location`], or one of two states without: packed, so that a [`Slot`]
/// takes 16 bytes.
#[derive(Copy, Clone, PartialEq, Eq)]
struct State(Location);

impl State {
    /// Dead, or never allocated.
    const FREE: Self = Self(Location {
        table: TableId::END,
        row: 0,
    });
    /// Alive, but its components have not been placed yet.
    const PENDING: Self = Self(Location {
        table: TableId::END,
        row: 1,
    });

    #[inline]
    fn location(self) -> Option<Location> {
        (self.0.table != TableId::END).then_some(self.0)
    }
}

/// What to look at when an entity dies, besides its table. Once set, a tie
/// stays for life, even if the reason is gone.
#[derive(Copy, Clone, PartialEq, Eq, Default, Debug)]
pub struct Ties(u32);

impl Ties {
    pub const NONE: Self = Self(0);
    /// It had a relation to another entity.
    pub const SOURCE: Self = Self(1);
    /// Another entity had a relation to it.
    pub const TARGET: Self = Self(1 << 1);
    /// Someone observed it in particular.
    pub const OBSERVED: Self = Self(1 << 2);
    const OTHERS: u32 = 3;
    /// It was in some sparse set.
    pub const ANY_SET: Self = Self(!0 << Self::OTHERS);

    /// It was in the sparse set at this position in the list of all, or in
    /// one of the few that share its bit.
    pub const fn of_set(position: usize) -> Self {
        let bits = (u32::BITS - Self::OTHERS) as usize;
        Self(1 << Self::OTHERS << (position % bits))
    }

    /// Whether the two have any in common.
    #[inline]
    pub const fn intersects(self, others: Self) -> bool {
        self.0 & others.0 != 0
    }

    #[must_use]
    pub const fn union(self, others: Self) -> Self {
        Self(self.0 | others.0)
    }
}

#[derive(Copy, Clone)]
struct Slot {
    state: State,
    /// The generation of the current entity, or of the next one when free.
    generation: NonZeroU32,
    ties: Ties,
}

impl Default for Slot {
    fn default() -> Self {
        Self {
            state: State::FREE,
            generation: NonZeroU32::MIN,
            ties: Ties::default(),
        }
    }
}

/// Every entity of a world, dead or alive.
///
/// New ids come from three sources, in this order: single dead slots, whole
/// pages that were set aside but not used, and pages never touched.
#[derive(Default)]
pub struct Entities {
    slots: EntityMap<Slot>,
    /// Dead slots; the last one is reused first.
    free: Vec<u32>,
    /// Untouched pages below `next_page`; the last one is used first.
    free_pages: Vec<u32>,
    next_page: u32,
    alive: usize,
}

impl Entities {
    pub const fn len(&self) -> usize {
        self.alive
    }

    /// The slot of `entity`, unless it is dead.
    #[inline]
    fn slot(&self, entity: Entity) -> Option<Slot> {
        let slot = self.slots.get(entity.index());
        (slot.generation == entity.generation && slot.state != State::FREE).then_some(slot)
    }

    pub fn is_alive(&self, entity: Entity) -> bool {
        self.slot(entity).is_some()
    }

    /// Where `entity`'s components are; `None` if it is dead or not placed.
    #[inline]
    pub fn location(&self, entity: Entity) -> Option<Location> {
        self.slot(entity)?.state.location()
    }

    /// A new entity, alive but without a location.
    pub fn alloc(&mut self) -> Entity {
        self.alloc_in(State::PENDING)
    }

    /// A new entity whose row is at `location`.
    #[inline]
    pub fn alloc_at(&mut self, location: Location) -> Entity {
        self.alloc_in(State(location))
    }

    #[inline]
    fn alloc_in(&mut self, state: State) -> Entity {
        let index = self.free.pop().unwrap_or_else(|| self.start_page());
        let slot = self.slots.get_mut(index as usize);
        slot.state = state;
        self.alive += 1;
        Entity {
            index,
            generation: slot.generation,
        }
    }

    /// Frees the slots of an unused page, and returns the first.
    #[cold]
    fn start_page(&mut self) -> u32 {
        let page = self.take_page();
        self.free
            .extend((1..PAGE).rev().map(|offset| index_in(page, offset)));
        index_in(page, 0)
    }

    fn take_page(&mut self) -> u32 {
        self.free_pages.pop().unwrap_or_else(|| {
            self.next_page += 1;
            self.next_page - 1
        })
    }

    /// Adds a new entity to `names` for each of `rows` in `table`: the same as
    /// [`alloc_at`](Self::alloc_at) would yield, but faster for many.
    pub fn alloc_rows(&mut self, table: TableId, mut rows: Range<u32>, names: &mut Vec<Entity>) {
        while !rows.is_empty() {
            if !self.free.is_empty() || rows.len() < PAGE {
                let row = rows.start;
                names.push(self.alloc_at(Location { table, row }));
                rows.start += 1;
                continue;
            }
            let page = self.take_page();
            let slots = self.slots.page_mut(page as usize).iter_mut();
            let first = index_in(page, 0);
            names.extend(
                slots
                    .zip(first..)
                    .zip(rows.by_ref())
                    .map(|((slot, index), row)| {
                        slot.state = State(Location { table, row });
                        Entity {
                            index,
                            generation: slot.generation,
                        }
                    }),
            );
            self.alive += PAGE;
        }
    }

    /// Records where a live entity's row is.
    #[inline]
    pub fn place(&mut self, entity: Entity, location: Location) {
        debug_assert!(self.is_alive(entity), "placed a dead entity");
        self.slots.get_mut(entity.index()).state = State(location);
    }

    /// Where `entity` is, if anywhere yet, and what it is tied to. `None` if it
    /// is dead.
    #[inline]
    pub fn whereabouts(&self, entity: Entity) -> Option<(Option<Location>, Ties)> {
        let slot = self.slot(entity)?;
        Some((slot.state.location(), slot.ties))
    }

    /// The ties of a live entity.
    #[inline]
    pub fn ties(&self, entity: Entity) -> Ties {
        debug_assert!(self.is_alive(entity), "asked about a dead entity");
        self.slots.get(entity.index()).ties
    }

    /// Records a tie of a live entity.
    #[inline]
    pub fn tie(&mut self, entity: Entity, ties: Ties) {
        debug_assert!(self.is_alive(entity), "tied a dead entity");
        let slot = self.slots.get_mut(entity.index());
        slot.ties = slot.ties.union(ties);
    }

    /// Ends the life of `entity`, which is alive, and returns where it was and
    /// what it was tied to.
    #[inline]
    pub fn free(&mut self, entity: Entity) -> (Option<Location>, Ties) {
        debug_assert!(self.is_alive(entity), "freed a dead entity");
        let slot = self.slots.get_mut(entity.index());
        let ties = std::mem::take(&mut slot.ties);
        let location = std::mem::replace(&mut slot.state, State::FREE).location();
        self.alive -= 1;
        // A slot whose generations are used up is retired rather than
        // wrapped, so an old handle can never come back to life.
        if let Some(next) = slot.generation.checked_add(1) {
            slot.generation = next;
            self.free.push(entity.index);
        }
        (location, ties)
    }

    /// The entity a free `index` would produce.
    fn next_at(&self, index: u32) -> Entity {
        Entity {
            index,
            generation: self.slots.get(index as usize).generation,
        }
    }

    fn revive(&mut self, entity: Entity) {
        self.slots.get_mut(entity.index()).state = State::PENDING;
        self.alive += 1;
    }

    /// The page that is `n` pages away from being used.
    fn nth_page(&self, n: usize) -> u32 {
        self.free_pages.len().checked_sub(n + 1).map_or_else(
            || {
                let fresh = u32::try_from(n - self.free_pages.len()).expect("out of entity pages");
                self.next_page
                    .checked_add(fresh)
                    .expect("out of entity pages")
            },
            |position| self.free_pages[position],
        )
    }

    /// The id `lane` reserves after `taken` others.
    ///
    /// Lanes deal out the dead slots one by one and then whole pages, so
    /// they never collide, the outcome does not depend on timing, and a lane
    /// that reserves nothing costs nothing.
    pub fn reserve(&self, lane: Lane, taken: usize) -> Entity {
        let position = lane.index + taken * lane.count;
        if let Some(from_end) = self.free.len().checked_sub(position + 1) {
            return self.next_at(self.free[from_end]);
        }
        let beyond = taken - lane.share_of(self.free.len());
        let page = self.nth_page(lane.index + beyond / PAGE * lane.count);
        self.next_at(index_in(page, beyond % PAGE))
    }

    /// Brings every reserved entity to life, given how many each lane took,
    /// and returns them lane by lane.
    pub fn commit(&mut self, taken: &[usize]) -> Vec<Entity> {
        if taken.iter().all(|&taken| taken == 0) {
            return Vec::new();
        }
        let lanes = |index| Lane {
            index,
            count: taken.len(),
        };
        let dead = self.free.len();
        let reserved: Vec<Entity> = taken
            .iter()
            .enumerate()
            .flat_map(|(index, &taken)| (0..taken).map(move |n| (index, n)))
            .map(|(index, n)| self.reserve(lanes(index), n))
            .collect();

        // Pages each lane started, counted before the free lists change.
        let pages: Vec<usize> = taken
            .iter()
            .enumerate()
            .map(|(index, &taken)| {
                taken
                    .saturating_sub(lanes(index).share_of(dead))
                    .div_ceil(PAGE)
            })
            .collect();
        let rounds = pages.iter().max().map_or(0, |&rounds| rounds);
        let dealt: Vec<(u32, bool)> = (0..rounds * taken.len())
            .map(|n| (self.nth_page(n), n / taken.len() < pages[n % taken.len()]))
            .collect();

        for &entity in &reserved {
            self.revive(entity);
        }
        // Only the dealt end of the list can hold ids that were taken.
        let dealt_slots = taken
            .iter()
            .enumerate()
            .map(|(index, &taken)| {
                let slots = taken.min(lanes(index).share_of(dead));
                slots
                    .checked_sub(1)
                    .map_or(0, |last| index + last * lanes(index).count + 1)
            })
            .max()
            .unwrap_or(0);
        let end = self.free.split_off(dead - dealt_slots);
        let unused = end
            .into_iter()
            .filter(|&index| self.slots.get(index as usize).state == State::FREE);
        self.free.extend(unused);
        self.free_pages
            .truncate(self.free_pages.len().saturating_sub(dealt.len()));
        for &(page, started) in dealt.iter().rev() {
            self.next_page = self.next_page.max(page + 1);
            if started {
                let unused = (0..PAGE)
                    .rev()
                    .map(|offset| index_in(page, offset))
                    .filter(|&index| self.slots.get(index as usize).state == State::FREE);
                self.free.extend(unused);
            } else {
                self.free_pages.push(page);
            }
        }
        reserved
    }
}

/// The entity index at `offset` in `page`.
fn index_in(page: u32, offset: usize) -> u32 {
    u32::try_from(page as usize * PAGE + offset).expect("out of entity indices")
}

/// One of several parties reserving entities at the same time.
#[derive(Copy, Clone, Debug)]
pub struct Lane {
    pub index: usize,
    pub count: usize,
}

impl Lane {
    /// The only party.
    pub const ONLY: Self = Self { index: 0, count: 1 };

    /// How many of `total` things dealt one by one land in this lane.
    const fn share_of(self, total: usize) -> usize {
        (total + self.count - 1 - self.index) / self.count
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use proptest::prelude::*;
    use std::collections::HashSet;

    const HERE: Location = Location {
        table: TableId(3),
        row: 7,
    };

    #[test]
    fn handles_are_eight_bytes_with_a_niche_and_slots_are_compact() {
        assert_eq!(size_of::<Option<Entity>>(), 8);
        assert_eq!(size_of::<Slot>(), 16);
    }

    #[test]
    fn bits_round_trip_and_reject_what_no_handle_produces() {
        let entity = Entities::default().alloc();
        assert_eq!(Entity::from_bits(entity.to_bits()), Some(entity));
        assert_eq!(Entity::from_bits(5), None);
    }

    #[test]
    fn a_recycled_slot_gets_a_new_handle() {
        let mut entities = Entities::default();
        let old = entities.alloc();
        entities.place(old, HERE);
        assert_eq!(entities.free(old), (Some(HERE), Ties::default()));
        let new = entities.alloc();
        assert_eq!(new.index(), old.index());
        assert!(entities.is_alive(new) && !entities.is_alive(old));
        assert_eq!(entities.location(old), None);
    }

    #[test]
    fn many_at_once_are_the_same_as_one_by_one() {
        let count = u32::try_from(3 * PAGE + 7).unwrap();
        let (mut one, mut many) = (Entities::default(), Entities::default());
        for entities in [&mut one, &mut many] {
            let first: Vec<Entity> = (0..10).map(|_| entities.alloc()).collect();
            first.into_iter().step_by(3).for_each(|entity| {
                entities.free(entity);
            });
        }
        let table = TableId(1);
        let single: Vec<Entity> = (0..count)
            .map(|row| one.alloc_at(Location { table, row }))
            .collect();
        let mut names = Vec::new();
        many.alloc_rows(table, 0..count, &mut names);
        assert_eq!(names, single);
        assert_eq!(many.len(), one.len());
        for (row, &entity) in (0..).zip(&names) {
            assert_eq!(many.location(entity), Some(Location { table, row }));
        }
    }

    #[test]
    fn a_reserved_handle_is_not_alive_before_commit() {
        let mut entities = Entities::default();
        let entity = entities.reserve(Lane::ONLY, 0);
        assert!(!entities.is_alive(entity));
        entities.commit(&[1]);
        assert!(entities.is_alive(entity));
        assert_eq!(entities.location(entity), None, "alive, but not placed");
    }

    #[test]
    fn a_slot_retires_after_its_last_generation() {
        let mut entities = Entities::default();
        let first = entities.alloc();
        entities.slots.get_mut(first.index()).generation = NonZeroU32::MAX;
        let last = Entity {
            generation: NonZeroU32::MAX,
            ..first
        };
        entities.free(last);
        assert!(!entities.is_alive(last));
        assert!((0..2 * PAGE).all(|_| entities.alloc().index() != first.index()));
    }

    #[test]
    fn idle_lanes_cost_no_slots() {
        let mut entities = Entities::default();
        let mut taken = [0; 64];
        taken[63] = 10 * PAGE;
        entities.commit(&taken);
        assert_eq!(entities.len(), 10 * PAGE);
        assert_eq!(entities.free, [0_u32; 0]);
        let before = entities.next_page;
        (0..630 * PAGE).for_each(|_| {
            entities.alloc();
        });
        assert_eq!(
            entities.next_page, before,
            "set-aside pages are used up first"
        );
    }

    proptest! {
        #[test]
        #[cfg_attr(miri, ignore = "slow under miri, and the allocator has no unsafe code")]
        fn agrees_with_a_set_of_live_handles(
            ops in prop::collection::vec((0u8..4, 0usize..4096), 1..120),
        ) {
            let mut entities = Entities::default();
            let mut ever = HashSet::new();
            let mut log = Vec::new();
            let mut live = HashSet::new();
            for (op, pick) in ops {
                match op {
                    0 => {
                        let entity = entities.alloc();
                        prop_assert!(ever.insert(entity));
                        live.insert(entity);
                        log.push(entity);
                    }
                    1 | 2 if !log.is_empty() => {
                        let entity = log[pick % log.len()];
                        prop_assert_eq!(entities.is_alive(entity), live.contains(&entity));
                        if live.remove(&entity) {
                            entities.free(entity);
                        }
                    }
                    _ => {
                        let taken = [pick % 7, 0, pick % 3 * 700, pick % 2];
                        for (index, &count) in taken.iter().enumerate() {
                            for n in 0..count {
                                let entity = entities.reserve(Lane { index, count: 4 }, n);
                                prop_assert!(ever.insert(entity), "{:?} reserved twice", entity);
                                live.insert(entity);
                                log.push(entity);
                            }
                        }
                        entities.commit(&taken);
                    }
                }
                prop_assert_eq!(entities.len(), live.len());
            }
            for entity in &log {
                prop_assert_eq!(entities.is_alive(*entity), live.contains(entity));
            }
        }
    }
}
