//! Derive macros of `flux_ecs`. Each is documented where that crate exports
//! the trait it implements.

mod bundle;
mod component;
mod query_data;
mod system_param;

use proc_macro::TokenStream;
use quote::quote;
use syn::{DeriveInput, Fields, Index, Member, parse_macro_input, parse_quote};

/// Derives `Component`.
#[proc_macro_derive(Component, attributes(component))]
pub fn derive_component(input: TokenStream) -> TokenStream {
    expand(input, component::derive)
}

/// Derives `Bundle` for a struct of bundles.
#[proc_macro_derive(Bundle)]
pub fn derive_bundle(input: TokenStream) -> TokenStream {
    expand(input, bundle::derive)
}

/// Derives `Resource`.
#[proc_macro_derive(Resource)]
pub fn derive_resource(input: TokenStream) -> TokenStream {
    expand(input, |mut input| {
        require_thread_safe(&mut input);
        let name = &input.ident;
        let (impl_generics, type_generics, where_clause) = input.generics.split_for_impl();
        Ok(quote! {
            impl #impl_generics ::flux_ecs::Resource for #name #type_generics #where_clause {}
        })
    })
}

/// Derives `QueryData` for a struct of query data, so that what is fetched
/// has names.
///
/// References are written with the lifetime `'static`. The derive adds a
/// struct called like this one plus `Item`, with the same fields, for what
/// the query yields, and `ReadOnlyItem` for what it yields when it only
/// reads:
///
/// ```ignore
/// #[derive(QueryData)]
/// struct Body {
///     position: &'static mut Position,
///     velocity: &'static Velocity,
/// }
///
/// fn integrate(mut bodies: Query<Body>) {
///     for body in &mut bodies {
///         body.position.0 += body.velocity.0;
///     }
/// }
/// ```
#[proc_macro_derive(QueryData)]
pub fn derive_query_data(input: TokenStream) -> TokenStream {
    expand(input, query_data::derive)
}

/// Derives `SystemParam` for a struct of
/// system parameters.
///
/// Its lifetimes must be called `'w`, for what is borrowed from the world,
/// and `'s`, for what is borrowed from the system:
///
/// ```ignore
/// #[derive(SystemParam)]
/// struct Physics<'w, 's> {
///     bodies: Query<'w, 's, (&'static mut Position, &'static Velocity)>,
///     time: Res<'w, Time>,
/// }
/// ```
#[proc_macro_derive(SystemParam)]
pub fn derive_system_param(input: TokenStream) -> TokenStream {
    expand(input, system_param::derive)
}

fn expand(
    input: TokenStream,
    derive: impl FnOnce(DeriveInput) -> syn::Result<proc_macro2::TokenStream>,
) -> TokenStream {
    derive(parse_macro_input!(input as DeriveInput))
        .unwrap_or_else(|error| error.to_compile_error())
        .into()
}

/// Bounds every type parameter by what components and resources need.
fn require_thread_safe(input: &mut DeriveInput) {
    for parameter in input.generics.type_params_mut() {
        parameter.bounds.push(parse_quote!(::core::marker::Send));
        parameter.bounds.push(parse_quote!(::core::marker::Sync));
        parameter.bounds.push(parse_quote!('static));
    }
}

/// The fields of a struct; `derive` names the macro in the error for others.
fn struct_fields<'a>(input: &'a DeriveInput, derive: &str) -> syn::Result<&'a Fields> {
    match &input.data {
        syn::Data::Struct(data) => Ok(&data.fields),
        _ => Err(syn::Error::new_spanned(
            &input.ident,
            format!("`#[derive({derive})]` only works on structs"),
        )),
    }
}

/// How to refer to each field, by name or position.
fn members(fields: &Fields) -> Vec<Member> {
    fields
        .iter()
        .enumerate()
        .map(|(position, field)| {
            let position = || Member::Unnamed(Index::from(position));
            field.ident.clone().map_or_else(position, Member::Named)
        })
        .collect()
}
