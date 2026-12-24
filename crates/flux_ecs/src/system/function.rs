use super::param::{SystemCx, SystemParam};
use super::{BoxError, Host, reject_conflicts};
use crate::World;
use crate::access::SystemAccess;
use crate::command::Deferred;
use crate::entity::Lane;
use crate::tick::Run;
use std::any::type_name;
use std::cell::UnsafeCell;
use std::marker::PhantomData;

/// Something that runs over a world. Functions become systems through
/// [`IntoSystem`].
///
/// # Safety
///
/// `init` declares everything `run` touches.
pub unsafe trait System: Send + Sync + 'static {
    /// What running yields.
    type Out;

    fn name(&self) -> &'static str;

    /// Prepares for running on `world` and declares what running touches.
    fn init(&mut self, world: &mut World, access: &mut SystemAccess);

    /// # Safety
    ///
    /// `init` was called with this world, and the rest is as for
    /// [`SystemRunner::run`](super::SystemRunner::run). `deferred` has an
    /// entry per declared [`Commands`](crate::Commands).
    unsafe fn run(
        &mut self,
        host: Host<'_>,
        run: Run,
        first_lane: Lane,
        deferred: &mut [Deferred],
    ) -> Result<Self::Out, BoxError>;
}

/// Turns functions and closures into systems.
///
/// The arguments are [`SystemParam`]s: queries, resources, commands, events
/// and so on. A function that takes just `&mut World` is a system too, and
/// runs alone.
#[diagnostic::on_unimplemented(
    message = "`{Self}` is not a system",
    label = "not a system",
    note = "a system is a function whose arguments are all system parameters, such as `Query<..>`, `Res<..>`, `ResMut<..>`, `Commands` or `EventReader<..>`, or just `&mut World`"
)]
pub trait IntoSystem<Marker, Out>: 'static {
    /// How many [`On`](crate::On) parameters it has.
    #[doc(hidden)]
    const OBSERVES: usize;

    /// The system.
    type System: System<Out = Out>;

    /// Makes the system.
    fn into_system(self) -> Self::System;
}

/// What a system in a schedule may return: nothing, or a `Result`.
#[diagnostic::on_unimplemented(
    message = "a system in a schedule cannot return `{Self}`",
    note = "return nothing, or a `Result<(), E>`"
)]
pub trait SystemOutput: 'static {
    /// # Errors
    ///
    /// If the system returned one.
    fn into_result(self) -> Result<(), BoxError>;
}

impl SystemOutput for () {
    fn into_result(self) -> Result<(), BoxError> {
        Ok(())
    }
}

impl<E: Into<BoxError> + 'static> SystemOutput for Result<(), E> {
    fn into_result(self) -> Result<(), BoxError> {
        self.map_err(Into::into)
    }
}

/// Turns what a system returns into whether it failed.
pub struct Fallible<S>(pub S);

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

/// A function whose arguments are the parameters `P`.
pub trait SystemFunction<P: SystemParam, Out>: Send + Sync + 'static {
    fn call(&mut self, params: P::Item<'_, '_>) -> Out;
}

/// A function with the state of its parameters.
pub struct FunctionSystem<P: SystemParam, Out, F> {
    function: F,
    state: Option<P::State>,
    _signature: PhantomData<fn(P) -> Out>,
}

// SAFETY: every parameter declares what it touches.
unsafe impl<P, Out, F> System for FunctionSystem<P, Out, F>
where
    P: SystemParam + 'static,
    Out: 'static,
    F: SystemFunction<P, Out>,
{
    type Out = Out;

    fn name(&self) -> &'static str {
        type_name::<F>()
    }

    fn init(&mut self, world: &mut World, access: &mut SystemAccess) {
        self.state = Some(P::init(world, access));
    }

    unsafe fn run(
        &mut self,
        host: Host<'_>,
        run: Run,
        first_lane: Lane,
        deferred: &mut [Deferred],
    ) -> Result<Out, BoxError> {
        let Host::Shared {
            world,
            non_send,
            cause,
        } = host
        else {
            unreachable!("only exclusive systems get an exclusive world");
        };
        let cx = SystemCx {
            world,
            non_send,
            cause,
            run,
            first_lane,
            // SAFETY: `UnsafeCell<T>` has the layout of `T`, and the slice
            // stays mutably borrowed.
            deferred: unsafe { &*(&raw mut *deferred as *const [UnsafeCell<Deferred>]) },
        };
        let state = self.state.as_mut().expect("initialised");
        // SAFETY: passed on from the caller; `init` rejected parameters that
        // conflict with each other.
        let params = unsafe { P::fetch(state, &cx) }?;
        Ok(self.function.call(params))
    }
}

/// A function that takes the whole world.
pub struct ExclusiveSystem<Out, F> {
    function: F,
    _signature: PhantomData<fn() -> Out>,
}

// SAFETY: declares the whole world.
unsafe impl<Out: 'static, F> System for ExclusiveSystem<Out, F>
where
    F: FnMut(&mut World) -> Out + Send + Sync + 'static,
{
    type Out = Out;

    fn name(&self) -> &'static str {
        type_name::<F>()
    }

    fn init(&mut self, _world: &mut World, access: &mut SystemAccess) {
        access.write_world();
    }

    unsafe fn run(
        &mut self,
        host: Host<'_>,
        _run: Run,
        _first_lane: Lane,
        _deferred: &mut [Deferred],
    ) -> Result<Out, BoxError> {
        let Host::Exclusive(world) = host else {
            unreachable!("exclusive systems get an exclusive world");
        };
        Ok((self.function)(world))
    }
}

/// Marks functions that take the whole world.
pub struct Exclusive;

impl<Out: 'static, F> IntoSystem<Exclusive, Out> for F
where
    F: FnMut(&mut World) -> Out + Send + Sync + 'static,
{
    const OBSERVES: usize = 0;
    type System = ExclusiveSystem<Out, F>;

    fn into_system(self) -> Self::System {
        ExclusiveSystem {
            function: self,
            _signature: PhantomData,
        }
    }
}

macro_rules! function_system {
    ($($p:ident $i:tt),*) => {
        impl<Out: 'static, Func, $($p: SystemParam + 'static),*> SystemFunction<($($p,)*), Out> for Func
        where
            Func: Send + Sync + 'static,
            // The first bound lets the compiler infer the parameters, the
            // second is what gets called.
            for<'a> &'a mut Func: FnMut($($p),*) -> Out + FnMut($($p::Item<'_, '_>),*) -> Out,
        {
            #[allow(non_snake_case, reason = "values named after their types")]
            fn call(&mut self, ($($p,)*): ($($p::Item<'_, '_>,)*)) -> Out {
                #[allow(clippy::too_many_arguments, reason = "as many as the system has")]
                fn call<Out, $($p),*>(mut function: impl FnMut($($p),*) -> Out, $($p: $p),*) -> Out {
                    function($($p),*)
                }
                call(self, $($p),*)
            }
        }

        impl<Out: 'static, Func, $($p: SystemParam + 'static),*> IntoSystem<fn($($p),*) -> Out, Out> for Func
        where
            Func: SystemFunction<($($p,)*), Out>,
        {
            const OBSERVES: usize = <($($p,)*) as SystemParam>::OBSERVES;
            type System = FunctionSystem<($($p,)*), Out, Func>;

            fn into_system(self) -> Self::System {
                FunctionSystem {
                    function: self,
                    state: None,
                    _signature: PhantomData,
                }
            }
        }
    };
}
for_each_tuple!(function_system, unit);

/// Initialises one parameter and rejects it if it conflicts with those
/// before it.
pub fn init_param<P: SystemParam>(world: &mut World, access: &mut SystemAccess) -> P::State {
    let mut own = access.nested();
    let state = P::init(world, &mut own);
    reject_conflicts(
        access.system(),
        access,
        &own,
        &world.structure.components,
        &world.resources,
    );
    access.merge(&own);
    state
}
