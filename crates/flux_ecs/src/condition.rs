//! Common conditions for [`run_if`](crate::IntoSystems::run_if).
//!
//! ```
//! use flux_ecs::{IntoSystems, Resource, Schedule, condition};
//!
//! #[derive(Resource)]
//! struct Settings;
//!
//! fn apply_settings() {}
//!
//! let mut schedule = Schedule::new();
//! schedule.add(apply_settings.run_if(condition::resource_changed::<Settings>));
//! ```
//!
//! A condition is any system that returns a `bool` and changes nothing, so
//! writing one is as easy as writing a system.

use crate::Entity;
use crate::event::EventReader;
use crate::query::{Query, QueryFilter};
use crate::resource::{Res, Resource};

/// Whether the resource exists.
#[must_use]
pub const fn resource_exists<T: Resource>(resource: Option<Res<'_, T>>) -> bool {
    resource.is_some()
}

/// Whether the resource exists and was inserted or written since the
/// condition was last asked.
#[must_use]
pub fn resource_changed<T: Resource>(resource: Option<Res<'_, T>>) -> bool {
    resource.is_some_and(|resource| resource.is_changed())
}

/// Whether any entity passes the filter.
#[must_use]
pub fn any_with<F: QueryFilter>(query: Query<'_, '_, Entity, F>) -> bool {
    !query.is_empty()
}

/// Whether events were sent since the condition was last asked.
#[must_use]
pub fn on_event<E: Send + Sync + 'static>(mut events: EventReader<'_, '_, E>) -> bool {
    events.read().count() > 0
}
