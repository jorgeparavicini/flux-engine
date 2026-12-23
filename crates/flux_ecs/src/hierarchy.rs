//! Values that follow from an entity's parent.

use crate::Entity;
use crate::component::{Component, Tracked};
use crate::query::{Query, With, Without};
use crate::relation::ChildOf;
use crate::system::{IntoSystem, Sources};

type Roots<'w, 's, L, G> = Query<'w, 's, (Entity, &'static L, &'static mut G), Without<ChildOf>>;
type Nodes<'w, 's, L, G> = Query<'w, 's, (&'static L, &'static mut G), With<ChildOf>>;

/// The marker of the system that [`propagate`] returns.
type Signature<L, G> =
    fn(Roots<'static, 'static, L, G>, Nodes<'static, 'static, L, G>, Sources<'static, ChildOf>);

/// Pending work beyond which half of it is offered to another thread.
const SPLIT: usize = 32;

/// A system that computes a `Global` for every entity from its own `Local`
/// and its parent's `Global`, parents first and on several threads. The
/// classic use is world transforms.
///
/// Entities without a parent use `root`. Those below an entity that lacks
/// either component are left alone. Values are only written if they differ, so
/// `Changed<Global>` finds just what moved.
///
/// ```
/// use flux_ecs::{ChildOf, Component, Schedule, World, propagate};
///
/// #[derive(Component)]
/// struct Offset(f32);
/// #[derive(Component, Clone, Debug, PartialEq)]
/// #[component(tracked)]
/// struct Position(f32);
///
/// let mut world = World::new();
/// let ship = world.spawn((Offset(10.0), Position(0.0)));
/// let turret = world.spawn((Offset(2.0), Position(0.0), ChildOf(ship)));
///
/// let mut schedule = Schedule::new();
/// schedule.add(propagate(
///     |own: &Offset| Position(own.0),
///     |parent: &Position, own: &Offset| Position(parent.0 + own.0),
/// ));
/// schedule.run(&mut world).unwrap();
/// assert_eq!(world.get(turret), Some(&Position(12.0)));
/// ```
pub fn propagate<Local, Global>(
    root: impl Fn(&Local) -> Global + Send + Sync + 'static,
    child: impl Fn(&Global, &Local) -> Global + Send + Sync + 'static,
) -> impl IntoSystem<Signature<Local, Global>, ()>
where
    Local: Component,
    Global: Component<Writes = Tracked> + Clone + PartialEq,
{
    move |mut roots: Roots<'_, '_, Local, Global>,
          nodes: Nodes<'_, '_, Local, Global>,
          children: Sources<'_, ChildOf>| {
        roots.par_for_each_batched(SPLIT, |(entity, local, mut global)| {
            let value = root(local);
            let below = children.of(entity);
            if below.is_empty() {
                global.set_if_neq(value);
                return;
            }
            global.set_if_neq(value.clone());
            // SAFETY: an entity has one parent, so starting from entities
            // without any, each entity below is reached exactly once.
            unsafe { descend(vec![(below, value)], &nodes, children, &child) };
        });
    }
}

/// Computes everything below the entities whose children and values are on
/// the stack.
///
/// # Safety
///
/// No other thread reaches the same entities, and none is reached twice.
unsafe fn descend<'w, Local, Global>(
    mut stack: Vec<(&'w [Entity], Global)>,
    nodes: &Nodes<'_, '_, Local, Global>,
    children: Sources<'w, ChildOf>,
    child: &(impl Fn(&Global, &Local) -> Global + Send + Sync),
) where
    Local: Component,
    Global: Component<Writes = Tracked> + Clone + PartialEq,
{
    while let Some((siblings, parent)) = stack.pop() {
        if siblings.len() > SPLIT {
            let (left, right) = siblings.split_at(siblings.len() / 2);
            stack.push((left, parent.clone()));
            // SAFETY: disjoint siblings have disjoint descendants.
            unsafe { fork(stack, vec![(right, parent)], nodes, children, child) };
            return;
        }
        for &entity in siblings {
            // SAFETY: guaranteed by the caller.
            let Ok((local, mut global)) = (unsafe { nodes.get_unchecked(entity) }) else {
                continue;
            };
            let value = child(&parent, local);
            let below = children.of(entity);
            if below.is_empty() {
                global.set_if_neq(value);
            } else {
                global.set_if_neq(value.clone());
                stack.push((below, value));
            }
        }
        if stack.len() > SPLIT {
            let half = stack.split_off(stack.len() / 2);
            // SAFETY: different entries have disjoint descendants.
            unsafe { fork(stack, half, nodes, children, child) };
            return;
        }
    }
}

/// [`descend`]s two stacks, on two threads if one is free.
///
/// # Safety
///
/// As for [`descend`], for both together.
unsafe fn fork<'w, Local, Global>(
    left: Vec<(&'w [Entity], Global)>,
    right: Vec<(&'w [Entity], Global)>,
    nodes: &Nodes<'_, '_, Local, Global>,
    children: Sources<'w, ChildOf>,
    child: &(impl Fn(&Global, &Local) -> Global + Send + Sync),
) where
    Local: Component,
    Global: Component<Writes = Tracked> + Clone + PartialEq,
{
    rayon_core::join(
        // SAFETY: passed on from the caller.
        || unsafe { descend(left, nodes, children, child) },
        // SAFETY: as above.
        || unsafe { descend(right, nodes, children, child) },
    );
}
