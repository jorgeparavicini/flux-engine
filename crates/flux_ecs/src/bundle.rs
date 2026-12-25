//! Sets of components handled together.

use crate::component::{Component, ComponentId, Components, Home};
use crate::hash::{FastMap, RecentMap};
use crate::requirement::Requirement;
use std::any::{TypeId, type_name};
use std::marker::PhantomData;

/// Components that are spawned, inserted or removed in one go.
///
/// Every component is a bundle, and so is every tuple of bundles, however
/// deeply nested. `#[derive(Bundle)]` makes one of a struct of bundles. The
/// order of the components does not matter, but none may appear twice.
///
/// # Safety
///
/// `register` and `visit` go through the same components in the same order,
/// and `visit` passes a pointer to each component's value inside `this`.
#[diagnostic::on_unimplemented(
    message = "`{Self}` is not a component or a bundle of components",
    note = "add `#[derive(Component)]` if it is one piece of data, or `#[derive(Bundle)]` if it is a struct of components"
)]
pub unsafe trait Bundle: Send + Sync + Sized + 'static {
    #[doc(hidden)]
    fn register(components: &mut Components, ids: &mut Vec<ComponentId>);

    /// # Safety
    ///
    /// `this` is valid for reads and writes for as long as the visitor uses
    /// the pointers it is given.
    #[doc(hidden)]
    unsafe fn visit(this: *mut Self, visitor: &mut impl Visitor);
}

/// Receives a pointer to every component value of a bundle, in order.
#[doc(hidden)]
pub trait Visitor {
    /// # Safety
    ///
    /// `value` is valid for reads and writes.
    unsafe fn field<T: Component>(&mut self, value: *mut T);
}

// SAFETY: one component, itself.
unsafe impl<T: Component> Bundle for T {
    fn register(components: &mut Components, ids: &mut Vec<ComponentId>) {
        ids.push(components.register::<T>());
    }

    #[inline]
    unsafe fn visit(this: *mut Self, visitor: &mut impl Visitor) {
        // SAFETY: passed on from the caller.
        unsafe { visitor.field(this) };
    }
}

macro_rules! tuple_bundle {
    ($($t:ident $i:tt),*) => {
        // SAFETY: every element in order, each by its own implementation.
        unsafe impl<$($t: Bundle),*> Bundle for ($($t,)*) {
            fn register(_components: &mut Components, _ids: &mut Vec<ComponentId>) {
                $($t::register(_components, _ids);)*
            }

            #[inline]
            unsafe fn visit(_this: *mut Self, _visitor: &mut impl Visitor) {
                // SAFETY: a pointer to a field of `this` is as valid as it.
                $(unsafe { $t::visit(&raw mut (*_this).$i, _visitor) };)*
            }
        }
    };
}
for_each_tuple!(tuple_bundle, unit);

/// Index of a bundle type in one world.
#[derive(Copy, Clone, PartialEq, Eq, Hash, Debug)]
pub struct BundleId(u32);

/// The id of bundle type `B`, which nothing but the type itself can give.
pub struct BundleOf<B> {
    pub id: BundleId,
    _bundle: PhantomData<fn() -> B>,
}

impl<B> Clone for BundleOf<B> {
    fn clone(&self) -> Self {
        *self
    }
}

impl<B> Copy for BundleOf<B> {}

impl<B> BundleOf<B> {
    const fn new(id: BundleId) -> Self {
        Self {
            id,
            _bundle: PhantomData,
        }
    }
}

/// What a world knows about a bundle type.
pub struct BundleInfo {
    /// In visiting order.
    pub components: Box<[ComponentId]>,
    /// What entities that receive the bundle get in addition, unless they have
    /// it already.
    pub required: Box<[Requirement]>,
    /// Those of the components that are relations.
    pub relations: Box<[ComponentId]>,
    /// Those that are kept in sparse sets.
    pub sets: Box<[ComponentId]>,
    /// Those that are kept as flags.
    pub flags: Box<[ComponentId]>,
    /// Whether anything besides storage has to happen when the bundle arrives
    /// or leaves.
    pub is_reactive: bool,
    /// Whether the others, if any, are kept in tables, so that removing the
    /// bundle may move an entity.
    pub is_in_tables: bool,
}

impl BundleInfo {
    fn new(ids: Box<[ComponentId]>, components: &Components) -> Self {
        let mut required: Vec<Requirement> = Vec::new();
        for &id in &ids {
            add_required(id, &ids, components, &mut required);
        }
        let mut next = 0;
        while let Some(requirement) = required.get(next) {
            add_required(requirement.id, &ids, components, &mut required);
            next += 1;
        }
        let kept = |home| {
            let ids = ids.iter().copied();
            ids.filter(move |id| components.info(*id).home == home)
        };
        let is_relation = |id: &ComponentId| components.info(*id).relation.is_some();
        let mut info = Self {
            sets: kept(Home::Set).collect(),
            flags: kept(Home::Flag).collect(),
            is_in_tables: kept(Home::Table).next().is_some(),
            relations: ids.iter().copied().filter(is_relation).collect(),
            components: ids,
            required: required.into(),
            is_reactive: false,
        };
        info.update_reactions(components);
        info
    }

    fn update_reactions(&mut self, components: &Components) {
        let required = self.required.iter().map(|requirement| requirement.id);
        let mut ids = self.components.iter().copied().chain(required);
        self.is_reactive =
            !self.relations.is_empty() || ids.any(|id| components.info(id).reactions.any());
    }
}

/// Adds what component `id` requires to `required`, except what is there or
/// in the bundle. As the closest requirements are added first, they win.
fn add_required(
    id: ComponentId,
    bundle: &[ComponentId],
    components: &Components,
    required: &mut Vec<Requirement>,
) {
    for requirement in &components.info(id).requires {
        let id = requirement.id;
        if !bundle.contains(&id) && required.iter().all(|other| other.id != id) {
            required.push(requirement.clone());
        }
    }
}

/// The most components one bundle may have, so that a `u128` can hold a flag
/// for each.
const MAX_FIELDS: usize = 128;

/// The bundle types a world has met.
#[derive(Default)]
pub struct Bundles {
    infos: Vec<BundleInfo>,
    by_type: RecentMap<TypeId, BundleId>,
    singles: FastMap<ComponentId, BundleId>,
}

impl Bundles {
    /// `B`'s id, if it has one.
    #[inline]
    pub fn get<B: Bundle>(&mut self) -> Option<BundleOf<B>> {
        self.by_type.get(TypeId::of::<B>()).map(BundleOf::new)
    }

    /// Gives `B`, which consists of `ids`, an id.
    ///
    /// # Panics
    ///
    /// If `B` contains a component twice, or too many.
    pub fn add<B: Bundle>(
        &mut self,
        ids: Vec<ComponentId>,
        components: &Components,
    ) -> BundleOf<B> {
        assert!(
            ids.len() <= MAX_FIELDS,
            "bundle `{}` has more than {MAX_FIELDS} components",
            type_name::<B>()
        );
        for (position, id) in ids.iter().enumerate() {
            assert!(
                !ids[..position].contains(id),
                "bundle `{}` contains `{}` twice",
                type_name::<B>(),
                components.info(*id).name
            );
        }
        let id = match *ids {
            [id] => self.register_single(id, components),
            _ => self.push(ids.into(), components),
        };
        self.by_type.insert(TypeId::of::<B>(), id);
        BundleOf::new(id)
    }

    fn push(&mut self, ids: Box<[ComponentId]>, components: &Components) -> BundleId {
        let id = BundleId(u32::try_from(self.infos.len()).expect("out of bundle ids"));
        self.infos.push(BundleInfo::new(ids, components));
        id
    }

    /// The bundle of just component `id`, for callers that know no type.
    pub fn register_single(&mut self, id: ComponentId, components: &Components) -> BundleId {
        if let Some(&bundle) = self.singles.get(&id) {
            return bundle;
        }
        let bundle = self.push([id].into(), components);
        self.singles.insert(id, bundle);
        bundle
    }

    /// Catches up with reactions added since the bundles were registered.
    pub fn update_reactions(&mut self, components: &Components) {
        for info in &mut self.infos {
            info.update_reactions(components);
        }
    }

    #[inline]
    pub fn info(&self, id: BundleId) -> &BundleInfo {
        &self.infos[id.0 as usize]
    }
}
