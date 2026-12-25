//! Values that follow from an entity's parent.

use crate::Entity;
use crate::component::{Component, Tracked};
use crate::hash::FastMap;
use crate::panics::{Panic, attempt, ignore, raise};
use crate::query::{Changed, ChangedAtBest, EvenDisabled, Or, Query, QueryLookup, With, Without};
use crate::relation::ChildOf;
use crate::system::{IntoSystem, Local, ParamSet, Sources};
use crate::threads::{self, Scope};
use crate::tick::Mut;
use std::ops::Deref;
use std::sync::{Arc, Mutex, PoisonError};

type Roots<'w, 's, L, G> =
    Query<'w, 's, (Entity, &'static L, &'static mut G), (Without<ChildOf>, EvenDisabled)>;
type Nodes<'w, 's, L, G> =
    Query<'w, 's, (&'static L, &'static mut G), (With<ChildOf>, EvenDisabled)>;

/// Entities whose own part changed.
type OwnNews<'w, 's, L, G> = Query<'w, 's, Entity, (With<G>, ChangedAtBest<L>, EvenDisabled)>;
/// Entities whose parent or value changed.
type OtherNews<'w, 's, L, G> = Query<
    'w,
    's,
    Entity,
    (
        With<L>,
        With<G>,
        Or<(Changed<ChildOf>, Changed<G>)>,
        EvenDisabled,
    ),
>;

/// First what changed, then what to change. The set lends each in turn, so
/// the lifetimes inside do not matter.
type Values<'w, 's, L, G> = ParamSet<
    'w,
    's,
    (
        (
            OwnNews<'static, 'static, L, G>,
            OtherNews<'static, 'static, L, G>,
        ),
        (Roots<'static, 'static, L, G>, Nodes<'static, 'static, L, G>),
    ),
>;

/// The marker of the system that [`propagate`] returns.
type Signature<L, G> = fn(
    Values<'static, 'static, L, G>,
    Query<'static, 'static, &'static ChildOf, EvenDisabled>,
    Sources<'static, ChildOf>,
    Local<'static, Marks>,
);

/// Pending work beyond which half of it is offered to another thread.
const SPLIT: usize = 32;

/// How many roots a thread looks at in one go.
const ROOTS: usize = 256;

/// If more than one in this many entities has news, everything is visited.
const FEW: usize = 8;

/// A system that computes a `Global` for every entity from its `Own`
/// and its parent's `Global`, parents first and on several threads. The
/// classic use is world transforms.
///
/// Entities without a parent use `root`. Those below an entity that lacks
/// either component are left alone. Values are only written if they differ, so
/// `Changed<Global>` finds just what moved. Nothing is computed unless
/// something about the entity or above it changed, so what stands still costs
/// next to nothing; make `Own` [`Tracked`] to have this work for single
/// entities rather than blocks of them.
///
/// Entities that are [`Disabled`](crate::Disabled) are kept up to date, too.
///
/// ```
/// use flux_ecs::{
///     ChildOf, Component, IntoSystems, Query, Schedule, SystemSet, World, propagate,
/// };
///
/// #[derive(Component)]
/// struct Offset(f32);
/// #[derive(Component, Clone, Debug, PartialEq)]
/// #[component(tracked)]
/// struct Position(f32);
/// #[derive(Debug, PartialEq)]
/// struct Positions;
/// impl SystemSet for Positions {}
///
/// fn aim(_: Query<&Position>) {}
///
/// let mut world = World::new();
/// let ship = world.spawn((Offset(10.0), Position(0.0)));
/// let turret = world.spawn((Offset(2.0), Position(0.0), ChildOf(ship)));
///
/// let mut schedule = Schedule::new();
/// let update = propagate(
///     |own: &Offset| Position(own.0),
///     |parent: &Position, own: &Offset| Position(parent.0 + own.0),
/// );
/// // The system has no name to use with `after`, but a set has.
/// schedule.add((update.in_set(Positions), aim.after(Positions)));
/// schedule.run(&mut world).unwrap();
/// assert_eq!(world.get(turret), Some(&Position(12.0)));
/// ```
pub fn propagate<Own, Global>(
    root: impl Fn(&Own) -> Global + Send + Sync + 'static,
    child: impl Fn(&Global, &Own) -> Global + Send + Sync + 'static,
) -> impl IntoSystem<Signature<Own, Global>, ()>
where
    Own: Component,
    Global: Component<Writes = Tracked> + Clone + PartialEq,
{
    move |mut values: Values<'_, '_, Own, Global>,
          parents: Query<&ChildOf, EvenDisabled>,
          children: Sources<ChildOf>,
          mut marks: Local<Marks>| {
        let (roots, nodes) = values.p1();
        let total = roots.count() + nodes.count();
        let (own, others) = values.p0();
        marks.update(&own, &others, &parents, total);
        let (mut roots, mut nodes) = values.p1();
        // Brings a root up to date, and returns its children if they have to
        // be visited.
        let visit = |entity, local: &Own, mut global: Mut<'_, Global>| {
            // One that had a parent until lately may never have been visited.
            let mark = if children.lost_target(entity) {
                Mark::News
            } else {
                marks.of(entity)
            };
            let is_new = mark == Mark::News;
            if is_new {
                global.set_if_neq(root(local));
            }
            let siblings = children.of(entity);
            (mark != Mark::Nothing && !siblings.is_empty()).then(|| Below {
                siblings,
                parent: Snapshot::Own(global.clone()),
                is_new,
            })
        };
        let panic = FirstPanic::default();
        let visit = |(entity, local, global): (Entity, &Own, Mut<'_, Global>)| {
            panic.catch(entity, || visit(entity, local, global))
        };
        let below: Vec<Below<'_, Global>> = if marks.everything || children.any_lost_target() {
            roots.par_filter_map(ROOTS, visit)
        } else {
            let marked = marks.by_entity.keys();
            let roots = marked.filter_map(|&entity| roots.get_mut(entity).ok().and_then(visit));
            roots.collect()
        };
        let tree = Tree {
            nodes: nodes.lookup_unchecked(),
            children,
            child: &child,
            marks: &marks,
            panic: &panic,
        };
        // SAFETY: an entity has one parent, so starting from entities without
        // any, each entity below is reached exactly once.
        threads::share(|scope| unsafe { tree.descend(below, scope) });
        panic.resume();
    }
}

/// Whether to look at an entity.
#[derive(Copy, Clone, PartialEq, Eq)]
enum Mark {
    /// Neither it nor anything below it has news.
    Nothing,
    /// Something below it has.
    NewsBelow,
    /// It has itself.
    News,
}

/// The entities with news and those on the way there.
#[derive(Default)]
pub struct Marks {
    by_entity: FastMap<Entity, Mark>,
    /// Whether so many have news that telling them apart is not worth it.
    everything: bool,
}

impl Marks {
    fn of(&self, entity: Entity) -> Mark {
        if self.everything {
            return Mark::News;
        }
        let mark = self.by_entity.get(&entity);
        mark.copied().unwrap_or(Mark::Nothing)
    }

    fn update<L: Component, G: Component<Writes = Tracked>>(
        &mut self,
        own: &OwnNews<'_, '_, L, G>,
        others: &OtherNews<'_, '_, L, G>,
        parents: &Query<'_, '_, &ChildOf, EvenDisabled>,
        total: usize,
    ) {
        self.by_entity.clear();
        let news = own.count() + others.count();
        self.everything = news * FEW > total;
        if self.everything || news == 0 {
            return;
        }
        for entity in own.iter().chain(others) {
            if self.by_entity.insert(entity, Mark::News).is_some() {
                continue;
            }
            let mut below = entity;
            while let Ok(&ChildOf(parent)) = parents.get(below) {
                if self.by_entity.contains_key(&parent) {
                    // Whoever marked it went on from there.
                    break;
                }
                self.by_entity.insert(parent, Mark::NewsBelow);
                below = parent;
            }
        }
    }
}

/// Everything there is to know while descending.
struct Tree<'a, 'w, L: Component, G: Component<Writes = Tracked>, F> {
    nodes: QueryLookup<'w, (&'static L, &'static mut G), (With<ChildOf>, EvenDisabled)>,
    children: Sources<'w, ChildOf>,
    child: &'a F,
    marks: &'a Marks,
    panic: &'a FirstPanic,
}

/// The panic of the lowest entity, whose visit panicked. Whatever is not below
/// such an entity is brought up to date all the same, so what is left behind does
/// not depend on threads.
#[derive(Default)]
struct FirstPanic(Mutex<Option<(Entity, Panic)>>);

impl FirstPanic {
    fn catch<T>(&self, entity: Entity, visit: impl FnOnce() -> Option<T>) -> Option<T> {
        attempt(visit).unwrap_or_else(|panic| {
            let mut first = self.0.lock().unwrap_or_else(PoisonError::into_inner);
            let is_lower = |(other, _): &(Entity, Panic)| entity < *other;
            let later = if first.as_ref().is_none_or(is_lower) {
                first.replace((entity, panic))
            } else {
                Some((entity, panic))
            };
            if let Some((_, panic)) = later {
                ignore(panic);
            }
            None
        })
    }

    fn resume(self) {
        let first = self.0.into_inner().unwrap_or_else(PoisonError::into_inner);
        if let Some((_, panic)) = first {
            raise(panic);
        }
    }
}

/// The value of a parent.
enum Snapshot<G> {
    Own(G),
    /// For those who visit parts of the siblings. Cloning a `Global` is up to the
    /// user, who must not notice how the work is split.
    Shared(Arc<G>),
}

impl<G> Snapshot<G> {
    /// The same twice.
    fn split(self) -> (Self, Self) {
        let shared = match self {
            Self::Own(value) => Arc::new(value),
            Self::Shared(value) => value,
        };
        (Self::Shared(Arc::clone(&shared)), Self::Shared(shared))
    }
}

impl<G> Deref for Snapshot<G> {
    type Target = G;

    fn deref(&self) -> &G {
        match self {
            Self::Own(value) => value,
            Self::Shared(value) => value,
        }
    }
}

/// Entities to visit: the children of one parent.
struct Below<'w, G> {
    siblings: &'w [Entity],
    parent: Snapshot<G>,
    /// Whether the parent or anything above it had news.
    is_new: bool,
}

impl<'w, L, G, F> Tree<'_, 'w, L, G, F>
where
    L: Component,
    G: Component<Writes = Tracked> + Clone + PartialEq,
    F: Fn(&G, &L) -> G + Send + Sync,
{
    /// Brings everything on the stack, and below that, up to date. In a scope,
    /// whenever there is a lot to do, half of it is left to whoever has time, so
    /// this does not nest however deep the hierarchy is.
    ///
    /// # Safety
    ///
    /// No other thread reaches the same entities, and none is reached twice.
    unsafe fn descend<'scope>(
        &'scope self,
        mut stack: Vec<Below<'w, G>>,
        scope: Option<&Scope<'scope>>,
    ) where
        'w: 'scope,
    {
        let leave_to_others = |scope: &Scope<'scope>, half: Vec<Below<'w, G>>| {
            // SAFETY: different entries, and different siblings, have disjoint
            // descendants.
            scope.spawn(move |scope| unsafe { self.descend(half, Some(scope)) });
        };
        while let Some(mut below) = stack.pop() {
            while let Some(scope) = scope
                && below.siblings.len() > SPLIT
            {
                let (left, right) = below.siblings.split_at(below.siblings.len() / 2);
                let (parent, same) = below.parent.split();
                let half = |siblings, parent| Below {
                    siblings,
                    parent,
                    is_new: below.is_new,
                };
                leave_to_others(scope, vec![half(right, same)]);
                below = half(left, parent);
            }
            for &entity in below.siblings {
                // SAFETY: guaranteed by the caller.
                let visit = || unsafe { self.visit(entity, &below) };
                stack.extend(self.panic.catch(entity, visit));
            }
            if let Some(scope) = scope
                && stack.len() > SPLIT
            {
                leave_to_others(scope, stack.split_off(stack.len() / 2));
            }
        }
    }

    /// Brings one entity up to date, and returns its children if they have to
    /// be visited.
    ///
    /// # Safety
    ///
    /// Nothing else uses the entity.
    #[inline]
    unsafe fn visit(&self, entity: Entity, among: &Below<'w, G>) -> Option<Below<'w, G>> {
        let mark = self.marks.of(entity);
        if mark == Mark::Nothing && !among.is_new {
            return None;
        }
        // SAFETY: guaranteed by the caller.
        let (local, mut global) = unsafe { self.nodes.get_unchecked(entity) }.ok()?;
        // This goes on to the very bottom, even past values that turn out the
        // same: the entity may have been out of reach until now, and whatever
        // happened below it meanwhile went unnoticed.
        let is_new = mark == Mark::News || among.is_new;
        if is_new {
            global.set_if_neq((self.child)(&among.parent, local));
        }
        let siblings = self.children.of(entity);
        (!siblings.is_empty()).then(|| Below {
            siblings,
            parent: Snapshot::Own(global.clone()),
            is_new,
        })
    }
}
