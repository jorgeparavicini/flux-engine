use super::World;
use crate::Entity;
use crate::command::Commands;
use crate::component::{Component, WritesInPlace};
use crate::resource::Resource;
use crate::tick::Mut;
use std::ops::Deref;

/// A world in the middle of a structural change.
///
/// Everything can be read, and values can be written, but entities and
/// components can only be added or removed through
/// [`commands`](Self::commands), which apply once the change is complete.
pub struct DeferredWorld<'w>(&'w mut World);

impl<'w> DeferredWorld<'w> {
    pub(crate) const fn new(world: &'w mut World) -> Self {
        Self(world)
    }

    /// See [`World::get_mut`].
    pub fn get_mut<T: Component<Writes: WritesInPlace>>(
        &mut self,
        entity: Entity,
    ) -> Option<<T::Writes as WritesInPlace>::Mut<'_, T>> {
        self.0.get_mut::<T>(entity)
    }

    /// See [`World::resource_mut`].
    pub fn resource_mut<T: Resource>(&mut self) -> Option<Mut<'_, T>> {
        self.0.resource_mut()
    }

    /// See [`World::send_event`].
    pub fn send_event<E: Send + Sync + 'static>(&mut self, event: E) {
        self.0.send_event(event);
    }

    /// Records changes that apply once the current one is complete.
    pub const fn commands(&mut self) -> Commands<'_, '_> {
        let World {
            observers,
            structure,
            ..
        } = &mut *self.0;
        Commands::allocating(
            &mut observers.under_way.queue,
            &mut structure.entities,
            &mut observers.under_way.spawned,
        )
    }
}

impl Deref for DeferredWorld<'_> {
    type Target = World;

    fn deref(&self) -> &World {
        self.0
    }
}
