//! Components that point at another entity, and the index of who points where.

use crate::Entity;
use crate::component::{Component, Immutable};
use crate::entity_map::EntityMap;
use crate::hash::FastMap;
use crate::tick::Tick;
use flux_ecs_macros::Component;
use std::any::TypeId;

/// A component that links its entity, the *source*, to a *target* entity.
///
/// ```
/// use flux_ecs::{Component, Entity, World};
///
/// #[derive(Component)]
/// #[component(relation)]
/// struct Targets(Entity);
///
/// let mut world = World::new();
/// let target = world.spawn(());
/// let missile = world.spawn(Targets(target));
/// assert_eq!(world.sources::<Targets>(target), [missile]);
///
/// world.despawn(target);
/// assert!(world.get::<Targets>(missile).is_none(), "nothing left to target");
/// ```
///
/// `#[component(relation = despawn)]` despawns the sources with their target
/// instead of unlinking them. Relations are replaced, never changed in place,
/// which is what keeps the index in step.
///
/// A target that is dead already is treated as if it had died just after: the
/// source loses the relation or, with `despawn`, is despawned. So what
/// [`World::spawn`](crate::World::spawn) returns may be dead. An entity that
/// targets itself only loses the relation.
pub trait Relation: Component<Writes = Immutable> {
    /// What becomes of the sources when their target is despawned.
    const ON_TARGET_DESPAWN: OnTargetDespawn;

    /// The entity pointed at.
    fn target(&self) -> Entity;
}

/// What becomes of a relation's sources when their target is despawned.
#[derive(Copy, Clone, PartialEq, Eq, Debug)]
pub enum OnTargetDespawn {
    /// They lose the relation.
    Unlink,
    /// They are despawned too.
    Despawn,
}

/// The parent of an entity. Children are despawned with their parent, and at once
/// if that is dead already.
#[derive(Component, Copy, Clone, PartialEq, Eq, Debug)]
#[component(relation = despawn)]
pub struct ChildOf(pub Entity);

/// A [`Relation`] with its type erased.
#[derive(Copy, Clone, Debug)]
pub struct RelationKind {
    source: fn() -> TypeId,
    pub(crate) on_target_despawn: OnTargetDespawn,
    target: unsafe fn(*const u8) -> Entity,
}

impl RelationKind {
    /// Describes `R`.
    #[must_use]
    pub const fn of<R: Relation>() -> Self {
        /// # Safety
        ///
        /// `value` points at an `R`.
        unsafe fn target<R: Relation>(value: *const u8) -> Entity {
            // SAFETY: guaranteed by the caller.
            unsafe { &*value.cast::<R>() }.target()
        }
        Self {
            source: TypeId::of::<R>,
            on_target_despawn: R::ON_TARGET_DESPAWN,
            target: target::<R>,
        }
    }

    pub(crate) fn describes<T: 'static>(self) -> bool {
        (self.source)() == TypeId::of::<T>()
    }

    /// # Safety
    ///
    /// `value` points at a value of the component this describes.
    pub(crate) unsafe fn target(self, value: *const u8) -> Entity {
        // SAFETY: guaranteed by the caller.
        unsafe { (self.target)(value) }
    }
}

/// Who points at whom, for one relation.
#[derive(Default)]
pub struct Links {
    sources: FastMap<Entity, Vec<Entity>>,
    by_source: EntityMap<Link>,
    /// When any living source last lost its target.
    last_unlinked: Tick,
}

/// Where one entity points.
#[derive(Copy, Clone, Default)]
struct Link {
    /// Its target, and its position among that target's sources. The target is
    /// recorded so that unlinking never asks the component.
    target: Option<(Entity, u32)>,
    /// When it lost its target, if it has none.
    unlinked: Tick,
}

impl Links {
    /// The sources of `target`. Their order is deterministic but arbitrary.
    pub fn sources(&self, target: Entity) -> &[Entity] {
        self.sources.get(&target).map_or(&[], Vec::as_slice)
    }

    /// Where `source` points, if it does.
    pub fn target(&self, source: Entity) -> Option<Entity> {
        let (target, position) = self.by_source.get(source.index()).target?;
        // The slot may belong to another entity by now.
        let is_listed = self.sources(target).get(position as usize) == Some(&source);
        is_listed.then_some(target)
    }

    pub const fn last_unlinked(&self) -> Tick {
        self.last_unlinked
    }

    /// When `source`, which is alive, lost its target; zero if it has one, or
    /// never had.
    pub fn unlinked(&self, source: Entity) -> Tick {
        self.by_source.get(source.index()).unlinked
    }

    pub fn link(&mut self, source: Entity, target: Entity) {
        self.detach(source);
        // Before the source is listed, as it may run out of memory.
        let link = self.by_source.get_mut(source.index());
        let sources = self.sources.entry(target).or_default();
        let position = u32::try_from(sources.len()).expect("fewer sources than entities");
        sources.push(source);
        *link = Link {
            target: Some((target, position)),
            unlinked: Tick::ZERO,
        };
    }

    /// Records that `source` lost its target, if it had one.
    pub fn unlink(&mut self, source: Entity, now: Tick) {
        if self.detach(source) {
            self.by_source.get_mut(source.index()).unlinked = now;
            self.last_unlinked = now;
        }
    }

    /// Forgets `source`, which is dying.
    pub fn forget(&mut self, source: Entity) {
        if self.detach(source) || self.unlinked(source) != Tick::ZERO {
            *self.by_source.get_mut(source.index()) = Link::default();
        }
    }

    /// Takes `source` off its target's list. Returns false if it has none.
    fn detach(&mut self, source: Entity) -> bool {
        let Some((target, position)) = self.by_source.get(source.index()).target else {
            return false;
        };
        self.by_source.get_mut(source.index()).target = None;
        let sources = self.sources.get_mut(&target).expect("linked above");
        sources.swap_remove(position as usize);
        if let Some(moved) = sources.get(position as usize) {
            self.by_source.get_mut(moved.index()).target = Some((target, position));
        } else if sources.is_empty() {
            self.sources.remove(&target);
        }
        true
    }
}
