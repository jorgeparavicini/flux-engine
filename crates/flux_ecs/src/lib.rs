//! An entity component system.
//!
//! A [`World`] holds *entities*, plain handles, and their *components*, plain
//! data. *Systems* are functions that ask for the data they need, and a
//! [`Schedule`] runs them, in parallel where they do not conflict and always
//! with the outcome of running them one after another.
//!
//! ```
//! use flux_ecs::{ChildOf, Commands, Component, Entity, IntoSystems, Query, Schedule, Without, World};
//!
//! #[derive(Component)]
//! struct Position(f32);
//! #[derive(Component)]
//! struct Velocity(f32);
//! /// Comes and goes often, so it is kept out of the entity's table.
//! #[derive(Component)]
//! #[component(sparse)]
//! struct Frozen;
//!
//! fn walk(mut walkers: Query<(&mut Position, &Velocity), Without<Frozen>>) {
//!     for (position, velocity) in &mut walkers {
//!         position.0 += velocity.0;
//!     }
//! }
//!
//! fn freeze_far_ones(positions: Query<(Entity, &Position)>, mut commands: Commands) {
//!     for (entity, position) in &positions {
//!         if position.0 > 10.0 {
//!             commands.entity(entity).insert(Frozen);
//!         }
//!     }
//! }
//!
//! let mut world = World::new();
//! let walker = world.spawn((Position(9.0), Velocity(1.5)));
//! world.spawn((Position(0.0), ChildOf(walker)));
//!
//! let mut schedule = Schedule::new();
//! schedule.add((walk, freeze_far_ones).chain());
//! for _ in 0..3 {
//!     schedule.run(&mut world).unwrap();
//! }
//! assert_eq!(world.get::<Position>(walker).unwrap().0, 10.5);
//! ```
//!
//! # Where to look
//!
//! | To | use |
//! |---|---|
//! | create, change and destroy entities | [`World`], or [`Commands`] from a system |
//! | have entities act on each other | [`Query::for_each_pair`], [`Query::get_many_mut`] |
//! | find entities | [`Query`], [`Single`], [`With`], [`Without`], [`Or`] |
//! | keep an entity without it taking part | [`Disabled`] |
//! | have one component bring others along | [`Component::require`] |
//! | share data that belongs to no entity | [`Res`], [`ResMut`]; [`NonSend`] if bound to a thread |
//! | keep data in a system | [`Local`] |
//! | use parameters that conflict | [`ParamSet`] |
//! | hold a resource and change the world | [`World::resource_scope`] |
//! | look at whatever there is | [`World::debug`] to print an entity, [`World::components`], [`World::entities`] |
//! | run a system once | [`World::run_system`] |
//! | group components in a struct | [`derive(Bundle)`](derive@Bundle) |
//! | save an entity's handle | [`Entity::to_bits`] |
//! | tell systems that something happened | [`EventWriter`], [`EventReader`]; call [`World::end_frame`] once per frame, or see there about fixed steps |
//! | notice that a component was removed | [`World::observe`] with [`On<Remove, T>`](Remove); send an event if a system is to act later |
//! | act at once when something happens | [`World::observe`] with [`On`], [`Signal`]; [`Hooks`] for a component's author |
//! | process only what changed | [`Changed`], [`Added`], [`MaybeChanged`], [`Ref`] |
//! | put entities in a hierarchy | [`ChildOf`], [`propagate`]; [`Relation`] for other links |
//! | walk a hierarchy | [`Sources::of`], [`Sources::below`], [`Sources::above`] |
//! | order systems | [`before`](IntoSystems::before), [`after`](IntoSystems::after), [`chain`](IntoSystems::chain), [`SystemSet`] |
//! | have screens and modes | [`Schedule::run_set_if`] with [`condition::resource_equals`]; [`condition::resource_changed`] for the moment of entering one, written with [`Mut::set_if_neq`]; the same with [`condition::not`] of the other for having left one |
//! | package a feature | a function of `&mut World` and `&mut Schedule`; [`World::init_resource`] for its settings |
//! | run systems only sometimes | [`run_if`](IntoSystems::run_if), [`condition`] |
//! | use several threads within a system | [`Query::par_for_each`], [`Query::par_filter_map`] |
//! | find out what a schedule does | [`Schedule::describe`], [`Schedule::implicit_order`]; [`Schedule::around`] to time it |
//! | name what a query or system takes | [`derive(QueryData)`](derive@QueryData), [`derive(SystemParam)`](derive@SystemParam) |
//!
//! `DESIGN.md`, next to this crate's sources, explains how it works and why.
#![feature(const_trait_impl, const_cmp)]
#![deny(clippy::undocumented_unsafe_blocks)]
#![warn(missing_docs)]

/// Compiles the examples in the README.
#[cfg(doctest)]
#[doc = include_str!("../README.md")]
struct Readme;

// Lets the derives, which name this crate, be used inside it.
extern crate self as flux_ecs;

/// Calls a macro with `A 0`, then `A 0, B 1`, and so on: the generic names
/// and indices of tuples of every supported length. With `unit`, starts with
/// nothing, for the empty tuple.
macro_rules! for_each_tuple {
    ($callback:ident, unit) => {
        $callback!();
        for_each_tuple!($callback);
    };
    ($callback:ident) => {
        for_each_tuple!(@ $callback [] A 0, B 1, C 2, D 3, E 4, G 5, H 6, I 7, J 8, K 9, L 10,
            M 11, N 12, O 13, P 14, Q 15,);
    };
    (@ $callback:ident [$($done:tt)*]) => {};
    (@ $callback:ident [] $name:ident $index:tt, $($rest:tt)*) => {
        $callback!($name $index);
        for_each_tuple!(@ $callback [$name $index] $($rest)*);
    };
    (@ $callback:ident [$($done:tt)+] $name:ident $index:tt, $($rest:tt)*) => {
        $callback!($($done)+, $name $index);
        for_each_tuple!(@ $callback [$($done)+, $name $index] $($rest)*);
    };
}

mod access;
mod bundle;
mod command;
mod component;
pub mod condition;
mod entity;
mod entity_map;
mod event;
mod hash;
mod hierarchy;
mod observer;
mod query;
mod reaction;
mod relation;
mod requirement;
mod resource;
mod schedule;
mod storage;
mod structure;
mod system;
mod threads;
mod tick;
mod world;

pub use bundle::Bundle;
pub use command::{Commands, EntityCommands};
pub use component::{Component, ComponentRef, Immutable, Storage, Tracked, Untracked};
pub use entity::Entity;
pub use event::{EventReader, EventWriter};
pub use flux_ecs_macros::{Bundle, Component, QueryData, Resource, SystemParam};
pub use hierarchy::propagate;
pub use observer::{Add, Discard, Insert, Observable, On, Remove, Signal};
pub use query::{
    Added, Changed, ChangedAtBest, Contiguous, Disabled, EvenDisabled, Has, MaybeChanged, Or,
    Query, QueryData, QueryError, QueryFilter, QueryIter, QueryLookup, ReadOnlyQueryData,
    SingleError, With, Without,
};
pub use reaction::{Hook, Hooks, Lifecycle};
pub use relation::{ChildOf, OnTargetDespawn, Relation};
pub use requirement::Requirements;
pub use resource::{NonSendResources, Res, ResMut, Resource};
pub use schedule::{ImplicitOrder, IntoSystems, Schedule, ScheduleError, SystemSet, Systems};
pub use system::{
    BoxError, IntoSystem, Local, NonSend, NonSendMut, ParamSet, Single, Sources, SystemError,
    SystemParam,
};
pub use tick::{Mut, Ref};
pub use world::{DeferredWorld, ObserverId, QueryState, World};

/// What the derives expand to; not for direct use.
#[doc(hidden)]
pub mod __private {
    pub use crate::access::{QueryAccess, SystemAccess};
    pub use crate::bundle::Visitor;
    pub use crate::component::{ComponentId, Components};
    pub use crate::query::{Row, Shape, TableView, Term};
    pub use crate::relation::RelationKind;
    pub use crate::storage::Table;
    pub use crate::structure::Structure;
    pub use crate::system::{ParamError, SystemCx};
}
