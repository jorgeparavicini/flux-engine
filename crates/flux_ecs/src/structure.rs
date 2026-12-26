//! Structural change: the only module that moves rows, writes entity
//! locations and maintains relation links.
//!
//! No operation here runs user code while rows, locations and links disagree.
//! Values that leave are dropped last, when a panicking destructor can do no
//! more than leak the values after it. Values that are replaced are handed
//! back to the caller, in the [`Incoming`] that brought the new ones.

use crate::Entity;
use crate::bundle::{Bundle, BundleId, BundleInfo, BundleOf, Bundles, Visitor};
use crate::component::{Component, ComponentId, Components, Home};
use crate::entity::{Entities, Location, TableId, Ties};
use crate::hash::RecentMap;
use crate::reaction::Lifecycle;
use crate::relation::{Links, RelationKind};
use crate::requirement::Value;
use crate::storage::{AbortOnUnwind, Column, Flags, Place, SparseSet, Table, Tables};
use crate::tick::Tick;
use std::marker::PhantomData;
use std::mem::ManuallyDrop;
use std::ops::Range;
use std::ptr::NonNull;
use std::sync::atomic::{AtomicU64, Ordering};

/// Tells worlds apart, so that nothing prepared for one is used on another.
#[derive(Copy, Clone, PartialEq, Eq, Debug)]
pub struct WorldId(u64);

/// Every one is new.
impl Default for WorldId {
    fn default() -> Self {
        static NEXT: AtomicU64 = AtomicU64::new(0);
        Self(NEXT.fetch_add(1, Ordering::Relaxed))
    }
}

/// Every entity of a world and every component value.
#[derive(Default)]
pub struct Structure {
    /// The world this belongs to.
    pub(crate) world: WorldId,
    pub(crate) components: Components,
    pub(crate) entities: Entities,
    pub(crate) tables: Tables,
    /// By component id; `None` for components kept elsewhere.
    sets: Vec<Option<SparseSet>>,
    /// The components kept in sparse sets.
    set_ids: Vec<ComponentId>,
    /// Those of them where something reacts when a component leaves.
    reacting_sets: Ties,
    /// Whether something reacts when a flag leaves.
    has_reacting_flags: bool,
    relations: Vec<RelationIndex>,
    pub(crate) bundles: Bundles,
    inserts: Plans<InsertPlan>,
    removals: Plans<RemovePlan>,
}

/// One plan per table and bundle, made when first needed.
struct Plans<P> {
    list: Vec<P>,
    by_key: RecentMap<(TableId, BundleId), usize>,
}

impl<P> Default for Plans<P> {
    fn default() -> Self {
        Self {
            list: Vec::new(),
            by_key: RecentMap::default(),
        }
    }
}

impl<P> Plans<P> {
    #[inline]
    fn find(&mut self, table: TableId, bundle: BundleId) -> Option<usize> {
        self.by_key.get((table, bundle))
    }

    fn add(&mut self, table: TableId, bundle: BundleId, plan: P) -> usize {
        self.list.push(plan);
        self.by_key.insert((table, bundle), self.list.len() - 1);
        self.list.len() - 1
    }
}

/// One relation and its links.
pub struct RelationIndex {
    pub id: ComponentId,
    pub kind: RelationKind,
    pub links: Links,
}

/// What inserting a bundle into an entity of some table takes.
struct InsertPlan {
    to: TableId,
    /// Column pairs (from, to) of the components the entity keeps.
    kept: Box<[(usize, usize)]>,
    /// One per bundle component, in visiting order.
    fields: Box<[Field]>,
    /// Required components the entity may lack, by position in the bundle's
    /// list, and where they go.
    defaults: Box<[(usize, Field)]>,
    /// The sparse sets that something goes to.
    sets: Ties,
    /// Whether all there is goes to new columns.
    is_dense: bool,
}

/// Where a bundle component goes.
#[derive(Copy, Clone)]
enum Field {
    /// A column the entity did not have.
    New(usize),
    /// A column that already holds a value.
    Replace(usize),
    /// A sparse set, where only the entity itself tells if it had a value.
    Set(ComponentId),
    /// A flag of the table, with the same reservation.
    Flag(ComponentId),
}

/// What removing a bundle from an entity of some table takes.
struct RemovePlan {
    to: TableId,
    kept: Box<[(usize, usize)]>,
    /// The removed columns whose values need dropping.
    drops: Box<[usize]>,
}

/// Some of a bundle's components, by position.
#[derive(Copy, Clone)]
pub struct Positions(u128);

impl Positions {
    pub const NONE: Self = Self(0);
    const ALL: Self = Self(u128::MAX);

    pub const fn contains(self, position: usize) -> bool {
        self.0 & (1 << position) != 0
    }

    const fn insert(&mut self, position: usize) {
        self.0 |= 1 << position;
    }
}

/// A bundle on its way into storage. Afterwards it holds the values that were
/// replaced. Whatever it holds is dropped with it.
pub struct Incoming<B: Bundle> {
    /// Its fields may be moved out of, and this moved around afterwards, which
    /// `ManuallyDrop` allows whatever they own.
    bundle: ManuallyDrop<B>,
    /// The components that hold a value.
    held: Positions,
    /// What comes along because the bundle requires it.
    defaults: Option<Vec<Missing>>,
}

impl<B: Bundle> Incoming<B> {
    const fn new(bundle: B) -> Self {
        Self {
            bundle: ManuallyDrop::new(bundle),
            held: Positions::ALL,
            defaults: None,
        }
    }

    /// Asks the bundle's relations for their targets, in visiting order. This runs
    /// user code, so it comes before anything changes, and nobody asks again.
    pub fn targets(&mut self) -> Vec<Entity> {
        struct Reader(Vec<Entity>);
        impl Visitor for Reader {
            unsafe fn field<T: Component>(&mut self, value: *mut T) {
                if let Some(kind) = T::RELATION {
                    // SAFETY: it is a `T`, which the kind describes.
                    self.0.push(unsafe { kind.target(value.cast()) });
                }
            }
        }

        assert!(
            self.held.0 == Positions::ALL.0,
            "values have been moved out"
        );
        let mut reader = Reader(Vec::new());
        // SAFETY: the bundle is ours, and holds all its values.
        unsafe { B::visit(&raw mut *self.bundle, &mut reader) };
        reader.0
    }

    /// The components that hold a value: all of them until inserted, then
    /// those that replaced one.
    pub const fn held(&self) -> Positions {
        self.held
    }
}

impl<B: Bundle> Drop for Incoming<B> {
    fn drop(&mut self) {
        /// Drops the fields of a bundle that hold a value.
        struct Dropper {
            position: usize,
            held: Positions,
        }
        impl Visitor for Dropper {
            unsafe fn field<T: Component>(&mut self, value: *mut T) {
                if self.held.contains(self.position) {
                    // SAFETY: it holds a value, which is dropped only here.
                    unsafe { value.drop_in_place() };
                }
                self.position += 1;
            }
        }

        if std::mem::needs_drop::<B>() && self.held.0 != 0 {
            let mut dropper = Dropper {
                position: 0,
                held: self.held,
            };
            // SAFETY: the bundle is ours and not used again.
            unsafe { B::visit(&raw mut *self.bundle, &mut dropper) };
        }
    }
}

/// A bundle on its way to an entity that exists.
///
/// It knows where the entity is. That stays true until it is
/// [inserted](Structure::insert), because all that may run in between are hooks
/// and observers, which cannot move anything.
pub struct Insertion<B: Bundle> {
    incoming: Incoming<B>,
    /// Where the bundle's relations point, if it has any.
    targets: Option<Vec<Entity>>,
    bundle: BundleId,
    entity: Entity,
    location: Option<Location>,
    ties: Ties,
}

/// What came of an [`Insertion`]. The values that were replaced are dropped with
/// it.
pub struct Inserted<B: Bundle> {
    /// Holds what the bundle replaced.
    pub replaced: Incoming<B>,
    /// What the entity got in addition because the bundle requires it.
    pub required: Vec<ComponentId>,
}

impl Structure {
    /// `T`'s id, with the storage it needs in place.
    pub(crate) fn register<T: Component>(&mut self) -> ComponentId {
        let id = self.components.register::<T>();
        self.prepare_storage();
        id
    }

    /// `B`'s id, with the storage its components need in place.
    ///
    /// # Panics
    ///
    /// If `B` contains a component twice, or too many.
    #[inline]
    pub(crate) fn register_bundle<B: Bundle>(&mut self) -> BundleOf<B> {
        let known = self.bundles.get::<B>();
        known.unwrap_or_else(|| self.register_new_bundle::<B>())
    }

    #[cold]
    fn register_new_bundle<B: Bundle>(&mut self) -> BundleOf<B> {
        let mut ids = Vec::new();
        B::register(&mut self.components, &mut ids);
        // Even if the bundle is rejected, its components are known now.
        self.prepare_storage();
        self.bundles.add::<B>(ids, &self.components)
    }

    #[inline]
    fn prepare_storage(&mut self) {
        if self.sets.len() < self.components.len() {
            self.prepare_new_storage();
        }
    }

    #[cold]
    fn prepare_new_storage(&mut self) {
        for id in self.components.ids().skip(self.sets.len()) {
            let info = self.components.info(id);
            let has_set = info.home == Home::Set;
            let set = has_set.then(|| SparseSet::new(Table::new([id].into(), &self.components)));
            // Running out of memory must not leave anything listed twice.
            self.sets.reserve(1);
            self.set_ids.reserve(1);
            self.relations.reserve(1);
            self.sets.push(set);
            if has_set {
                self.set_ids.push(id);
            }
            if let Some(kind) = info.relation {
                self.relations.push(RelationIndex {
                    id,
                    kind,
                    links: Links::default(),
                });
            }
        }
        self.update_reacting();
    }

    pub(crate) fn shrink_to_fit(&mut self) {
        self.tables.iter_mut().for_each(Table::shrink_to_fit);
        let sets = self.sets.iter_mut().flatten();
        sets.for_each(SparseSet::shrink_to_fit);
    }

    #[must_use]
    pub(crate) fn set(&self, id: ComponentId) -> Option<&SparseSet> {
        self.sets[id.index()].as_ref()
    }

    /// The components in sparse sets that `entity` has.
    pub(crate) fn sets_of(&self, entity: Entity) -> impl Iterator<Item = ComponentId> {
        let is_alive = self.entities.is_alive(entity);
        let ties = is_alive.then(|| self.entities.ties(entity));
        sets_among(&self.set_ids, ties.unwrap_or_default())
            .filter(move |&id| self.set(id).is_some_and(|set| set.row(entity).is_some()))
    }

    /// Whether there may be more to despawning an entity than taking it out of
    /// storage, given where it is and its ties.
    #[inline]
    #[must_use]
    pub(crate) fn may_react_to_despawn(&self, location: Option<Location>, ties: Ties) -> bool {
        ties.intersects(Ties::TARGET.union(Ties::OBSERVED).union(self.reacting_sets))
            || location.is_some_and(|at| {
                let table = self.tables.get(at.table);
                !table.reacting_to_leaving().is_empty()
                    || (self.has_reacting_flags && !table.flags().is_empty())
            })
    }

    /// The components of `entity` that something reacts to when they leave.
    #[must_use]
    pub(crate) fn reacting_to_despawn(&self, entity: Entity) -> Vec<ComponentId> {
        let reacts = |id: &ComponentId| self.components.info(*id).reactions.on_leaving();
        self.components_of(entity).filter(reacts).collect()
    }

    /// Records whether `lifecycle` of component `id` is observed.
    pub(crate) fn observe(&mut self, id: ComponentId, lifecycle: Lifecycle, yes: bool) {
        let info = self.components.info_mut(id);
        let has_hook = info.hooks.get(lifecycle).is_some();
        info.reactions.set(lifecycle, yes || has_hook);
        self.bundles.update_reactions(&self.components);
        self.tables.update_reactions(&self.components);
        self.update_reacting();
    }

    fn update_reacting(&mut self) {
        let reacts = |id: ComponentId| self.components.info(id).reactions.on_leaving();
        let is_flag = |&id: &ComponentId| self.components.info(id).home == Home::Flag;
        self.has_reacting_flags = self.components.ids().filter(is_flag).any(reacts);
        let sets = self.set_ids.iter().enumerate();
        self.reacting_sets = sets
            .filter(|(_, id)| reacts(**id))
            .fold(Ties::NONE, |ties, (n, _)| ties.union(Ties::of_set(n)));
    }

    #[must_use]
    pub(crate) fn relations(&self) -> &[RelationIndex] {
        &self.relations
    }

    /// The links of relation `id`.
    #[must_use]
    pub(crate) fn links(&self, id: ComponentId) -> Option<&Links> {
        let index = self.relations.iter().find(|index| index.id == id)?;
        Some(&index.links)
    }

    /// Where `entity`'s value of component `id` is.
    #[inline]
    #[must_use]
    pub(crate) fn find(&self, entity: Entity, id: ComponentId) -> Option<Place<'_>> {
        let location = self.entities.location(entity)?;
        let (table, row) = (self.tables.get(location.table), location.row as usize);
        let (column, row) = match self.components.info(id).home {
            Home::Table => (table.column(table.column_index(id)?), row),
            Home::Set => {
                let set = self.set(id)?;
                (set.table().column(0), set.row(entity)?)
            }
            Home::Flag => {
                let flags = table.flags().get(id).filter(|flags| flags.has(row))?;
                return Some(Place {
                    value: self.components.info(id).layout.dangling_ptr().as_ptr(),
                    row,
                    changes: flags.history().changes(),
                });
            }
        };
        // SAFETY: the row exists.
        Some(unsafe { column.place(row) })
    }

    /// The components of a live entity.
    pub(crate) fn components_of(&self, entity: Entity) -> impl Iterator<Item = ComponentId> {
        let location = self.entities.location(entity);
        let at = location.map(|at| (self.tables.get(at.table), at.row as usize));
        let in_table = at.map_or(&[][..], |(table, _)| table.components());
        let flags = at
            .into_iter()
            .flat_map(|(table, row)| table.flags().of(row));
        let flags = flags.map(Flags::id);
        in_table
            .iter()
            .copied()
            .chain(self.sets_of(entity))
            .chain(flags)
    }

    /// The position of the plan for inserting `bundle` into an entity of
    /// table `from`.
    fn insert_plan(&mut self, from: TableId, bundle: BundleId) -> usize {
        if let Some(plan) = self.inserts.find(from, bundle) {
            return plan;
        }
        let ids = &self.bundles.info(bundle).components;
        let required = &self.bundles.info(bundle).required;
        let required = required.iter().map(|requirement| requirement.id);
        let all = || ids.iter().copied().chain(required.clone());
        let home = |id: ComponentId| self.components.info(id).home;
        let mut target = self.tables.get(from).components().to_vec();
        target.extend(all().filter(|&id| home(id) == Home::Table));
        target.sort_unstable();
        target.dedup();
        let to = self.tables.get_or_create(&target, &self.components);

        let (before, after) = (self.tables.get(from), self.tables.get(to));
        let field = |id| match (home(id), after.column_index(id)) {
            (Home::Set, _) => Field::Set(id),
            (Home::Flag, _) => Field::Flag(id),
            (Home::Table, Some(column)) if before.has(id) => Field::Replace(column),
            (Home::Table, Some(column)) => Field::New(column),
            (Home::Table, None) => unreachable!("it is among the target's components"),
        };
        let defaults = required.clone().map(field).enumerate();
        let sets = self.set_ids.iter().enumerate();
        let sets = sets.filter(|(_, set)| all().any(|id| id == **set));
        let sets = sets.fold(Ties::NONE, |ties, (n, _)| ties.union(Ties::of_set(n)));
        let plan = InsertPlan {
            to,
            kept: shared_columns(before, after),
            fields: ids.iter().copied().map(field).collect(),
            defaults: defaults
                .filter(|(_, field)| !matches!(field, Field::Replace(_)))
                .collect(),
            sets,
            is_dense: required.len() == 0 && all().all(|id| home(id) == Home::Table),
        };
        self.inserts.add(from, bundle, plan)
    }

    /// The position of the plan for removing `bundle` from an entity of table
    /// `from`.
    fn remove_plan(&mut self, from: TableId, bundle: BundleId) -> usize {
        if let Some(plan) = self.removals.find(from, bundle) {
            return plan;
        }
        let ids = &self.bundles.info(bundle).components;
        let mut target = self.tables.get(from).components().to_vec();
        target.retain(|id| !ids.contains(id));
        let to = self.tables.get_or_create(&target, &self.components);

        let (before, after) = (self.tables.get(from), self.tables.get(to));
        let is_removed = |&column: &usize| !after.has(before.components()[column]);
        let plan = RemovePlan {
            to,
            kept: shared_columns(before, after),
            drops: before.drops().iter().copied().filter(is_removed).collect(),
        };
        self.removals.add(from, bundle, plan)
    }

    /// Gets ready to spawn entities with exactly the components of a bundle.
    #[inline]
    pub(crate) fn spawner<B: Bundle>(
        &mut self,
        BundleOf { id, .. }: BundleOf<B>,
        tick: Tick,
    ) -> Spawner<'_, B> {
        let plan = self.insert_plan(TableId::EMPTY, id);
        let plan = &self.inserts.list[plan];
        Spawner {
            entities: &mut self.entities,
            table: self.tables.get_mut(plan.to),
            sets: &mut self.sets,
            components: &self.components,
            info: self.bundles.info(id),
            plan,
            tick,
            _bundle: PhantomData,
        }
    }

    /// Prepares to insert `bundle` into `entity`, along with
    /// the components that it requires and the entity lacks. `None` if the
    /// entity is dead. This runs user code, so it comes before anything else.
    pub(crate) fn prepare<B: Bundle>(
        &mut self,
        entity: Entity,
        BundleOf { id, .. }: BundleOf<B>,
        bundle: B,
    ) -> Option<Insertion<B>> {
        let (location, ties) = self.entities.whereabouts(entity)?;
        let mut incoming = Incoming::new(bundle);
        if !self.bundles.info(id).required.is_empty() {
            let from = location.map_or(TableId::EMPTY, |location| location.table);
            let plan = self.insert_plan(from, id);
            let plan = &self.inserts.list[plan];
            let has = |id| self.find(entity, id).is_some();
            incoming.defaults = make_defaults(plan, self.bundles.info(id), &self.components, has);
        }
        let has_relations = !self.bundles.info(id).relations.is_empty();
        Some(Insertion {
            targets: has_relations.then(|| incoming.targets()),
            incoming,
            bundle: id,
            entity,
            location,
            ties,
        })
    }

    /// Swaps a bundle into its entity. One without a location gets one.
    pub(crate) fn insert<B: Bundle>(&mut self, insertion: Insertion<B>, tick: Tick) -> Inserted<B> {
        let Insertion {
            mut incoming,
            targets,
            bundle: id,
            entity,
            location,
            ties,
        } = insertion;
        debug_assert_eq!(location, self.entities.location(entity), "it has moved");
        let from = location.map_or(TableId::EMPTY, |location| location.table);
        let plan = self.insert_plan(from, id);
        let plan = &self.inserts.list[plan];
        let guard = AbortOnUnwind::arm();
        let row = match location {
            Some(location) if plan.to == from => location.row as usize,
            Some(location) => {
                let (source, target) = self.tables.get_two(from, plan.to);
                // SAFETY: `kept` pairs the columns both tables have, and the
                // columns only `target` has are the plan's `New` fields,
                // written below before anything else happens.
                unsafe {
                    move_row(
                        &mut self.entities,
                        source,
                        location,
                        target,
                        plan.to,
                        &plan.kept,
                    )
                }
            }
            None => {
                let table = self.tables.get_mut(plan.to);
                // SAFETY: coming from the empty table, every column is one of
                // the plan's `New` fields, written below.
                let row = unsafe { table.push(entity) };
                self.entities.place(entity, location_of(plan.to, row));
                row
            }
        };

        let mut writer = Writer {
            entity,
            row,
            tick,
            table: self.tables.get_mut(plan.to),
            sets: &mut self.sets,
            fields: &plan.fields,
            position: 0,
            replaced: Positions::NONE,
        };
        // SAFETY: the bundle holds all its values. After this, its replaced
        // fields hold the old values and the others have been moved out of,
        // which is what gets recorded.
        unsafe { B::visit(&raw mut *incoming.bundle, &mut writer) };
        incoming.held = writer.replaced;
        let received = match incoming.defaults.take() {
            // SAFETY: the plan pairs them with columns that nobody filled.
            Some(defaults) => unsafe { writer.fill(defaults, self.bundles.info(id)) },
            None => Vec::new(),
        };
        guard.disarm();
        if ties.union(plan.sets) != ties {
            self.entities.tie(entity, plan.sets);
        }
        if let Some(targets) = targets {
            self.link(entity, id, &targets);
        }
        Inserted {
            replaced: incoming,
            required: received,
        }
    }

    /// Brings entities that systems reserved to life, given how many each lane
    /// took, and returns them. Those at the positions `failed` are dead again
    /// already: whoever reserved them failed, but may have stored an id
    /// somewhere, so none of these may ever name another entity.
    pub(crate) fn adopt_reserved(
        &mut self,
        taken: &[usize],
        failed: Vec<Range<usize>>,
    ) -> Vec<Entity> {
        // A slot must not be free and in use at once.
        let guard = AbortOnUnwind::arm();
        let reserved = self.entities.commit(taken);
        guard.disarm();
        // They have neither a row nor ties yet.
        for &entity in failed.into_iter().flat_map(|lane| &reserved[lane]) {
            self.entities.free(entity);
        }
        reserved
    }

    /// Brings the links of `entity` up to date with the relations in bundle
    /// `id`, which it just received and which point at `targets`.
    pub(crate) fn link(&mut self, entity: Entity, id: BundleId, targets: &[Entity]) {
        // Nobody may find a relation without its link.
        let guard = AbortOnUnwind::arm();
        for (&relation, &target) in self.bundles.info(id).relations.iter().zip(targets) {
            let index = self.relations.iter_mut().find(|index| index.id == relation);
            let links = &mut index.expect("registered as a relation").links;
            links.link(entity, target);
            self.entities.tie(entity, Ties::SOURCE);
            if self.entities.is_alive(target) {
                self.entities.tie(target, Ties::TARGET);
            }
        }
        guard.disarm();
    }

    /// Removes the components of bundle `id` that `entity` has, and drops
    /// their values last. Returns false if the entity is dead.
    pub(crate) fn remove(&mut self, entity: Entity, id: BundleId, now: Tick) -> bool {
        let Some((location, _)) = self.entities.whereabouts(entity) else {
            return false;
        };
        let Some(location) = location else {
            return true;
        };
        let from = location.table;
        let flags = self.tables.get_mut(from).flags_mut();
        for &id in &self.bundles.info(id).flags {
            // First, so that they are not taken along.
            flags.clear(id, location.row as usize);
        }
        let plan = self.bundles.info(id).is_in_tables;
        let plan = plan.then(|| self.remove_plan(from, id));
        let plan = plan.map(|plan| &self.removals.list[plan]);
        let plan = plan.filter(|plan| plan.to != from);
        if let Some(plan) = plan {
            let (source, target) = self.tables.get_two(from, plan.to);
            // SAFETY: a table reached by removal has only columns that `kept`
            // fills.
            unsafe {
                move_row(
                    &mut self.entities,
                    source,
                    location,
                    target,
                    plan.to,
                    &plan.kept,
                );
            }
        }
        let info = self.bundles.info(id);
        for &relation in &info.relations {
            unlink(&mut self.relations, relation, entity, now);
        }
        let mut left = Positions::NONE;
        for (position, id) in info.sets.iter().enumerate() {
            let set = self.sets[id.index()].as_mut();
            if set.expect("it is kept in a set").detach(entity) {
                left.insert(position);
            }
        }

        if let Some(plan) = plan {
            for &column in &plan.drops {
                // SAFETY: the row was detached above, and this column is not
                // one of those moved out.
                unsafe { self.tables.get(from).drop_detached(column) };
            }
        }
        for (position, id) in info.sets.iter().enumerate() {
            if left.contains(position) {
                let set = self.set(*id).expect("detached above");
                // SAFETY: a row was detached from this set above.
                unsafe { set.table().drop_detached(0) };
            }
        }
        true
    }

    /// Takes `T`, whose bundle is `bundle`, off `entity`.
    pub(crate) fn take<T: Component>(
        &mut self,
        entity: Entity,
        BundleOf { id: bundle, .. }: BundleOf<T>,
        now: Tick,
    ) -> Option<T> {
        let id = self.bundles.info(bundle).components[0];
        let location = self.entities.location(entity)?;
        let home = Home::of::<T>();
        let plan = (home == Home::Table).then(|| self.remove_plan(location.table, bundle));
        let place = self.find(entity, id)?;
        // Until the row is gone, the value exists twice.
        let guard = AbortOnUnwind::arm();
        // SAFETY: it holds a `T`. If there is anything to the value, the one left
        // behind ends up past the last row, where nobody drops it.
        let value = unsafe { place.value.cast::<T>().read() };
        unlink(&mut self.relations, id, entity, now);
        match home {
            Home::Table => {
                let plan = &self.removals.list[plan.expect("made above")];
                let (source, target) = self.tables.get_two(location.table, plan.to);
                // SAFETY: as in `remove`; `T`'s value was moved out above and is
                // not dropped.
                unsafe {
                    move_row(
                        &mut self.entities,
                        source,
                        location,
                        target,
                        plan.to,
                        &plan.kept,
                    );
                }
            }
            Home::Set => {
                let set = self.sets[id.index()].as_mut();
                set.expect("it is kept in a set").detach(entity);
            }
            Home::Flag => {
                let flags = self.tables.get_mut(location.table).flags_mut();
                flags.clear(id, location.row as usize);
            }
        }
        guard.disarm();
        Some(value)
    }

    /// Ends the life of `entity`, which is alive, and drops its values last.
    /// Its links are gone afterwards; links *to* it are the caller's business.
    pub(crate) fn despawn(&mut self, entity: Entity) {
        let mut left = Vec::new();
        // Links and rows must not outlive the entity they belong to.
        let guard = AbortOnUnwind::arm();
        let (location, ties) = self.entities.free(entity);
        if ties.intersects(Ties::SOURCE) {
            for index in &mut self.relations {
                index.links.forget(entity);
            }
        }
        let Some(location) = location else {
            guard.disarm();
            return;
        };
        let table = self.tables.get_mut(location.table);
        // SAFETY: locations always name existing rows.
        let moved = unsafe { table.detach(location.row as usize) };
        if let Some(moved) = moved {
            self.entities.place(moved, location);
        }
        for id in sets_among(&self.set_ids, ties) {
            let set = self.sets[id.index()].as_mut().expect("it is kept in a set");
            if set.detach(entity) && !set.table().drops().is_empty() {
                left.push(id.index());
            }
        }
        guard.disarm();

        let table = self.tables.get(location.table);
        for &column in table.drops() {
            // SAFETY: the row was detached above with all its values.
            unsafe { table.drop_detached(column) };
        }
        for index in left {
            let set = self.sets[index].as_ref().expect("detached above");
            // SAFETY: a row was detached from this set above.
            unsafe { set.table().drop_detached(0) };
        }
    }
}

/// Spawns entities into one table.
pub struct Spawner<'a, B> {
    entities: &'a mut Entities,
    table: &'a mut Table,
    sets: &'a mut [Option<SparseSet>],
    components: &'a Components,
    info: &'a BundleInfo,
    plan: &'a InsertPlan,
    tick: Tick,
    _bundle: PhantomData<fn(B)>,
}

impl<B: Bundle> Spawner<'_, B> {
    /// Makes room for `count` entities.
    pub fn reserve(&mut self, count: usize) {
        self.table.reserve(count);
    }

    /// Adds the components that the bundle's own ones require.
    #[inline]
    pub fn complete(&self, bundle: B) -> Incoming<B> {
        let mut incoming = Incoming::new(bundle);
        incoming.defaults = make_defaults(self.plan, self.info, self.components, |_| false);
        incoming
    }

    /// Creates an entity from a bundle. Its relations are not [linked](Structure::link) yet. Runs no user code.
    #[inline]
    pub fn spawn(&mut self, mut incoming: Incoming<B>) -> Entity {
        self.table.reserve(1);
        let row = self.table.len();
        let guard = AbortOnUnwind::arm();
        let entity = self.entities.alloc_at(location_of(self.plan.to, row));
        let mut writer = Writer {
            entity,
            row,
            tick: self.tick,
            table: self.table,
            sets: self.sets,
            fields: &self.plan.fields,
            position: 0,
            replaced: Positions::NONE,
        };
        // SAFETY: a table reached from the empty one has only columns that
        // the bundle fills. As the entity is new, all of the bundle is
        // moved out of, which is what gets recorded.
        unsafe {
            writer.table.push(entity);
            B::visit(&raw mut *incoming.bundle, &mut writer);
            incoming.held = Positions::NONE;
            if let Some(defaults) = incoming.defaults.take() {
                writer.fill(defaults, self.info);
            }
        }
        guard.disarm();
        if self.plan.sets != Ties::NONE {
            self.entities.tie(entity, self.plan.sets);
        }
        entity
    }

    /// Creates an entity from each bundle, as [`spawn`](Self::spawn) does.
    pub fn spawn_all(&mut self, bundles: impl Iterator<Item = B>) -> Vec<Entity> {
        self.reserve(bundles.size_hint().0);
        if !self.plan.is_dense {
            return bundles
                .map(|bundle| self.spawn(self.complete(bundle)))
                .collect();
        }
        let first = self.table.len();
        let mut rows = NewRows {
            entities: self.entities,
            columns: Vec::new(),
            end: first,
            table: self.table,
            plan: self.plan,
            tick: self.tick,
        };
        rows.find_columns();
        bundles.for_each(|bundle| rows.push(bundle));
        drop(rows);
        self.table.entities()[first..].to_vec()
    }
}

/// Rows being written past the end of a table, by bundles that fill all of its
/// columns and nothing else. They become entities together, when there is no
/// more room or this is dropped.
struct NewRows<'a> {
    entities: &'a mut Entities,
    table: &'a mut Table,
    plan: &'a InsertPlan,
    tick: Tick,
    /// By bundle component: its column's first value.
    columns: Vec<NonNull<u8>>,
    /// The rows below this are written.
    end: usize,
}

impl NewRows<'_> {
    fn find_columns(&mut self) {
        let fields = self.plan.fields.iter();
        let columns = fields.map(|field| match field {
            Field::New(column) => self.table.column(*column).base(),
            _ => unreachable!("only new columns are filled"),
        });
        self.columns = columns.collect();
    }

    #[inline]
    fn push<B: Bundle>(&mut self, bundle: B) {
        /// Writes the values of a bundle to one row.
        struct RowWriter<'a> {
            columns: std::slice::Iter<'a, NonNull<u8>>,
            row: usize,
        }
        impl Visitor for RowWriter<'_> {
            #[inline]
            unsafe fn field<T: Component>(&mut self, value: *mut T) {
                let column = self.columns.next().expect("one per component");
                // SAFETY: plans pair every field with the column of its
                // component, which has room for the row. The caller vouches
                // for `value`.
                unsafe {
                    let slot = column.cast::<T>().add(self.row);
                    slot.as_ptr().copy_from_nonoverlapping(value, 1);
                }
            }
        }

        if self.end == self.table.capacity() {
            self.finish();
            self.table.reserve(1);
            self.find_columns();
        }
        let mut bundle = ManuallyDrop::new(bundle);
        let mut writer = RowWriter {
            columns: self.columns.iter(),
            row: self.end,
        };
        // SAFETY: the bundle is ours, and moved out of here.
        unsafe { B::visit(&raw mut *bundle, &mut writer) };
        self.end += 1;
    }

    fn finish(&mut self) {
        let (entities, to) = (&mut *self.entities, self.plan.to);
        let guard = AbortOnUnwind::arm();
        // SAFETY: the bundles filled every column of the rows below `end`.
        unsafe {
            self.table.extend_to(self.end, self.tick, |rows, names| {
                let rows = location_of(to, rows.start).row..location_of(to, rows.end).row;
                entities.alloc_rows(to, rows, names);
            });
        }
        guard.disarm();
    }
}

impl Drop for NewRows<'_> {
    fn drop(&mut self) {
        self.finish();
    }
}

/// Those of all `sets` that an entity with these ties may be in.
fn sets_among(sets: &[ComponentId], ties: Ties) -> impl Iterator<Item = ComponentId> {
    let sets = if ties.intersects(Ties::ANY_SET) {
        sets
    } else {
        &[]
    };
    let sets = sets.iter().copied().enumerate();
    let sets = sets.filter(move |&(position, _)| ties.intersects(Ties::of_set(position)));
    sets.map(|(_, id)| id)
}

/// The column pairs of the components both tables have.
fn shared_columns(from: &Table, to: &Table) -> Box<[(usize, usize)]> {
    from.components()
        .iter()
        .enumerate()
        .filter_map(|(column, &id)| Some((column, to.column_index(id)?)))
        .collect()
}

fn unlink(relations: &mut [RelationIndex], id: ComponentId, entity: Entity, now: Tick) {
    if let Some(index) = relations.iter_mut().find(|index| index.id == id) {
        index.links.unlink(entity, now);
    }
}

#[inline]
fn location_of(table: TableId, row: usize) -> Location {
    Location {
        table,
        row: u32::try_from(row).expect("no more rows than entities"),
    }
}

/// Moves the `kept` columns of a row from `source` to a new row of `target`,
/// which is table `to`, and updates the locations of both entities involved.
/// The other values of the source row are left as [`Table::detach`] does.
///
/// # Safety
///
/// `from` is where a row of `source` is, `kept` pairs columns of the same
/// component, and the caller initialises the remaining columns of the new row
/// before anything else uses the table.
#[inline]
unsafe fn move_row(
    entities: &mut Entities,
    source: &mut Table,
    from: Location,
    target: &mut Table,
    to: TableId,
    kept: &[(usize, usize)],
) -> usize {
    let row = from.row as usize;
    let entity = source.entities()[row];
    let guard = AbortOnUnwind::arm();
    // SAFETY: every column of the new row is written here or by the caller.
    let new_row = unsafe { target.push(entity) };
    for &(column, new_column) in kept {
        let value = source.column(column);
        // SAFETY: the same component; the source row is detached below and
        // this value of it is never dropped.
        unsafe { target.column_mut(new_column).move_from(new_row, value, row) };
    }
    if !source.flags().is_empty() {
        target.flags_mut().copy_from(new_row, source.flags(), row);
    }
    // SAFETY: `row` exists.
    if let Some(moved) = unsafe { source.detach(row) } {
        entities.place(moved, from);
    }
    entities.place(entity, location_of(to, new_row));
    guard.disarm();
    new_row
}

/// A value that an entity gets because another component requires it.
struct Missing {
    /// In the bundle's list of requirements.
    position: usize,
    field: Field,
    value: Value,
}

/// Makes the required components that an entity lacks, if there can be any.
/// This runs user code, so it comes before anything changes.
#[inline]
fn make_defaults(
    plan: &InsertPlan,
    info: &BundleInfo,
    components: &Components,
    has: impl Fn(ComponentId) -> bool,
) -> Option<Vec<Missing>> {
    #[cold]
    fn make(
        plan: &InsertPlan,
        info: &BundleInfo,
        components: &Components,
        has: impl Fn(ComponentId) -> bool,
    ) -> Vec<Missing> {
        let missing = plan.defaults.iter().filter(|(_, field)| match field {
            Field::Set(id) | Field::Flag(id) => !has(*id),
            Field::New(_) | Field::Replace(_) => true,
        });
        missing
            .map(|&(position, field)| {
                let requirement = &info.required[position];
                Missing {
                    position,
                    field,
                    value: Value::new(requirement, components.info(requirement.id)),
                }
            })
            .collect()
    }

    (!plan.defaults.is_empty()).then(|| make(plan, info, components, has))
}

/// Writes the values of a bundle into storage.
struct Writer<'a> {
    entity: Entity,
    row: usize,
    tick: Tick,
    table: &'a mut Table,
    sets: &'a mut [Option<SparseSet>],
    fields: &'a [Field],
    position: usize,
    replaced: Positions,
}

impl Writer<'_> {
    /// The column and row for a component's value, and whether the value
    /// there is new.
    ///
    /// # Safety
    ///
    /// If it is new, the value is written and its ticks are entered before
    /// anything else happens.
    #[expect(
        clippy::inline_always,
        reason = "spawning an entity takes a quarter longer otherwise"
    )]
    #[inline(always)]
    unsafe fn slot(&mut self, field: Field) -> (&mut Column, usize, bool) {
        match field {
            Field::New(column) => (self.table.column_mut(column), self.row, true),
            Field::Replace(column) => (self.table.column_mut(column), self.row, false),
            Field::Set(id) => {
                let set = self.sets[id.index()].as_mut();
                let set = set.expect("it is kept in a set");
                // SAFETY: passed on to the caller.
                let (row, is_new) = unsafe { set.row_or_push(self.entity) };
                (set.table_mut().column_mut(0), row, is_new)
            }
            Field::Flag(_) => unreachable!("flags have no value to write"),
        }
    }

    /// Writes the required components that were missing, and returns which
    /// they are. `info` describes the bundle that required them.
    ///
    /// # Safety
    ///
    /// They were made for this entity, which has not received them yet.
    #[cold]
    unsafe fn fill(&mut self, defaults: Vec<Missing>, info: &BundleInfo) -> Vec<ComponentId> {
        let tick = self.tick;
        defaults
            .into_iter()
            .map(|missing| {
                if let Field::Flag(id) = missing.field {
                    self.table.flags_mut().set(id, self.row, tick);
                    return info.required[missing.position].id;
                }
                // SAFETY: the value is written right below, and is of the type
                // that the plan found the column for.
                unsafe {
                    let (column, row, _) = self.slot(missing.field);
                    missing.value.move_to(column.ptr(row));
                    column.history.enter_new(row, tick);
                }
                info.required[missing.position].id
            })
            .collect()
    }
}

impl Visitor for Writer<'_> {
    #[expect(
        clippy::inline_always,
        reason = "spawning an entity takes a quarter longer otherwise"
    )]
    #[inline(always)]
    unsafe fn field<T: Component>(&mut self, value: *mut T) {
        let (field, tick) = (self.fields[self.position], self.tick);
        if Home::of::<T>() == Home::Flag {
            let Field::Flag(id) = field else {
                unreachable!("plans go by the same rule");
            };
            // The value has neither data nor a destructor: it is moved by not
            // looking at it again.
            if !self.table.flags_mut().set(id, self.row, tick) {
                self.replaced.insert(self.position);
            }
            self.position += 1;
            return;
        }
        // SAFETY: plans pair every field with the column of its component, so
        // the slot is a `T`: uninitialised if new, initialised otherwise. The
        // caller vouches for `value`.
        unsafe {
            let (column, row, is_new) = self.slot(field);
            let slot = column.ptr(row).cast::<T>();
            if is_new {
                slot.copy_from_nonoverlapping(value, 1);
                column.history.enter_new(row, tick);
            } else {
                slot.swap(value);
                column.history.changes().write(row, tick);
                self.replaced.insert(self.position);
            }
        }
        self.position += 1;
    }
}
