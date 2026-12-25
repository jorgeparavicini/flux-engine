use proc_macro2::{Ident, TokenStream};
use quote::{format_ident, quote};
use syn::{DeriveInput, Type, Visibility};

/// Everything is delegated to the tuple of the fields' types. What the derive
/// adds is a struct with the fields' names for what is fetched.
pub fn derive(input: DeriveInput) -> syn::Result<TokenStream> {
    let fields = crate::struct_fields(&input, "QueryData")?;
    if !input.generics.params.is_empty() {
        return Err(syn::Error::new_spanned(
            &input.generics,
            "query data cannot be generic; write its references as `&'static T`",
        ));
    }
    let syn::Fields::Named(fields) = fields else {
        return Err(syn::Error::new_spanned(
            &input.ident,
            "query data needs named fields; otherwise a tuple does the same",
        ));
    };
    let query = Query {
        visibility: &input.vis,
        names: fields
            .named
            .iter()
            .filter_map(|f| f.ident.as_ref())
            .collect(),
        visibilities: fields.named.iter().map(|f| &f.vis).collect(),
        types: fields.named.iter().map(|f| f.ty.clone()).collect(),
    };
    let read_types = query
        .types
        .iter()
        .map(|ty| syn::parse_quote!(<#ty as ::flux_ecs::QueryData>::ReadOnly));
    let read_query = Query {
        types: read_types.collect(),
        names: query.names.clone(),
        visibilities: query.visibilities.clone(),
        ..query
    };

    let field_names = &read_query.names;
    let types = &query.types;
    let name = &input.ident;
    let read_name = format_ident!("{name}ReadOnly");
    let implementation = query.implement(name, &read_name);
    let read_implementation = read_query.implement(&read_name, &read_name);
    let visibility = &input.vis;
    let read_doc = format!("[`{name}`] without write access.");
    Ok(quote! {
        #implementation

        // The struct only describes the query and is never made; without this
        // its fields would look unused.
        const _: () = {
            #[allow(dead_code, reason = "as above")]
            fn uses_fields(#name { #(#field_names,)* }: #name) {
                #(let _ = #field_names;)*
            }
        };

        #[doc = #read_doc]
        #visibility struct #read_name(());
        #read_implementation
        // SAFETY: made of the read-only versions of all fields.
        unsafe impl ::flux_ecs::ReadOnlyQueryData for #read_name {}
        // SAFETY: only applies if every field reads only. The lifetime is not
        // used; without it, bounds that do not hold would be errors.
        unsafe impl ::flux_ecs::ReadOnlyQueryData for #name
        where
            #(for<'never> #types: ::flux_ecs::ReadOnlyQueryData,)*
        {
        }
    })
}

struct Query<'a> {
    visibility: &'a Visibility,
    names: Vec<&'a Ident>,
    visibilities: Vec<&'a Visibility>,
    types: Vec<Type>,
}

impl Query<'_> {
    fn implement(&self, name: &Ident, read_name: &Ident) -> TokenStream {
        let Self {
            visibility,
            names,
            visibilities,
            types,
        } = self;
        let item = format_ident!("{name}Item");
        let item_doc = format!("What [`{name}`] fetches from an entity.");
        let fields = quote!((#(#types,)*));
        quote! {
            #[doc = #item_doc]
            #visibility struct #item<'w> {
                #(
                    #[allow(missing_docs, reason = "documented where the query is declared")]
                    #visibilities #names: <#types as ::flux_ecs::QueryData>::Item<'w>,
                )*
            }

            // SAFETY: everything is the tuple's.
            unsafe impl ::flux_ecs::__private::Term for #name {
                const SELECTS_ROWS: bool =
                    <#fields as ::flux_ecs::__private::Term>::SELECTS_ROWS;
                const SELECTS_BITS: bool =
                    <#fields as ::flux_ecs::__private::Term>::SELECTS_BITS;
                const SELECTS_BLOCKS: bool =
                    <#fields as ::flux_ecs::__private::Term>::SELECTS_BLOCKS;
                type State = <#fields as ::flux_ecs::__private::Term>::State;
                type Plan = <#fields as ::flux_ecs::__private::Term>::Plan;
                type Columns<'w> = <#fields as ::flux_ecs::__private::Term>::Columns<'w>;

                fn init(
                    structure: &mut ::flux_ecs::__private::Structure,
                    access: &mut ::flux_ecs::__private::QueryAccess,
                ) -> Self::State {
                    <#fields as ::flux_ecs::__private::Term>::init(structure, access)
                }

                fn plan(
                    state: &Self::State,
                    table: &::flux_ecs::__private::Table,
                ) -> ::core::option::Option<Self::Plan> {
                    <#fields as ::flux_ecs::__private::Term>::plan(state, table)
                }

                #[inline]
                unsafe fn bind<'w>(
                    state: &Self::State,
                    plan: Self::Plan,
                    view: ::flux_ecs::__private::TableView<'w>,
                ) -> Self::Columns<'w> {
                    // SAFETY: passed on from the caller.
                    unsafe { <#fields as ::flux_ecs::__private::Term>::bind(state, plan, view) }
                }

                #[inline]
                fn selects_block(columns: &Self::Columns<'_>, block: usize) -> bool {
                    <#fields as ::flux_ecs::__private::Term>::selects_block(columns, block)
                }

                #[inline]
                fn bits(columns: &Self::Columns<'_>, word: usize) -> u64 {
                    <#fields as ::flux_ecs::__private::Term>::bits(columns, word)
                }

                #[inline]
                unsafe fn selects(
                    columns: &Self::Columns<'_>,
                    row: ::flux_ecs::__private::Row,
                ) -> bool {
                    // SAFETY: passed on from the caller.
                    unsafe { <#fields as ::flux_ecs::__private::Term>::selects(columns, row) }
                }

                fn sets(
                    state: &Self::State,
                    out: &mut ::std::vec::Vec<::flux_ecs::__private::ComponentId>,
                ) {
                    <#fields as ::flux_ecs::__private::Term>::sets(state, out);
                }
            }

            // SAFETY: everything is the tuple's.
            unsafe impl ::flux_ecs::QueryData for #name {
                const SHAPE: &'static ::flux_ecs::__private::Shape =
                    <#fields as ::flux_ecs::QueryData>::SHAPE;
                type ReadOnly = #read_name;
                type Item<'w> = #item<'w>;

                #[inline]
                fn touch_row(columns: &Self::Columns<'_>, row: usize) {
                    <#fields as ::flux_ecs::QueryData>::touch_row(columns, row);
                }

                #[inline]
                fn touch_span(columns: &Self::Columns<'_>, rows: ::core::ops::Range<usize>) {
                    <#fields as ::flux_ecs::QueryData>::touch_span(columns, rows);
                }

                #[inline]
                unsafe fn item<'w>(
                    columns: &Self::Columns<'w>,
                    row: ::flux_ecs::__private::Row,
                ) -> Self::Item<'w> {
                    // SAFETY: passed on from the caller.
                    let (#(#names,)*) =
                        unsafe { <#fields as ::flux_ecs::QueryData>::item(columns, row) };
                    #item { #(#names,)* }
                }
            }
        }
    }
}
