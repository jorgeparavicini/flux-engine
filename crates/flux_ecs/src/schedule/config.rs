use super::{Node, Prepared};
use crate::World;
use crate::access::SystemAccess;
use crate::command::Deferred;
use crate::entity::Lane;
use crate::system::{BoxError, Host, IntoSystem, System, SystemOutput};
use crate::tick::Run;
use std::any::{TypeId, type_name};
use std::ops::Range;

/// A name for a group of systems, to order against as a whole.
///
/// Any type can be one:
///
/// ```
/// use flux_ecs::{IntoSystems, Schedule, SystemSet};
///
/// struct Physics;
/// impl SystemSet for Physics {}
/// struct Rendering;
/// impl SystemSet for Rendering {}
///
/// # fn collide() {}
/// # fn draw() {}
/// let mut schedule = Schedule::new();
/// schedule.add(draw.in_set(Rendering));
/// schedule.add(collide.in_set(Physics));
/// schedule.order_sets(Physics, Rendering);
/// ```
pub trait SystemSet: 'static {}

/// What ordering constraints refer to: a function or a set.
#[derive(Copy, Clone, Debug)]
pub struct Label {
    id: TypeId,
    pub name: &'static str,
    /// A set may be empty; a function that is not there is a mistake.
    pub is_set: bool,
}

impl PartialEq for Label {
    fn eq(&self, other: &Self) -> bool {
        self.id == other.id
    }
}

impl Label {
    fn of<T: 'static>(is_set: bool) -> Self {
        Self {
            id: TypeId::of::<T>(),
            name: type_name::<T>(),
            is_set,
        }
    }

    pub fn of_set<S: SystemSet>(_set: &S) -> Self {
        Self::of::<S>(true)
    }
}

/// Something systems can be ordered against: a system function, or a
/// [`SystemSet`].
#[diagnostic::on_unimplemented(
    message = "systems cannot be ordered against `{Self}`",
    note = "name a system function, or a type that implements `SystemSet`"
)]
pub trait IntoLabel<Marker> {
    #[doc(hidden)]
    fn label(&self) -> LabelToken;
}

/// Keeps [`Label`] out of the public interface.
#[doc(hidden)]
pub struct LabelToken(Label);

#[doc(hidden)]
pub struct SetMarker;

impl<S: SystemSet> IntoLabel<SetMarker> for S {
    fn label(&self) -> LabelToken {
        LabelToken(Label::of_set(self))
    }
}

impl<M, Out, F: IntoSystem<M, Out>> IntoLabel<(M, Out)> for F {
    fn label(&self) -> LabelToken {
        LabelToken(Label::of::<F>(false))
    }
}

/// Systems on their way into a [`Schedule`](crate::Schedule).
pub struct Systems {
    pub(super) nodes: Vec<Node>,
    pub(super) chained: Vec<(usize, usize)>,
    /// The nodes of each element of the tuple this was made from.
    parts: Vec<Range<usize>>,
}

/// A system or a tuple of them, with constraints that apply to all.
#[diagnostic::on_unimplemented(
    message = "`{Self}` cannot be added to a schedule",
    note = "add a system, or a tuple of systems; a system is a function whose arguments are all system parameters and that returns nothing or a `Result<(), E>`"
)]
pub trait IntoSystems<Marker>: Sized {
    #[doc(hidden)]
    fn into_systems(self) -> Systems;

    /// Goes before the given system or set, which sees everything this does.
    fn before<M>(self, other: impl IntoLabel<M>) -> Systems {
        let LabelToken(label) = other.label();
        self.into_systems().each(|node| node.before.push(label))
    }

    /// Goes after the given system or set, and sees everything it did.
    fn after<M>(self, other: impl IntoLabel<M>) -> Systems {
        let LabelToken(label) = other.label();
        self.into_systems().each(|node| node.after.push(label))
    }

    /// Makes the systems members of `set`, so that others can be ordered
    /// against them as a whole.
    fn in_set(self, set: impl SystemSet) -> Systems {
        let label = Label::of_set(&set);
        self.into_systems().each(|node| node.labels.push(label))
    }

    /// Goes through the elements of the tuple one after another.
    fn chain(self) -> Systems {
        let mut systems = self.into_systems();
        for pair in systems.parts.windows(2) {
            for first in pair[0].clone() {
                let second = pair[1].clone();
                systems.chained.extend(second.map(|second| (first, second)));
            }
        }
        systems
    }

    /// Runs only if `condition` returns true. The condition is a system that
    /// changes nothing; it is asked right before each system it applies to.
    fn run_if<M>(self, condition: impl IntoSystem<M, bool> + Clone) -> Systems {
        self.into_systems().each(|node| {
            let condition = Box::new(condition.clone().into_system());
            node.conditions.push(Prepared::Unbound(condition));
        })
    }
}

impl Systems {
    fn each(mut self, change: impl FnMut(&mut Node)) -> Self {
        self.nodes.iter_mut().for_each(change);
        self
    }

    /// Appends the systems of one tuple element.
    fn push(&mut self, part: Self) {
        let first = self.nodes.len();
        self.nodes.extend(part.nodes);
        let chained = part.chained.into_iter();
        self.chained
            .extend(chained.map(|(a, b)| (first + a, first + b)));
        self.parts.push(first..self.nodes.len());
    }
}

impl IntoSystems<Self> for Systems {
    fn into_systems(self) -> Self {
        self
    }
}

#[doc(hidden)]
pub struct SystemMarker;

impl<M, Out, F> IntoSystems<(SystemMarker, M, Out)> for F
where
    F: IntoSystem<M, Out>,
    Out: SystemOutput,
{
    fn into_systems(self) -> Systems {
        Systems {
            nodes: vec![Node {
                labels: vec![Label::of::<F>(false)],
                before: Vec::new(),
                after: Vec::new(),
                system: Prepared::Unbound(Box::new(Fallible(self.into_system()))),
                conditions: Vec::new(),
            }],
            chained: Vec::new(),
            parts: vec![Range { start: 0, end: 1 }],
        }
    }
}

/// Turns what a system returns into whether it failed.
struct Fallible<S>(S);

// SAFETY: everything but the result is the inner system's.
unsafe impl<S: System<Out: SystemOutput>> System for Fallible<S> {
    type Out = ();

    fn name(&self) -> &'static str {
        self.0.name()
    }

    fn init(&mut self, world: &mut World, access: &mut SystemAccess) {
        self.0.init(world, access);
    }

    unsafe fn run(
        &mut self,
        host: Host<'_>,
        run: Run,
        first_lane: Lane,
        deferred: &mut [Deferred],
    ) -> Result<(), BoxError> {
        // SAFETY: passed on from the caller.
        unsafe { self.0.run(host, run, first_lane, deferred) }?.into_result()
    }
}

#[doc(hidden)]
pub struct TupleMarker;

macro_rules! tuple_systems {
    ($(($s:ident $marker:ident $i:tt))*) => {
        impl<$($s, $marker),*> IntoSystems<(TupleMarker, $($marker,)*)> for ($($s,)*)
        where
            $($s: IntoSystems<$marker>),*
        {
            fn into_systems(self) -> Systems {
                let mut all = Systems {
                    nodes: Vec::new(),
                    chained: Vec::new(),
                    parts: Vec::new(),
                };
                $(all.push(self.$i.into_systems());)*
                all
            }
        }
    };
}

/// Calls `tuple_systems` with one element, then with two, and so on.
macro_rules! every_length {
    ([$($done:tt)*]) => {};
    ([$($done:tt)*] $next:tt $($rest:tt)*) => {
        tuple_systems!($($done)* $next);
        every_length!([$($done)* $next] $($rest)*);
    };
}
every_length!([] (A Ma 0) (B Mb 1) (C Mc 2) (D Md 3) (E Me 4) (F Mf 5) (G Mg 6) (H Mh 7)
    (I Mi 8) (J Mj 9) (K Mk 10) (L Ml 11) (N Mn 12) (O Mo 13) (P Mp 14) (Q Mq 15));
