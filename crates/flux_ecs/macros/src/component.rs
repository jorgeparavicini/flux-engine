use proc_macro2::TokenStream;
use quote::quote;
use syn::parse::{Parse, ParseStream};
use syn::{DeriveInput, Expr, Ident, Member, Token, Type, parenthesized};

/// The contents of `#[component(..)]`.
#[derive(Default)]
#[expect(
    clippy::struct_excessive_bools,
    reason = "one per word of the attribute"
)]
struct Options {
    sparse: bool,
    tracked: bool,
    immutable: bool,
    debug: bool,
    /// What happens to the sources, for relations.
    relation: Option<TokenStream>,
    on_add: Option<Expr>,
    on_insert: Option<Expr>,
    on_discard: Option<Expr>,
    on_remove: Option<Expr>,
    requires: Vec<Requirement>,
}

/// A component type, and what makes a value of it if not `Default`.
struct Requirement {
    component: Type,
    value: Option<Expr>,
}

impl Parse for Requirement {
    fn parse(input: ParseStream) -> syn::Result<Self> {
        let component = input.parse()?;
        let has_value = input.parse::<Option<Token![=]>>()?.is_some();
        let value = has_value.then(|| input.parse()).transpose()?;
        Ok(Self { component, value })
    }
}

impl Options {
    fn parse(input: &DeriveInput) -> syn::Result<Self> {
        let mut options = Self::default();
        for attribute in &input.attrs {
            if !attribute.path().is_ident("component") {
                continue;
            }
            attribute.parse_nested_meta(|meta| {
                let name = meta.path.get_ident().map(Ident::to_string);
                match name.as_deref() {
                    Some("sparse") => options.sparse = true,
                    Some("tracked") => options.tracked = true,
                    Some("immutable") => options.immutable = true,
                    Some("debug") => options.debug = true,
                    Some("relation") if meta.input.peek(syn::Token![=]) => {
                        let policy: Ident = meta.value()?.parse()?;
                        if policy != "despawn" {
                            return Err(meta.error(
                                "the only policy to name is `despawn`; plain `relation` unlinks",
                            ));
                        }
                        options.relation = Some(quote!(Despawn));
                    }
                    Some("relation") => options.relation = Some(quote!(Unlink)),
                    Some("requires") => {
                        let list;
                        parenthesized!(list in meta.input);
                        let list = list.parse_terminated(Requirement::parse, Token![,])?;
                        options.requires.extend(list);
                    }
                    Some("on_add") => options.on_add = Some(meta.value()?.parse()?),
                    Some("on_insert") => options.on_insert = Some(meta.value()?.parse()?),
                    Some("on_discard") => options.on_discard = Some(meta.value()?.parse()?),
                    Some("on_remove") => options.on_remove = Some(meta.value()?.parse()?),
                    _ => {
                        return Err(meta.error(
                            "expected `sparse`, `tracked`, `immutable`, `relation`, `requires`, `debug`, `on_add`, `on_insert`, `on_discard` or `on_remove`",
                        ));
                    }
                }
                Ok(())
            })?;
        }
        let conflict = match (
            options.relation.is_some(),
            options.immutable,
            options.tracked,
        ) {
            (true, _, true) => "relations are always tracked; remove `tracked`",
            (true, true, _) => "relations are always immutable; remove `immutable`",
            (_, true, true) => "immutable components are always tracked; remove `tracked`",
            _ => return Ok(options),
        };
        Err(syn::Error::new_spanned(&input.ident, conflict))
    }
}

pub fn derive(mut input: DeriveInput) -> syn::Result<TokenStream> {
    let options = Options::parse(&input)?;
    crate::require_thread_safe(&mut input);
    let name = &input.ident;
    let (impl_generics, type_generics, where_clause) = input.generics.split_for_impl();

    let storage = if options.sparse {
        quote!(Sparse)
    } else {
        quote!(Table)
    };
    let writes = if options.relation.is_some() || options.immutable {
        quote!(Immutable)
    } else if options.tracked {
        quote!(Tracked)
    } else {
        quote!(Untracked)
    };
    let hook = |hook: &Option<Expr>| {
        hook.as_ref().map_or_else(
            || quote!(::core::option::Option::None),
            |hook| quote!(::core::option::Option::Some(#hook)),
        )
    };
    let (on_add, on_insert, on_discard, on_remove) = (
        hook(&options.on_add),
        hook(&options.on_insert),
        hook(&options.on_discard),
        hook(&options.on_remove),
    );

    let debug = options.debug.then(|| {
        quote! {
            fn debug(
                &self,
            ) -> ::core::option::Option<&(dyn ::core::fmt::Debug + 'static)> {
                ::core::option::Option::Some(self)
            }
        }
    });
    let requirements = options.requires.iter().map(|requirement| {
        let Requirement { component, value } = requirement;
        let value = value.as_ref().map_or_else(
            || quote!(<#component as ::core::default::Default>::default()),
            |value| quote!(#value),
        );
        quote!(requirements.add::<#component>(|| #value);)
    });

    let (relation_kind, relation_impl) = match &options.relation {
        None => (quote!(::core::option::Option::None), TokenStream::new()),
        Some(policy) => {
            let target = target_field(&input)?;
            let kind = quote! {
                ::core::option::Option::Some(::flux_ecs::__private::RelationKind::of::<Self>())
            };
            let relation = quote! {
                impl #impl_generics ::flux_ecs::Relation for #name #type_generics #where_clause {
                    const ON_TARGET_DESPAWN: ::flux_ecs::OnTargetDespawn =
                        ::flux_ecs::OnTargetDespawn::#policy;

                    fn target(&self) -> ::flux_ecs::Entity {
                        self.#target
                    }
                }
            };
            (kind, relation)
        }
    };

    Ok(quote! {
        impl #impl_generics ::flux_ecs::Component for #name #type_generics #where_clause {
            const STORAGE: ::flux_ecs::Storage = ::flux_ecs::Storage::#storage;
            const HOOKS: ::flux_ecs::Hooks = ::flux_ecs::Hooks {
                on_add: #on_add,
                on_insert: #on_insert,
                on_discard: #on_discard,
                on_remove: #on_remove,
            };
            const RELATION: ::core::option::Option<::flux_ecs::__private::RelationKind> =
                #relation_kind;
            type Writes = ::flux_ecs::#writes;
            #debug

            fn require(requirements: &mut ::flux_ecs::Requirements<'_>) {
                let _ = &requirements;
                #(#requirements)*
            }
        }
        #relation_impl
    })
}

/// The field that holds a relation's target: the only one, or the one called
/// `target`.
fn target_field(input: &DeriveInput) -> syn::Result<Member> {
    let members = crate::members(crate::struct_fields(input, "Component")?);
    let named_target = |member: &&Member| matches!(member, Member::Named(name) if name == "target");
    match &*members {
        [only] => Ok(only.clone()),
        several => several.iter().find(named_target).cloned().ok_or_else(|| {
            syn::Error::new_spanned(
                &input.ident,
                "a relation has one field, the target entity, or several of which one is called `target`",
            )
        }),
    }
}
