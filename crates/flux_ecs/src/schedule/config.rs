use super::{Bound, Node};
use crate::World;
use crate::access::SystemAccess;
use crate::command::Deferred;
use crate::entity::Lane;
use crate::system::{BoxError, Fallible, Host, IntoSystem, ONLY_OBSERVERS, System, SystemOutput};
use crate::tick::Run;
use std::any::{Any, TypeId, type_name};
use std::fmt;
use std::ops::Range;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

/// A name for a group of systems, to order and switch as a whole.
///
/// Any type that can be compared can be one, by itself or with one set per
/// value:
///
/// ```
/// use flux_ecs::{IntoSystems, Schedule, SystemSet};
///
/// #[derive(Debug, PartialEq)]
/// enum Phase {
///     Physics,
///     Rendering,
/// }
/// impl SystemSet for Phase {}
///
/// # fn collide() {}
/// # fn draw() {}
/// let mut schedule = Schedule::new();
/// schedule.add(draw.in_set(Phase::Rendering));
/// schedule.add(collide.in_set(Phase::Physics));
/// schedule.order_sets(Phase::Physics, Phase::Rendering);
/// ```
pub trait SystemSet: fmt::Debug + PartialEq + Send + Sync + 'static {}

/// A [`SystemSet`] of any type.
pub trait AnySet: Any + Send + Sync {
    fn is(&self, other: &dyn AnySet) -> bool;
    fn name(&self) -> String;
}

impl<S: SystemSet> AnySet for S {
    fn is(&self, other: &dyn AnySet) -> bool {
        (other as &dyn Any).downcast_ref::<S>() == Some(self)
    }

    fn name(&self) -> String {
        format!("{self:?}")
    }
}

/// What ordering constraints refer to.
#[derive(Clone)]
pub enum Label {
    Function { id: TypeId, name: &'static str },
    Set(Arc<dyn AnySet>),
}

impl PartialEq for Label {
    fn eq(&self, other: &Self) -> bool {
        match (self, other) {
            (Self::Function { id, .. }, Self::Function { id: other, .. }) => id == other,
            (Self::Set(set), Self::Set(other)) => set.is(&**other),
            _ => false,
        }
    }
}

impl fmt::Display for Label {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Function { name, .. } => f.write_str(name),
            Self::Set(set) => f.write_str(&set.name()),
        }
    }
}

impl Label {
    fn of_function<F: 'static>() -> Self {
        Self::Function {
            id: TypeId::of::<F>(),
            name: type_name::<F>(),
        }
    }

    pub fn of_set(set: impl SystemSet) -> Self {
        Self::Set(Arc::new(set))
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
    fn into_label(self) -> LabelToken;
}

/// Keeps [`Label`] out of the public interface.
#[doc(hidden)]
pub struct LabelToken(Label);

#[doc(hidden)]
pub struct SetMarker;

impl<S: SystemSet> IntoLabel<SetMarker> for S {
    fn into_label(self) -> LabelToken {
        LabelToken(Label::of_set(self))
    }
}

impl<M, Out, F: IntoSystem<M, Out>> IntoLabel<(M, Out)> for F {
    fn into_label(self) -> LabelToken {
        LabelToken(Label::of_function::<F>())
    }
}

/// Systems on their way into a [`Schedule`](crate::Schedule).
pub struct Systems {
    pub(super) nodes: Vec<Node>,
    pub(super) chained: Vec<(usize, usize)>,
    /// The nodes of each element of the tuple this was made from.
    parts: Vec<Range<usize>>,
    /// The nodes that are conditions for all of this.
    conditions: Vec<usize>,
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
        let LabelToken(label) = other.into_label();
        self.into_systems()
            .each(|node| node.before.push(label.clone()))
    }

    /// Goes after the given system or set, and sees everything it did.
    fn after<M>(self, other: impl IntoLabel<M>) -> Systems {
        let LabelToken(label) = other.into_label();
        self.into_systems()
            .each(|node| node.after.push(label.clone()))
    }

    /// Makes the systems members of `set`, so that others can be ordered
    /// against them as a whole.
    fn in_set(self, set: impl SystemSet) -> Systems {
        let label = Label::of_set(set);
        self.into_systems()
            .each(|node| node.labels.push(label.clone()))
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
    /// changes nothing. It is asked once, before the first of these systems,
    /// and sees everything done by those that any of these is told to go
    /// after, unless that comes after another of these itself.
    ///
    /// Given several conditions, a later one is only asked if the earlier ones
    /// said yes. One that cannot be asked, for lack of its
    /// [`Single`](crate::Single) entity, says no.
    fn run_if<M, C: IntoSystem<M, bool>>(self, condition: C) -> Systems {
        let mut systems = self.into_systems();
        let (mut gate, is_open) = Node::gate(condition);
        let position = systems.nodes.len();
        for (at, node) in systems.nodes.iter_mut().enumerate() {
            match &node.opens {
                Some(earlier) if systems.conditions.contains(&at) => {
                    gate.gates.push(Arc::clone(earlier));
                    systems.chained.push((at, position));
                }
                _ => {
                    node.gates.push(Arc::clone(&is_open));
                    systems.chained.push((position, at));
                }
            }
        }
        systems.nodes.push(gate);
        systems.conditions.push(position);
        systems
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
        const { assert!(F::OBSERVES == 0, "{}", ONLY_OBSERVERS) };
        Systems {
            nodes: vec![Node {
                labels: vec![Label::of_function::<F>()],
                ..Node::new(Fallible(self.into_system()))
            }],
            chained: Vec::new(),
            parts: vec![Range { start: 0, end: 1 }],
            conditions: Vec::new(),
        }
    }
}

/// A run condition: a system that notes its answer for others to see.
struct Gate<S> {
    condition: S,
    is_open: Arc<AtomicBool>,
}

// SAFETY: everything but the result is the inner system's.
unsafe impl<S: System<Out = bool>> System for Gate<S> {
    type Out = ();

    fn name(&self) -> &'static str {
        self.condition.name()
    }

    fn init(&mut self, world: &mut World, access: &mut SystemAccess) {
        self.condition.init(world, access);
    }

    unsafe fn run(
        &mut self,
        host: Host<'_>,
        run: Run,
        first_lane: Lane,
        deferred: &mut [Deferred],
    ) -> Result<(), BoxError> {
        // A condition that cannot be asked must not leave its last answer.
        self.is_open.store(false, Ordering::Relaxed);
        // SAFETY: passed on from the caller.
        let answer = unsafe { self.condition.run(host, run, first_lane, deferred) }?;
        // Relaxed: whoever looks is ordered after this system.
        self.is_open.store(answer, Ordering::Relaxed);
        Ok(())
    }
}

impl Node {
    fn new(system: impl System<Out = ()>) -> Self {
        Self {
            labels: Vec::new(),
            before: Vec::new(),
            after: Vec::new(),
            system: Bound::No(Box::new(system)),
            opens: None,
            gates: Vec::new(),
        }
    }

    /// A node that asks `condition`, and where to find its latest answer.
    pub fn gate<M, C: IntoSystem<M, bool>>(condition: C) -> (Self, Arc<AtomicBool>) {
        const { assert!(C::OBSERVES == 0, "{}", ONLY_OBSERVERS) };
        let is_open = Arc::new(AtomicBool::new(false));
        let gate = Gate {
            condition: condition.into_system(),
            is_open: Arc::clone(&is_open),
        };
        let node = Self {
            opens: Some(Arc::clone(&is_open)),
            ..Self::new(gate)
        };
        (node, is_open)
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
                    conditions: Vec::new(),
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
