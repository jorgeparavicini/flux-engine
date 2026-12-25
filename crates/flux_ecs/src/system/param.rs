use super::BoxError;
use super::Host;
use super::function::init_param;
use crate::World;
use crate::access::{QueryAccess, SystemAccess};
use crate::command::{Commands, Deferred};
use crate::component::ComponentId;
use crate::entity::{Entity, Lane};
use crate::hash::FastSet;
use crate::query::{PreparedQuery, Query, QueryData, QueryFilter, SingleError, prepare};
use crate::relation::{Links, Relation};
use crate::resource::{Resource, ResourceId};
use crate::tick::{Kept, Mut, Ref, Run, Stamp, Tick};
use crate::world::QueryState;
use std::any::type_name;
use std::cell::UnsafeCell;
use std::fmt;
use std::marker::PhantomData;
use std::ops::{Deref, DerefMut};

/// An argument of a system.
///
/// Tuples of parameters are parameters, and `#[derive(SystemParam)]` makes one
/// of a struct whose fields are.
///
/// # Safety
///
/// `init` declares everything the fetched item can touch.
#[diagnostic::on_unimplemented(
    message = "`{Self}` is not a system parameter",
    note = "parameters are `Query`, `Single`, `Res`, `ResMut`, `Commands`, `EventReader`, `EventWriter`, `Local`, `Sources`, `NonSend`, `NonSendMut`, `ParamSet`, `&World`, `&mut World`, `Option`s of those that may be missing, tuples, and structs with `#[derive(SystemParam)]`"
)]
pub unsafe trait SystemParam: Sized {
    /// How many [`On`](crate::On)s this contains. A system with one is an
    /// observer.
    const OBSERVES: usize = 0;
    /// Kept by the system between runs.
    type State: Send + Sync + 'static;
    /// What the system receives.
    type Item<'w, 's>: SystemParam<State = Self::State>;

    /// Prepares the state and declares what fetching touches. A parameter
    /// made of others initialises each through [`SystemAccess::param`].
    fn init(world: &mut World, access: &mut SystemAccess) -> Self::State;

    /// # Errors
    ///
    /// If the parameter is not available now; the system then does not run.
    ///
    /// # Safety
    ///
    /// `state` was made for this world, and nothing that conflicts with the
    /// declared access is in use.
    unsafe fn fetch<'w, 's>(
        state: &'s mut Self::State,
        cx: &SystemCx<'w, 's>,
    ) -> Result<Self::Item<'w, 's>, ParamError>;

    /// Finds out whether [`fetch`](Self::fetch) would fail, without fetching.
    ///
    /// A [`ParamSet`] calls it for all its parts in every run, even if it is never
    /// asked for the item. So this is where a cursor that a parameter keeps has to
    /// begin its run, and `fetch` calls it first.
    ///
    /// # Errors
    ///
    /// Those of `fetch`.
    ///
    /// # Safety
    ///
    /// As for `fetch`.
    #[doc(hidden)]
    unsafe fn check(_state: &mut Self::State, _cx: &SystemCx<'_, '_>) -> Result<(), ParamError> {
        Ok(())
    }
}

/// What parameters are fetched from.
pub struct SystemCx<'w, 's> {
    pub(crate) host: Host<'w>,
    pub(crate) run: Run,
    pub(super) first_lane: Lane,
    /// One per `Commands`; each is only borrowed by its own.
    pub(super) deferred: &'s [UnsafeCell<Deferred>],
}

impl<'w> SystemCx<'w, '_> {
    /// The world, for parameters that declare what they touch of it.
    pub(crate) const fn world(&self) -> &'w World {
        // SAFETY: `&mut World` conflicts with whatever touches the world.
        unsafe { self.host.world.as_ref() }
    }
}

/// Why a parameter is not available.
pub struct ParamError {
    message: String,
    /// Whether the system is just not needed now, rather than broken.
    is_benign: bool,
}

impl ParamError {
    /// Whether `error` says that a system was just not needed, for lack of the
    /// one entity it deals with.
    pub(crate) fn is_benign(error: &BoxError) -> bool {
        let error = error.downcast_ref::<Self>();
        error.is_some_and(|error| error.is_benign)
    }

    pub(crate) fn missing<T>() -> Self {
        Self {
            message: format!(
                "`{}` does not exist; was it inserted, and by a system this one is ordered after?",
                type_name::<T>()
            ),
            is_benign: false,
        }
    }

    fn missing_non_send<T>() -> Self {
        Self {
            message: format!(
                "`{}` is not among the non-send values; put it in a `NonSendResources`, and pass \
                 that to `Schedule::run_with` or `World::run_system_with`",
                type_name::<T>()
            ),
            is_benign: false,
        }
    }

    fn unmatched<P>(error: SingleError) -> Self {
        Self {
            message: format!("`{}`: {error}", type_name::<P>()),
            is_benign: true,
        }
    }
}

impl fmt::Display for ParamError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.message)
    }
}

impl fmt::Debug for ParamError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        fmt::Display::fmt(self, f)
    }
}

impl std::error::Error for ParamError {}

impl SystemAccess {
    /// Initialises a parameter that is part of another.
    ///
    /// # Panics
    ///
    /// If it conflicts with the parameters initialised before it.
    pub fn param<P: SystemParam>(&mut self, world: &mut World) -> P::State {
        init_param::<P>(world, self)
    }
}

// SAFETY: declares what the query declares.
unsafe impl<D: QueryData, F: QueryFilter> SystemParam for Query<'_, '_, D, F> {
    type State = PreparedQuery<D, F>;
    type Item<'w, 's> = Query<'w, 's, D, F>;

    fn init(world: &mut World, access: &mut SystemAccess) -> Self::State {
        let mut query = QueryAccess::default();
        let state = prepare::<D, F>(&mut world.structure, &mut query);
        access.add_query(query);
        state
    }

    unsafe fn fetch<'w, 's>(
        state: &'s mut Self::State,
        cx: &SystemCx<'w, 's>,
    ) -> Result<Query<'w, 's, D, F>, ParamError> {
        // SAFETY: the access was declared.
        Ok(unsafe { state.query(&cx.world().structure, cx.run) })
    }
}

/// The one entity that matches a query, as a system parameter.
///
/// A schedule skips the system while there is none, or more than one. Ask for
/// `Option<Single<..>>` to run when there is none; with several it is skipped
/// all the same.
///
/// ```
/// use flux_ecs::{Component, Query, Single, With, Without, World};
///
/// #[derive(Component)]
/// struct Position(f32);
/// #[derive(Component)]
/// struct Player;
///
/// fn chase(
///     player: Single<&Position, With<Player>>,
///     mut others: Query<&mut Position, Without<Player>>,
/// ) {
///     for position in &mut others {
///         position.0 += (player.0 - position.0).signum();
///     }
/// }
/// # let mut world = World::new();
/// # world.spawn((Position(5.0), Player));
/// # let other = world.spawn(Position(0.0));
/// # world.run_system(chase).unwrap();
/// # assert_eq!(world.get::<Position>(other).unwrap().0, 1.0);
/// ```
pub struct Single<'w, D: QueryData, F: QueryFilter = ()> {
    item: D::Item<'w>,
    _filter: PhantomData<fn() -> F>,
}

impl<'w, D: QueryData, F: QueryFilter> Single<'w, D, F> {
    /// What the query fetched, on its own.
    pub fn into_inner(self) -> D::Item<'w> {
        self.item
    }
}

impl<'w, D: QueryData, F: QueryFilter> Deref for Single<'w, D, F> {
    type Target = D::Item<'w>;

    fn deref(&self) -> &Self::Target {
        &self.item
    }
}

impl<D: QueryData, F: QueryFilter> DerefMut for Single<'_, D, F> {
    fn deref_mut(&mut self) -> &mut Self::Target {
        &mut self.item
    }
}

/// Finds out whether there is a single match, which marks nothing as changed.
///
/// # Safety
///
/// As for [`SystemParam::fetch`].
unsafe fn check_single<D: QueryData, F: QueryFilter>(
    state: &mut PreparedQuery<D, F>,
    cx: &SystemCx<'_, '_>,
) -> Result<(), SingleError> {
    // SAFETY: the access was declared.
    let query: Query<'_, '_, D, F> = unsafe { state.query(&cx.world().structure, cx.run) };
    query.single().map(drop)
}

/// # Safety
///
/// As for [`SystemParam::fetch`].
unsafe fn fetch_single<'w, D: QueryData, F: QueryFilter>(
    state: &mut PreparedQuery<D, F>,
    cx: &SystemCx<'w, '_>,
) -> Result<Single<'w, D, F>, SingleError> {
    // SAFETY: passed on from the caller.
    unsafe { check_single::<D, F>(state, cx) }?;
    // SAFETY: the access was declared.
    let query: Query<'w, '_, D, F> = unsafe { state.query(&cx.world().structure, cx.run) };
    let item = query.into_iter_mut().next().expect("just matched");
    Ok(Single {
        item,
        _filter: PhantomData,
    })
}

// SAFETY: declares what the query declares.
unsafe impl<D: QueryData, F: QueryFilter> SystemParam for Single<'_, D, F> {
    type State = PreparedQuery<D, F>;
    type Item<'w, 's> = Single<'w, D, F>;

    fn init(world: &mut World, access: &mut SystemAccess) -> Self::State {
        Query::<D, F>::init(world, access)
    }

    unsafe fn fetch<'w, 's>(
        state: &'s mut Self::State,
        cx: &SystemCx<'w, 's>,
    ) -> Result<Single<'w, D, F>, ParamError> {
        // SAFETY: passed on from the caller.
        let single = unsafe { fetch_single(state, cx) };
        single.map_err(ParamError::unmatched::<Self>)
    }

    unsafe fn check(state: &mut Self::State, cx: &SystemCx<'_, '_>) -> Result<(), ParamError> {
        // SAFETY: passed on from the caller.
        let single = unsafe { check_single::<D, F>(state, cx) };
        single.map_err(ParamError::unmatched::<Self>)
    }
}

// SAFETY: declares what the query declares.
unsafe impl<D: QueryData, F: QueryFilter> SystemParam for Option<Single<'_, D, F>> {
    type State = PreparedQuery<D, F>;
    type Item<'w, 's> = Option<Single<'w, D, F>>;

    fn init(world: &mut World, access: &mut SystemAccess) -> Self::State {
        Query::<D, F>::init(world, access)
    }

    unsafe fn fetch<'w, 's>(
        state: &'s mut Self::State,
        cx: &SystemCx<'w, 's>,
    ) -> Result<Option<Single<'w, D, F>>, ParamError> {
        // SAFETY: passed on from the caller.
        match unsafe { fetch_single(state, cx) } {
            Ok(single) => Ok(Some(single)),
            Err(SingleError::NoMatch) => Ok(None),
            Err(error @ SingleError::SeveralMatches) => Err(ParamError::unmatched::<Self>(error)),
        }
    }

    unsafe fn check(state: &mut Self::State, cx: &SystemCx<'_, '_>) -> Result<(), ParamError> {
        // SAFETY: passed on from the caller.
        match unsafe { check_single::<D, F>(state, cx) } {
            Ok(()) | Err(SingleError::NoMatch) => Ok(()),
            Err(error @ SingleError::SeveralMatches) => Err(ParamError::unmatched::<Self>(error)),
        }
    }
}

/// Implements a resource parameter, and `Option` of it.
macro_rules! resource_param {
    ($name:ident, $bound:path, $declare:ident, $write:expr, $missing:ident, |$state:ident, $cx:ident| $fetch:expr) => {
        // SAFETY: declares the use of `T`.
        unsafe impl<T: $bound> SystemParam for $name<'_, T> {
            type State = ResourceId;
            type Item<'w, 's> = $name<'w, T>;

            fn init(world: &mut World, access: &mut SystemAccess) -> ResourceId {
                <Option<Self>>::init(world, access)
            }

            unsafe fn fetch<'w, 's>(
                state: &'s mut ResourceId,
                cx: &SystemCx<'w, 's>,
            ) -> Result<$name<'w, T>, ParamError> {
                // SAFETY: passed on from the caller.
                let value: Option<$name<'w, T>> = unsafe { <Option<Self>>::fetch(state, cx) }?;
                value.ok_or_else(ParamError::$missing::<T>)
            }

            unsafe fn check(
                state: &mut ResourceId,
                cx: &SystemCx<'_, '_>,
            ) -> Result<(), ParamError> {
                // SAFETY: passed on from the caller. To fetch it leaves no trace.
                unsafe { <Self as SystemParam>::fetch(state, cx) }.map(drop)
            }
        }

        // SAFETY: declares the use of `T`.
        unsafe impl<T: $bound> SystemParam for Option<$name<'_, T>> {
            type State = ResourceId;
            type Item<'w, 's> = Option<$name<'w, T>>;

            fn init(world: &mut World, access: &mut SystemAccess) -> ResourceId {
                let id = world.resources.register::<T>();
                access.$declare(id, $write);
                id
            }

            unsafe fn fetch<'w, 's>(
                &mut $state: &'s mut ResourceId,
                $cx: &SystemCx<'w, 's>,
            ) -> Result<Option<$name<'w, T>>, ParamError> {
                Ok($fetch)
            }
        }
    };
}

resource_param!(Ref, Resource, add_resource, false, missing, |id, cx| {
    // SAFETY: the declared read excludes writers.
    let found = unsafe { cx.world().resources.get::<T>(id) };
    found.map(|(value, ticks)| Ref::new(value, ticks.by_ref(), cx.run))
});

resource_param!(Mut, Resource, add_resource, true, missing, |id, cx| {
    // SAFETY: the declared write excludes every other use.
    let found = unsafe { cx.world().resources.get_mut::<T>(id) };
    found.map(|(value, ticks)| Mut::new(value, Stamp::of_resource(ticks, cx.run)))
});

/// Shared access to a value in [`NonSendResources`](crate::NonSendResources), as a system parameter.
/// It keeps the system on the thread that runs the schedule.
pub struct NonSend<'w, T>(&'w T);

/// Mutable access to a value in [`NonSendResources`](crate::NonSendResources), as a system parameter.
/// It keeps the system on the thread that runs the schedule.
pub struct NonSendMut<'w, T>(&'w mut T);

impl<T> Deref for NonSend<'_, T> {
    type Target = T;

    fn deref(&self) -> &T {
        self.0
    }
}

impl<T> Deref for NonSendMut<'_, T> {
    type Target = T;

    fn deref(&self) -> &T {
        self.0
    }
}

impl<T> DerefMut for NonSendMut<'_, T> {
    fn deref_mut(&mut self) -> &mut T {
        self.0
    }
}

/// The bound that non-send values need.
pub trait Any: 'static {}
impl<T: 'static> Any for T {}

resource_param!(
    NonSend,
    Any,
    add_non_send,
    false,
    missing_non_send,
    |_id, cx| {
        // SAFETY: the declared read excludes writers.
        cx.host
            .non_send
            .and_then(|values| unsafe { values.get_unchecked::<T>() })
            .map(NonSend)
    }
);

resource_param!(
    NonSendMut,
    Any,
    add_non_send,
    true,
    missing_non_send,
    |_id, cx| {
        // SAFETY: the declared write excludes every other use.
        cx.host
            .non_send
            .and_then(|values| unsafe { values.get_mut_unchecked::<T>() })
            .map(NonSendMut)
    }
);

// SAFETY: touches nothing but its own queue, and entities' ids, which do not
// change while systems run.
unsafe impl SystemParam for Commands<'_, '_> {
    /// Which of the system's `Commands` this is.
    type State = usize;
    type Item<'w, 's> = Commands<'w, 's>;

    fn init(_world: &mut World, access: &mut SystemAccess) -> usize {
        access.add_commands()
    }

    unsafe fn fetch<'w, 's>(
        &mut index: &'s mut usize,
        cx: &SystemCx<'w, 's>,
    ) -> Result<Commands<'w, 's>, ParamError> {
        let lane = Lane {
            index: cx.first_lane.index + index,
            count: cx.first_lane.count,
        };
        // SAFETY: every `Commands` has an index of its own.
        let deferred = unsafe { &mut *cx.deferred[index].get() };
        Ok(Commands::reserving(
            deferred,
            &cx.world().structure.entities,
            lane,
        ))
    }
}

/// A value the system keeps between runs, as a system parameter. It starts as
/// the default.
///
/// ```
/// use flux_ecs::{Local, Schedule, World};
///
/// fn every_other_run(mut runs: Local<u32>) {
///     *runs += 1;
///     if runs.is_multiple_of(2) {
///         println!("run {}", *runs);
///     }
/// }
/// # let mut schedule = Schedule::new();
/// # schedule.add(every_other_run).run(&mut World::new()).unwrap();
/// ```
pub struct Local<'s, T: Default + Send + Sync + 'static>(&'s mut T);

impl<T: Default + Send + Sync + 'static> Deref for Local<'_, T> {
    type Target = T;

    fn deref(&self) -> &T {
        self.0
    }
}

impl<T: Default + Send + Sync + 'static> DerefMut for Local<'_, T> {
    fn deref_mut(&mut self) -> &mut T {
        self.0
    }
}

// SAFETY: touches only its own state.
unsafe impl<T: Default + Send + Sync + 'static> SystemParam for Local<'_, T> {
    type State = T;
    type Item<'w, 's> = Local<'s, T>;

    fn init(_world: &mut World, _access: &mut SystemAccess) -> T {
        T::default()
    }

    unsafe fn fetch<'s>(
        state: &'s mut T,
        _cx: &SystemCx<'_, 's>,
    ) -> Result<Local<'s, T>, ParamError> {
        Ok(Local(state))
    }
}

/// Finds entities by whom they point at, as a system parameter: the children
/// of a parent, for `Sources<ChildOf>`.
///
/// ```
/// use flux_ecs::{ChildOf, Component, Entity, Query, Sources, With, World};
///
/// #[derive(Component)]
/// struct Squad;
/// #[derive(Component)]
/// struct Health(u32);
///
/// fn total(squads: Query<Entity, With<Squad>>, members: Sources<ChildOf>, healths: Query<&Health>) {
///     for squad in &squads {
///         let all = members.of(squad).iter();
///         let sum: u32 = all.filter_map(|&member| healths.get(member).ok()).map(|h| h.0).sum();
///         assert_eq!(sum, 30);
///     }
/// }
/// # let mut world = World::new();
/// # let squad = world.spawn(Squad);
/// # world.spawn_batch([10, 20].map(|health| (Health(health), ChildOf(squad))));
/// # world.run_system(total).unwrap();
/// ```
pub struct Sources<'w, R: Relation> {
    links: &'w Links,
    run: Run,
    _relation: PhantomData<fn() -> R>,
}

impl<R: Relation> Copy for Sources<'_, R> {}

impl<R: Relation> Clone for Sources<'_, R> {
    fn clone(&self) -> Self {
        *self
    }
}

impl<'w, R: Relation> Sources<'w, R> {
    /// The entities whose `R` points at `target`, in no particular order.
    #[must_use]
    pub fn of(&self, target: Entity) -> &'w [Entity] {
        self.links.sources(target)
    }

    /// Everything below `target`: its sources, theirs, and so on. Each comes once,
    /// after the entity it points at.
    ///
    /// ```
    /// use flux_ecs::{ChildOf, Component, Entity, Query, Sources, With, World};
    ///
    /// #[derive(Component)]
    /// struct Model;
    /// #[derive(Component, Debug, PartialEq)]
    /// struct Tint(u32);
    ///
    /// fn redden(
    ///     models: Query<Entity, With<Model>>,
    ///     parts: Sources<ChildOf>,
    ///     mut tints: Query<&mut Tint>,
    /// ) {
    ///     for part in models.iter().flat_map(|model| parts.below(model)) {
    ///         if let Ok(tint) = tints.get_mut(part) {
    ///             tint.0 = 0xFF_00_00;
    ///         }
    ///     }
    /// }
    /// # let mut world = World::new();
    /// # let model = world.spawn(Model);
    /// # let arm = world.spawn(ChildOf(model));
    /// # let hand = world.spawn((ChildOf(arm), Tint(0)));
    /// # world.run_system(redden).unwrap();
    /// # assert_eq!(world.get(hand), Some(&Tint(0xFF_00_00)));
    /// ```
    pub fn below(self, target: Entity) -> impl Iterator<Item = Entity> + use<'w, R> {
        let mut open = vec![self.of(target).iter()];
        std::iter::from_fn(move || {
            loop {
                match open.last_mut()?.next() {
                    // An entity points at one other, so the start of a cycle is
                    // the only one to be met again.
                    Some(&source) if source != target => {
                        open.push(self.of(source).iter());
                        return Some(source);
                    }
                    Some(_) => {}
                    None => {
                        open.pop();
                    }
                }
            }
        })
    }

    /// Everything above `source`: the entity it points at, the one that points at,
    /// and so on. Ends before anything comes again.
    pub fn above(self, source: Entity) -> impl Iterator<Item = Entity> + use<'w, R> {
        let (mut last, mut seen) = (source, FastSet::default());
        std::iter::from_fn(move || {
            let target = self.links.target(last)?;
            seen.insert(std::mem::replace(&mut last, target));
            (!seen.contains(&last)).then_some(last)
        })
        .fuse()
    }

    /// Whether `source`, which is alive, lost its `R` since this system last
    /// ran, and has not got another. For entities whose `R` changed there is
    /// [`Changed`](crate::Changed).
    #[must_use]
    pub fn lost_target(&self, source: Entity) -> bool {
        self.links.unlinked(source) > self.run.last
    }

    /// Whether there may be entities that [lost their
    /// target](Self::lost_target). Those that died with their `R` do not
    /// count.
    #[must_use]
    #[expect(
        clippy::missing_const_for_fn,
        reason = "comparing ticks is const only within this crate"
    )]
    pub fn any_lost_target(&self) -> bool {
        self.links.last_unlinked() > self.run.last
    }
}

// SAFETY: links only change with the structure of the world, which no system
// changes while others run.
unsafe impl<R: Relation> SystemParam for Sources<'_, R> {
    type State = ComponentId;
    type Item<'w, 's> = Sources<'w, R>;

    fn init(world: &mut World, access: &mut SystemAccess) -> ComponentId {
        access.read_structure();
        world.structure.register::<R>()
    }

    unsafe fn fetch<'w, 's>(
        &mut id: &'s mut ComponentId,
        cx: &SystemCx<'w, 's>,
    ) -> Result<Sources<'w, R>, ParamError> {
        Ok(Sources {
            links: cx.world().structure.links(id).expect("a relation"),
            run: cx.run,
            _relation: PhantomData,
        })
    }
}

// SAFETY: declares a read of the whole world.
unsafe impl SystemParam for &World {
    type State = ();
    type Item<'w, 's> = &'w World;

    fn init(_world: &mut World, access: &mut SystemAccess) {
        access.read_world();
    }

    unsafe fn fetch<'w, 's>(
        (): &'s mut (),
        cx: &SystemCx<'w, 's>,
    ) -> Result<&'w World, ParamError> {
        Ok(cx.world())
    }
}

// SAFETY: declares a write of the whole world.
unsafe impl SystemParam for &mut World {
    type State = ();
    type Item<'w, 's> = &'w mut World;

    fn init(_world: &mut World, access: &mut SystemAccess) {
        access.write_world();
    }

    unsafe fn fetch<'w, 's>(
        (): &'s mut (),
        cx: &SystemCx<'w, 's>,
    ) -> Result<&'w mut World, ParamError> {
        // SAFETY: the declared write excludes every other use, and makes the
        // host one that was made from a mutable reference.
        Ok(unsafe { &mut *cx.host.world.as_ptr() })
    }
}

/// A [`QueryState`] that a system keeps, and when that last ran.
pub struct KeptQuery<D: QueryData, F: QueryFilter> {
    query: QueryState<D, F>,
    last: Kept<Tick>,
}

// SAFETY: touches only its own state. Using that takes a world.
unsafe impl<D: QueryData + 'static, F: QueryFilter + 'static> SystemParam
    for &mut QueryState<D, F>
{
    type State = KeptQuery<D, F>;
    type Item<'w, 's> = &'s mut QueryState<D, F>;

    fn init(world: &mut World, _access: &mut SystemAccess) -> Self::State {
        KeptQuery {
            query: QueryState::new(world),
            last: Kept::new(Tick::ZERO),
        }
    }

    unsafe fn fetch<'s>(
        state: &'s mut Self::State,
        cx: &SystemCx<'_, 's>,
    ) -> Result<&'s mut QueryState<D, F>, ParamError> {
        // SAFETY: passed on from the caller.
        unsafe { Self::check(state, cx) }?;
        Ok(&mut state.query)
    }

    unsafe fn check(
        KeptQuery { query, last }: &mut Self::State,
        cx: &SystemCx<'_, '_>,
    ) -> Result<(), ParamError> {
        last.value = query.last();
        last.begin(cx.run);
        query.rewind(last.value);
        Ok(())
    }
}

macro_rules! tuple_param {
    ($($p:ident $i:tt),*) => {
        // SAFETY: every element declares for itself.
        #[allow(unused_variables, clippy::unused_unit, reason = "the empty tuple")]
        unsafe impl<$($p: SystemParam),*> SystemParam for ($($p,)*) {
            const OBSERVES: usize = 0 $(+ $p::OBSERVES)*;
            type State = ($($p::State,)*);
            type Item<'w, 's> = ($($p::Item<'w, 's>,)*);

            fn init(world: &mut World, access: &mut SystemAccess) -> Self::State {
                ($(access.param::<$p>(world),)*)
            }

            unsafe fn fetch<'w, 's>(
                state: &'s mut Self::State,
                cx: &SystemCx<'w, 's>,
            ) -> Result<Self::Item<'w, 's>, ParamError> {
                // SAFETY: passed on from the caller.
                Ok(($(unsafe { $p::fetch(&mut state.$i, cx) }?,)*))
            }

            unsafe fn check(
                state: &mut Self::State,
                cx: &SystemCx<'_, '_>,
            ) -> Result<(), ParamError> {
                // SAFETY: passed on from the caller.
                $(unsafe { $p::check(&mut state.$i, cx) }?;)*
                Ok(())
            }
        }
    };
}
for_each_tuple!(tuple_param, unit);

/// Parameters that conflict with each other, used one at a time.
///
/// ```
/// use flux_ecs::{Component, ParamSet, Query, World};
///
/// #[derive(Component)]
/// struct Health(i32);
///
/// fn share_pain(mut healths: ParamSet<(Query<&Health>, Query<&mut Health>)>) {
///     let lowest = healths.p0().iter().map(|health| health.0).min().unwrap_or(0);
///     for health in &mut healths.p1() {
///         health.0 = lowest;
///     }
/// }
/// # World::new().run_system(share_pain).unwrap();
/// ```
pub struct ParamSet<'w, 's, P: SystemParam> {
    state: &'s mut P::State,
    cx: SystemCx<'w, 's>,
}

macro_rules! param_set {
    ($($p:ident $i:tt $method:ident),*) => {
        // SAFETY: every element declares for itself. They are not checked
        // against each other, because only one is fetched at a time.
        unsafe impl<$($p: SystemParam),*> SystemParam for ParamSet<'_, '_, ($($p,)*)> {
            const OBSERVES: usize = 0 $(+ $p::OBSERVES)*;
            type State = ($($p::State,)*);
            type Item<'w, 's> = ParamSet<'w, 's, ($($p,)*)>;

            fn init(world: &mut World, access: &mut SystemAccess) -> Self::State {
                let mut all = access.nested();
                let state = ($({
                    let mut own = all.nested();
                    let state = $p::init(world, &mut own);
                    assert!(
                        !all.is_disturbed_by(&own),
                        "a `ParamSet` of system `{}` has `&mut World` next to a parameter that \
                         relies on the world staying as it is; use the world for both, with a \
                         `&mut QueryState<..>` parameter for queries",
                        all.system()
                    );
                    all.merge(&own);
                    state
                },)*);
                access.merge(&all);
                state
            }

            unsafe fn fetch<'w, 's>(
                state: &'s mut Self::State,
                cx: &SystemCx<'w, 's>,
            ) -> Result<Self::Item<'w, 's>, ParamError> {
                // SAFETY: passed on from the caller.
                unsafe { Self::check(state, cx) }?;
                Ok(ParamSet { state, cx: SystemCx { ..*cx } })
            }

            unsafe fn check(
                state: &mut Self::State,
                cx: &SystemCx<'_, '_>,
            ) -> Result<(), ParamError> {
                // SAFETY: passed on from the caller, one after the other.
                $(unsafe { $p::check(&mut state.$i, cx) }?;)*
                Ok(())
            }
        }

        impl<'w, $($p: SystemParam),*> ParamSet<'w, '_, ($($p,)*)> {
            $(
                /// One of the parameters, in the place of all others.
                ///
                /// # Panics
                ///
                /// If it was there when the system started and no longer is: a
                /// [`Single`] that stopped matching because of what the system
                /// wrote through another parameter.
                pub fn $method(&mut self) -> $p::Item<'_, '_> {
                    // SAFETY: the item borrows the set mutably, so no other
                    // element is in use.
                    let item = unsafe { $p::fetch(&mut self.state.$i, &self.cx) };
                    item.unwrap_or_else(|error| panic!("{error}"))
                }
            )*
        }
    };
}
param_set!(A 0 p0, B 1 p1);
param_set!(A 0 p0, B 1 p1, C 2 p2);
param_set!(A 0 p0, B 1 p1, C 2 p2, D 3 p3);
