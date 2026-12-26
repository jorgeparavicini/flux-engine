use proc_macro2::{Span, TokenStream};
use quote::quote;
use syn::visit_mut::VisitMut;
use syn::{DeriveInput, GenericArgument, GenericParam, Lifetime, Type, parse_quote};

pub fn derive(input: DeriveInput) -> syn::Result<TokenStream> {
    let fields = crate::struct_fields(&input, "SystemParam")?;
    let members = crate::members(fields);
    let params: Vec<Type> = fields
        .iter()
        .map(|field| {
            let mut param = field.ty.clone();
            MakeStatic.visit_type_mut(&mut param);
            param
        })
        .collect();
    let positions: Vec<_> = (0..params.len()).map(syn::Index::from).collect();

    let mut impl_generics = input.generics.clone();
    impl_generics.params = impl_generics
        .params
        .into_iter()
        .filter(|parameter| !matches!(parameter, GenericParam::Lifetime(_)))
        .collect();
    let (impl_generics, _, where_clause) = impl_generics.split_for_impl();
    let erased = arguments(&input, |_| parse_quote!('_))?;
    let fetched = arguments(&input, Lifetime::clone)?;

    let name = &input.ident;
    Ok(quote! {
        // SAFETY: every field declares for itself.
        unsafe impl #impl_generics ::flux_ecs::SystemParam for #name<#(#erased),*> #where_clause {
            const OBSERVES: usize = 0 #(+ <#params as ::flux_ecs::SystemParam>::OBSERVES)*;
            type State = (#(<#params as ::flux_ecs::SystemParam>::State,)*);
            type Item<'w, 's> = #name<#(#fetched),*>;

            fn init(
                world: &mut ::flux_ecs::World,
                access: &mut ::flux_ecs::__private::SystemAccess,
            ) -> Self::State {
                (#(access.param::<#params>(world),)*)
            }

            unsafe fn fetch<'w, 's>(
                state: &'s mut Self::State,
                cx: &::flux_ecs::__private::SystemCx<'w, 's>,
            ) -> ::core::result::Result<Self::Item<'w, 's>, ::flux_ecs::__private::ParamError> {
                ::core::result::Result::Ok(#name {
                    // SAFETY: passed on from the caller.
                    #(#members: unsafe {
                        <#params as ::flux_ecs::SystemParam>::fetch(&mut state.#positions, cx)
                    }?,)*
                })
            }

            unsafe fn check(
                state: &mut Self::State,
                cx: &::flux_ecs::__private::SystemCx<'_, '_>,
            ) -> ::core::result::Result<(), ::flux_ecs::__private::ParamError> {
                // SAFETY: passed on from the caller.
                #(unsafe { <#params as ::flux_ecs::SystemParam>::check(&mut state.#positions, cx) }?;)*
                ::core::result::Result::Ok(())
            }
        }
    })
}

/// The struct's generic arguments, with its lifetimes mapped.
fn arguments(
    input: &DeriveInput,
    map: impl Fn(&Lifetime) -> Lifetime,
) -> syn::Result<Vec<GenericArgument>> {
    let parameters = input.generics.params.iter();
    parameters
        .map(|parameter| match parameter {
            GenericParam::Lifetime(parameter) => {
                let lifetime = &parameter.lifetime;
                if lifetime.ident != "w" && lifetime.ident != "s" {
                    return Err(syn::Error::new_spanned(
                        lifetime,
                        "the lifetimes of a system parameter are called `'w`, for the world, and `'s`, for the system's state",
                    ));
                }
                Ok(GenericArgument::Lifetime(map(lifetime)))
            }
            GenericParam::Type(parameter) => {
                let name = &parameter.ident;
                Ok(parse_quote!(#name))
            }
            GenericParam::Const(parameter) => {
                let name = &parameter.ident;
                Ok(parse_quote!(#name))
            }
        })
        .collect()
}

/// Replaces every lifetime with `'static`: which parameter a field is does
/// not depend on them.
struct MakeStatic;

impl VisitMut for MakeStatic {
    fn visit_lifetime_mut(&mut self, lifetime: &mut Lifetime) {
        *lifetime = Lifetime::new("'static", Span::call_site());
    }
}
