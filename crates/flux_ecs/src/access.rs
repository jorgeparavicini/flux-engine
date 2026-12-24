//! What a system may touch, and when two of them may not run together.

use crate::component::{ComponentId, Components, Home};
use crate::observer::Trigger;
use crate::resource::{ResourceId, Resources};

/// A set of small integers.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
struct IdSet(Vec<u64>);

impl IdSet {
    fn insert(&mut self, id: usize) {
        if id / 64 >= self.0.len() {
            self.0.resize(id / 64 + 1, 0);
        }
        self.0[id / 64] |= 1 << (id % 64);
    }

    fn contains(&self, id: usize) -> bool {
        self.0
            .get(id / 64)
            .is_some_and(|word| word & (1 << (id % 64)) != 0)
    }

    fn extend(&mut self, other: &Self) {
        other.iter().for_each(|id| self.insert(id));
    }

    fn iter(&self) -> impl Iterator<Item = usize> {
        (0..self.0.len() * 64).filter(|&id| self.contains(id))
    }

    fn is_empty(&self) -> bool {
        self.0.iter().all(|&word| word == 0)
    }

    fn common(&self, other: &Self) -> Option<usize> {
        self.0
            .iter()
            .zip(&other.0)
            .map(|(a, b)| a & b)
            .enumerate()
            .find(|(_, both)| *both != 0)
            .map(|(word, both)| word * 64 + both.trailing_zeros() as usize)
    }

    fn intersects(&self, other: &Self) -> bool {
        self.common(other).is_some()
    }
}

/// What is read and what is written, by id.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
struct Uses {
    /// Everything used, written or not.
    all: IdSet,
    writes: IdSet,
}

impl Uses {
    fn add(&mut self, id: usize, write: bool) {
        self.all.insert(id);
        if write {
            self.writes.insert(id);
        }
    }

    fn merge(&mut self, other: &Self) {
        for id in other.all.iter() {
            self.add(id, other.writes.contains(id));
        }
    }

    fn conflict(&self, other: &Self) -> Option<usize> {
        self.writes
            .common(&other.all)
            .or_else(|| other.writes.common(&self.all))
    }
}

/// Components that every entity in question has, and some that none has.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
struct Limits {
    with: IdSet,
    without: IdSet,
}

impl Limits {
    fn exclude_each_other(&self, other: &Self) -> bool {
        self.with.intersects(&other.without) || other.with.intersects(&self.without)
    }
}

/// What one query touches, and which entities it is limited to.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct QueryAccess {
    components: Uses,
    /// Limits by what tables have.
    tables: Limits,
    /// Limits by what single entities have, in sparse sets or as flags. Entities
    /// told apart like this may still share a block of change ticks.
    rows: Limits,
    /// The components whose changes it looks at by block.
    judged_by_block: IdSet,
    /// Every component it says anything about.
    mentioned: IdSet,
}

impl QueryAccess {
    pub(crate) fn read(&mut self, id: ComponentId) {
        self.components.add(id.index(), false);
    }

    pub(crate) fn write(&mut self, id: ComponentId) {
        self.components.add(id.index(), true);
    }

    /// Limits the query to entities that have component `id`.
    pub(crate) fn require(&mut self, id: ComponentId, home: Home) {
        self.limits(home).with.insert(id.index());
    }

    /// Limits the query to entities that do not have component `id`.
    pub(crate) fn exclude(&mut self, id: ComponentId, home: Home) {
        self.limits(home).without.insert(id.index());
    }

    const fn limits(&mut self, home: Home) -> &mut Limits {
        match home {
            Home::Table => &mut self.tables,
            Home::Set | Home::Flag => &mut self.rows,
        }
    }

    pub(crate) fn judge_by_block(&mut self, id: ComponentId) {
        self.judged_by_block.insert(id.index());
    }

    pub(crate) fn mention(&mut self, id: ComponentId) {
        self.mentioned.insert(id.index());
    }

    pub(crate) fn mentions(&self, id: ComponentId) -> bool {
        self.mentioned.contains(id.index())
    }

    /// Takes over what `other` touches, but not its limits.
    pub(crate) fn touch_like(&mut self, other: &Self) {
        self.components.merge(&other.components);
        self.judged_by_block.extend(&other.judged_by_block);
        self.mentioned.extend(&other.mentioned);
    }

    /// A component that one writes and the other uses, too.
    ///
    /// Whoever judges by block sees what happens to entities it is not limited
    /// to. That is no problem with those of other tables, which share no block.
    fn conflict(&self, other: &Self) -> Option<Contested> {
        let (ours, theirs) = (&self.components, &other.components);
        if self.tables.exclude_each_other(&other.tables) {
            None
        } else if self.rows.exclude_each_other(&other.rows) {
            let judged = ours.writes.common(&other.judged_by_block);
            judged
                .or_else(|| theirs.writes.common(&self.judged_by_block))
                .map(Contested::Block)
        } else {
            ours.conflict(theirs).map(Contested::Component)
        }
    }
}

/// What two accesses fight over.
#[derive(Copy, Clone, PartialEq, Eq, Debug)]
pub enum Contested {
    Component(usize),
    /// A component whose changes one judges by block, while the other writes it for
    /// different entities of the same blocks.
    Block(usize),
    Resource(ResourceId),
    /// One of them uses the whole world.
    World,
}

impl Contested {
    pub fn name(self, components: &Components, resources: &Resources) -> &'static str {
        match self {
            Self::Component(index) | Self::Block(index) => {
                let id = components.ids().nth(index).expect("a registered component");
                components.info(id).name
            }
            Self::Resource(id) => resources.name(id),
            Self::World => "the whole world",
        }
    }
}

/// How much of the world is used beyond what is listed.
#[derive(Copy, Clone, Debug, Default, PartialEq, Eq, PartialOrd, Ord)]
enum Whole {
    #[default]
    None,
    Read,
    /// `&mut World`: nothing else may run.
    Write,
}

/// Everything one system touches.
#[derive(Clone, Debug)]
pub struct SystemAccess {
    system: &'static str,
    queries: Vec<QueryAccess>,
    resources: Uses,
    resource_ids: Vec<ResourceId>,
    whole: Whole,
    /// Values outside the world that are bound to a thread.
    non_send: Uses,
    /// Whether entities or relations are looked at, which no other system can
    /// change meanwhile, but `&mut World` could.
    reads_structure: bool,
    /// How many `Commands` the system has, up to and including this.
    commands: usize,
    /// How many of those were there before.
    earlier_commands: usize,
    trigger: Option<Trigger>,
}

impl SystemAccess {
    /// Nothing yet, for the named system.
    pub(crate) fn new(system: &'static str) -> Self {
        Self {
            system,
            queries: Vec::new(),
            resources: Uses::default(),
            resource_ids: Vec::new(),
            whole: Whole::None,
            non_send: Uses::default(),
            reads_structure: false,
            commands: 0,
            earlier_commands: 0,
            trigger: None,
        }
    }

    /// For one parameter of this system, to be [merged](Self::merge) once it
    /// is known not to conflict.
    pub(crate) fn nested(&self) -> Self {
        self.nested_in(self.system)
    }

    /// [`nested`](Self::nested), for a part of the system with a name of its
    /// own.
    pub(crate) fn nested_in(&self, part: &'static str) -> Self {
        Self {
            commands: self.commands,
            earlier_commands: self.commands,
            ..Self::new(part)
        }
    }

    pub(crate) const fn system(&self) -> &'static str {
        self.system
    }

    pub(crate) fn add_query(&mut self, query: QueryAccess) {
        self.queries.push(query);
    }

    pub(crate) fn add_resource(&mut self, id: ResourceId, write: bool) {
        self.resources.add(id.index(), write);
        self.resource_ids.push(id);
    }

    pub(crate) const fn read_world(&mut self) {
        if matches!(self.whole, Whole::None) {
            self.whole = Whole::Read;
        }
    }

    pub(crate) const fn write_world(&mut self) {
        self.whole = Whole::Write;
    }

    /// Pins the system to the thread that runs the schedule.
    pub(crate) fn add_non_send(&mut self, id: ResourceId, write: bool) {
        self.non_send.add(id.index(), write);
        self.resource_ids.push(id);
    }

    pub(crate) const fn read_structure(&mut self) {
        self.reads_structure = true;
    }

    /// Registers one more [`Commands`](crate::Commands) and returns its
    /// position among them.
    pub(crate) const fn add_commands(&mut self) -> usize {
        self.commands += 1;
        self.commands - 1
    }

    /// Makes the system an observer.
    pub(crate) const fn react_to(&mut self, trigger: Trigger) {
        self.trigger = Some(trigger);
    }

    /// What sets it off, if it is an observer.
    pub(crate) const fn trigger(&self) -> Option<Trigger> {
        self.trigger
    }

    pub(crate) fn uses_non_send(&self) -> bool {
        !self.non_send.all.is_empty()
    }

    pub(crate) const fn commands(&self) -> usize {
        self.commands
    }

    pub(crate) fn is_exclusive(&self) -> bool {
        self.whole == Whole::Write
    }

    /// Whether nothing is written, now or later.
    pub(crate) fn is_read_only(&self) -> bool {
        self.commands == 0 && !self.writes() && self.non_send.writes.is_empty()
    }

    /// Whether anything of the world is written.
    fn writes(&self) -> bool {
        let mut queries = self.queries.iter();
        self.is_exclusive()
            || !self.resources.writes.is_empty()
            || queries.any(|query| !query.components.writes.is_empty())
    }

    /// Whether anything of the world is touched.
    fn uses_world(&self) -> bool {
        self.whole > Whole::None
            || self.reads_structure
            || self.commands > self.earlier_commands
            || !self.queries.is_empty()
            || !self.resources.all.is_empty()
    }

    /// What keeps the two from running at the same time, if anything.
    pub(crate) fn conflict(&self, other: &Self) -> Option<Contested> {
        if (self.whole > Whole::None && other.writes())
            || (other.whole > Whole::None && self.writes())
            || self.is_disturbed_by(other)
        {
            return Some(Contested::World);
        }
        let contested = self.resources.conflict(&other.resources);
        if let Some(index) = contested.or_else(|| self.non_send.conflict(&other.non_send)) {
            let mut ids = self.resource_ids.iter().chain(&other.resource_ids);
            let id = ids.find(|id| id.index() == index).expect("one of them");
            return Some(Contested::Resource(*id));
        }
        self.queries.iter().find_map(|query| {
            let mut others = other.queries.iter();
            others.find_map(|other| query.conflict(other))
        })
    }

    /// Whether one could change the world under what the other prepared, even
    /// if they take turns.
    pub(crate) fn is_disturbed_by(&self, other: &Self) -> bool {
        (self.is_exclusive() && other.uses_world()) || (other.is_exclusive() && self.uses_world())
    }

    /// What keeps the two from being in the same stage of a schedule, if
    /// anything. A system with the whole world runs by itself, even next to
    /// those that touch nothing of it.
    pub(crate) fn rules_out(&self, other: &Self) -> Option<Contested> {
        if self.is_exclusive() || other.is_exclusive() {
            return Some(Contested::World);
        }
        self.conflict(other)
    }

    /// Adds everything `other` touches, which was [`nested`](Self::nested) in
    /// this one or uses no commands.
    pub(crate) fn merge(&mut self, other: &Self) {
        self.queries.extend(other.queries.iter().cloned());
        self.resources.merge(&other.resources);
        self.non_send.merge(&other.non_send);
        self.resource_ids.extend(&other.resource_ids);
        self.whole = self.whole.max(other.whole);
        self.reads_structure |= other.reads_structure;
        self.trigger = self.trigger.or(other.trigger);
        // A nested access counts on from this one.
        self.commands = self.commands.max(other.commands);
    }
}
