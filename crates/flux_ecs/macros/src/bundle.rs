use proc_macro2::TokenStream;
use quote::quote;
use syn::parse::Parse;
use syn::{DeriveInput, Token};

pub fn derive(mut input: DeriveInput) -> syn::Result<TokenStream> {
    reject_packed(&input)?;
    crate::require_thread_safe(&mut input);
    let fields = crate::struct_fields(&input, "Bundle")?;
    let members = crate::members(fields);
    let types: Vec<_> = fields.iter().map(|field| &field.ty).collect();
    let name = &input.ident;
    let (impl_generics, type_generics, where_clause) = input.generics.split_for_impl();
    Ok(quote! {
        // SAFETY: both functions go through the fields in the same order.
        unsafe impl #impl_generics ::flux_ecs::Bundle for #name #type_generics #where_clause {
            fn register(
                components: &mut ::flux_ecs::__private::Components,
                ids: &mut ::std::vec::Vec<::flux_ecs::__private::ComponentId>,
            ) {
                #(<#types as ::flux_ecs::Bundle>::register(components, ids);)*
            }

            unsafe fn visit(this: *mut Self, visitor: &mut impl ::flux_ecs::__private::Visitor) {
                // Another macro may have packed the struct where the derive
                // could not see it.
                const {
                    #(::core::assert!(
                        ::core::mem::align_of::<Self>() >= ::core::mem::align_of::<#types>(),
                        "a bundle cannot be packed: its fields must be aligned"
                    );)*
                }
                // SAFETY: a pointer to a field of `this` is as valid as it.
                #(unsafe {
                    <#types as ::flux_ecs::Bundle>::visit(&raw mut (*this).#members, visitor);
                })*
            }
        }
    })
}

/// Bundles hand out pointers to their fields, which have to be aligned.
fn reject_packed(input: &DeriveInput) -> syn::Result<()> {
    for attribute in &input.attrs {
        if !attribute.path().is_ident("repr") {
            continue;
        }
        attribute.parse_nested_meta(|meta| {
            if meta.path.is_ident("packed") {
                return Err(meta.error("a bundle cannot be packed: its fields must be aligned"));
            }
            // Skip the argument of the likes of `align(8)`.
            if meta.input.peek(syn::token::Paren) {
                let argument;
                syn::parenthesized!(argument in meta.input);
                argument.parse_terminated(syn::Lit::parse, Token![,])?;
            }
            Ok(())
        })?;
    }
    Ok(())
}
