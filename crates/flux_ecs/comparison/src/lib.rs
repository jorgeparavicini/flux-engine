//! The same workloads written for several ECS libraries, so their costs can
//! be compared on one machine with one compiler.
//!
//! Every engine uses its idiomatic fast path: cached queries where it has
//! them, and its batch API for bulk work. Run with `cargo bench`.

/// No workload spawns more.
pub const MOST_ENTITIES: usize = 200_000;

/// Components shared by every engine, sized like a typical moving object.
#[derive(
    Clone,
    Copy,
    flux_ecs::Component,
    bevy_ecs::component::Component,
    shipyard::Component,
    flecs_ecs::macros::Component,
)]
pub struct Transform(pub [f32; 16]);

#[derive(
    Clone,
    Copy,
    flux_ecs::Component,
    bevy_ecs::component::Component,
    shipyard::Component,
    flecs_ecs::macros::Component,
)]
pub struct Position(pub [f32; 3]);

#[derive(
    Clone,
    Copy,
    flux_ecs::Component,
    bevy_ecs::component::Component,
    shipyard::Component,
    flecs_ecs::macros::Component,
)]
pub struct Rotation(pub [f32; 3]);

#[derive(
    Clone,
    Copy,
    flux_ecs::Component,
    bevy_ecs::component::Component,
    shipyard::Component,
    flecs_ecs::macros::Component,
)]
pub struct Velocity(pub [f32; 3]);

/// The component added and removed by the structural-change workload.
#[derive(
    Clone,
    Copy,
    flux_ecs::Component,
    bevy_ecs::component::Component,
    shipyard::Component,
    flecs_ecs::macros::Component,
)]
pub struct Stunned(pub f32);

/// The component every fragmented archetype shares.
#[derive(
    Clone,
    Copy,
    flux_ecs::Component,
    bevy_ecs::component::Component,
    shipyard::Component,
    flecs_ecs::macros::Component,
)]
pub struct Data(pub f32);

/// Makes one otherwise distinct archetype per `N`.
macro_rules! fragments {
    ($($name:ident),+ $(,)?) => {
        $(
            #[derive(
                Clone,
                Copy,
                flux_ecs::Component,
                bevy_ecs::component::Component,
                shipyard::Component,
                flecs_ecs::macros::Component,
            )]
            pub struct $name(pub f32);
        )+

        /// Calls `$callback!` with every fragment component.
        macro_rules! for_each_fragment {
            ($callback:ident) => { $callback!($($name),+); };
        }
    };
}

fragments!(
    FragA, FragB, FragC, FragD, FragE, FragF, FragG, FragH, FragI, FragJ, FragK, FragL, FragM,
    FragN, FragO, FragP, FragQ, FragR, FragS, FragT, FragU, FragV, FragW, FragX, FragY, FragZ,
);

// After the macro above, which the engines use by textual scope.
pub mod engines;

pub type Body = (Transform, Position, Rotation, Velocity);

/// The body every moving object starts with.
#[must_use]
pub const fn body() -> Body {
    (
        Transform([1.0; 16]),
        Position([1.0; 3]),
        Rotation([1.0; 3]),
        Velocity([1.0; 3]),
    )
}

/// One ECS library under comparison.
pub trait Engine {
    const NAME: &'static str;
    type World;
    type Entity: Copy;
    /// A prepared `(&mut Position, &Velocity)` query.
    type Moving;
    /// A prepared `&mut Data` query.
    type Fragmented;
    /// A prepared query of the marked among the moving.
    type Selected;
    /// A prepared query of those that are not marked.
    type Unselected;
    /// Whatever [`lookup`](Self::lookup) can prepare.
    type Reading;

    fn world() -> Self::World;
    /// Spawns `count` bodies one call at a time.
    fn spawn_each(world: &mut Self::World, count: usize) -> Vec<Self::Entity>;
    /// Spawns `count` bodies through the library's bulk path.
    fn spawn_bulk(world: &mut Self::World, count: usize);
    /// Spawns `count` entities in each of the 26 fragment archetypes.
    fn spawn_fragments(world: &mut Self::World, count: usize);
    fn despawn_each(world: &mut Self::World, entities: &[Self::Entity]);

    fn moving(world: &mut Self::World) -> Self::Moving;
    fn integrate(world: &mut Self::World, query: &mut Self::Moving);
    /// The same work in a `for` loop, which is how most systems are written.
    fn integrate_in_loop(world: &mut Self::World, query: &mut Self::Moving);
    fn fragmented(world: &mut Self::World) -> Self::Fragmented;
    fn double(world: &mut Self::World, query: &mut Self::Fragmented);

    fn add_each(world: &mut Self::World, entities: &[Self::Entity]);
    fn remove_each(world: &mut Self::World, entities: &[Self::Entity]);
    /// Adds a component with a value that comes and goes often, by whatever is
    /// meant for that.
    fn attach_each(world: &mut Self::World, entities: &[Self::Entity]) {
        Self::add_each(world, entities);
    }
    /// Takes it off again.
    fn detach_each(world: &mut Self::World, entities: &[Self::Entity]) {
        Self::remove_each(world, entities);
    }
    /// Gets ready for [`select`](Self::select), outside of what is measured.
    fn make_selectable(_world: &mut Self::World, _entities: &[Self::Entity]) {}
    /// Marks entities, by whatever is cheapest to switch on and off.
    fn select(world: &mut Self::World, entities: &[Self::Entity]);
    /// Takes the marks off again.
    fn deselect(world: &mut Self::World, entities: &[Self::Entity]);
    fn selected(world: &mut Self::World) -> Self::Selected;
    /// [`integrate`](Self::integrate) for marked entities only. Returns how
    /// many there were.
    fn integrate_selected(world: &mut Self::World, query: &mut Self::Selected) -> usize;
    fn unselected(world: &mut Self::World) -> Self::Unselected;
    /// [`integrate`](Self::integrate) for all but the marked entities.
    fn integrate_unselected(world: &mut Self::World, query: &mut Self::Unselected) -> usize;
    fn reading(world: &mut Self::World) -> Self::Reading;
    /// Sums one position lane over `entities`, looked up one by one.
    fn lookup(
        world: &mut Self::World,
        reading: &mut Self::Reading,
        entities: &[Self::Entity],
    ) -> f32;
}

/// An engine with a scheduler.
pub trait Scheduled: Engine {
    type Schedule;

    /// Eight systems of which half conflict with another, over a world too
    /// small for their work to matter.
    fn schedule(world: &mut Self::World, single_threaded: bool) -> Self::Schedule;
    /// One system that has 1,000 bodies replaced by new ones, through
    /// commands.
    fn churn(world: &mut Self::World) -> Self::Schedule;
    fn run(world: &mut Self::World, schedule: &mut Self::Schedule);
}

/// An engine that knows which single values were written.
pub trait TracksChanges: Engine {
    /// A prepared query of tracked values that changed since it last ran.
    type Changed;

    fn spawn_tracked(world: &mut Self::World, count: usize) -> Vec<Self::Entity>;
    fn write_tracked(world: &mut Self::World, entities: &[Self::Entity]);
    fn changed(world: &mut Self::World) -> Self::Changed;
    /// Returns how many there were.
    fn visit_changed(world: &mut Self::World, query: &mut Self::Changed) -> usize;
}

/// The per-row work of [`Engine::integrate`].
#[inline(always)]
pub fn integrate_row(position: &mut Position, velocity: &Velocity) {
    for (p, v) in position.0.iter_mut().zip(velocity.0) {
        *p += v;
    }
}
