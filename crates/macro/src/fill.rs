//! Implementation of `#[derive(Fill)]`.
//!
//! `Fill` turns a request/input struct into a method on a model's generated
//! insert builder:
//!
//! ```ignore
//! #[derive(Fill)]
//! #[fills(Post, crate = rume::model)]
//! struct NewPost {
//!     title: String,
//!     body: String,
//!     #[fill(skip)]
//!     tags: Vec<String>,
//! }
//!
//! // generated:
//! impl PostCreate {
//!     pub fn fill(self, input: NewPost) -> Self { /* title, body */ }
//! }
//! impl rume::model::FillFrom<NewPost> for PostCreate { /* delegates to fill */ }
//! ```
//!
//! By default a field calls the builder's typed setter of the same name. Use
//! `#[fill(column = "is_admin")]` to set by column name (validated at execution)
//! and `#[fill(skip)]` to leave a field out. The input struct must be in the
//! same module as the model so the generated builder type resolves.

use proc_macro::TokenStream;
use proc_macro2::{Span, TokenStream as TokenStream2};
use quote::{format_ident, quote};
use syn::parse::ParseStream;
use syn::{Attribute, Data, DeriveInput, Fields, LitStr, Path, Token};

pub(crate) fn expand(input: TokenStream) -> TokenStream {
    match syn::parse::<DeriveInput>(input).and_then(expand_derive) {
        Ok(tokens) => tokens.into(),
        Err(err) => err.to_compile_error().into(),
    }
}

#[derive(Default)]
struct FieldAttrs {
    skip: bool,
    column: Option<String>,
}

fn expand_derive(input: DeriveInput) -> syn::Result<TokenStream2> {
    if !input.generics.params.is_empty() {
        return Err(syn::Error::new_spanned(
            &input.generics,
            "Fill cannot be derived for generic structs yet",
        ));
    }

    let target = parse_target(&input.attrs)?;
    let target_path = &target.path;
    let target_ident = target_path
        .segments
        .last()
        .map(|segment| segment.ident.clone())
        .ok_or_else(|| syn::Error::new_spanned(target_path, "invalid #[fills(...)] path"))?;
    let builder_ident = format_ident!("{target_ident}Create");
    // Why: keep the module prefix (`models::Post` -> `models::PostCreate`);
    // dropping it makes the derive unusable outside the model's own module.
    let builder_path = if target_path.segments.len() > 1 {
        let mut prefix_path = target_path.clone();
        prefix_path.segments = prefix_path
            .segments
            .into_iter()
            .take(target_path.segments.len() - 1)
            .collect();
        quote! { #prefix_path::#builder_ident }
    } else {
        quote! { #builder_ident }
    };
    let crate_path = &target.crate_path;
    let input_ident = &input.ident;

    let fields = match &input.data {
        Data::Struct(data) => match &data.fields {
            Fields::Named(fields) => &fields.named,
            Fields::Unit | Fields::Unnamed(_) => {
                return Err(syn::Error::new_spanned(
                    &input,
                    "Fill can only be derived for structs with named fields",
                ));
            }
        },
        Data::Enum(data) => {
            return Err(syn::Error::new(
                data.enum_token.span,
                "Fill cannot be derived for enums",
            ));
        }
        Data::Union(data) => {
            return Err(syn::Error::new(
                data.union_token.span,
                "Fill cannot be derived for unions",
            ));
        }
    };

    let mut statements = Vec::new();
    for field in fields {
        let Some(ident) = &field.ident else {
            continue;
        };
        let attrs = parse_field_attrs(&field.attrs)?;
        if attrs.skip {
            continue;
        }
        statements.push(match attrs.column {
            Some(column) => quote! {
                builder = builder.set_column(#column, input.#ident);
            },
            None => quote! {
                builder = builder.#ident(input.#ident);
            },
        });
    }

    Ok(quote! {
        impl #builder_path {
            /// Fills this insert builder from [`#input_ident`].
            pub fn fill(self, input: #input_ident) -> Self {
                let mut builder = self;
                #(#statements)*
                builder
            }
        }

        impl #crate_path::FillFrom<#input_ident> for #builder_path {
            fn fill_from(self, input: #input_ident) -> Self {
                self.fill(input)
            }
        }
    })
}

struct FillsTarget {
    path: Path,
    /// Root of the crate defining [`FillFrom`] (default `::rume::model`).
    crate_path: Path,
}

fn parse_target(attrs: &[Attribute]) -> syn::Result<FillsTarget> {
    for attr in attrs {
        if attr.path().is_ident("fills") {
            return attr.parse_args_with(|input: ParseStream| {
                let path: Path = input.parse()?;
                let mut crate_path: Path = syn::parse_quote!(::rume::model);
                if !input.is_empty() {
                    let _comma: Token![,] = input.parse()?;
                    // `crate` is a keyword, so `Ident` alone cannot parse it.
                    let keyword: syn::Ident = input.call(syn::ext::IdentExt::parse_any)?;
                    if keyword != "crate" {
                        return Err(syn::Error::new(
                            keyword.span(),
                            "expected `crate = <path>` after the model path",
                        ));
                    }
                    let _eq: Token![=] = input.parse()?;
                    crate_path = input.parse()?;
                }
                Ok(FillsTarget { path, crate_path })
            });
        }
    }
    Err(syn::Error::new(
        Span::call_site(),
        "Fill requires a struct-level #[fills(Model)] attribute",
    ))
}

fn parse_field_attrs(attrs: &[Attribute]) -> syn::Result<FieldAttrs> {
    let mut out = FieldAttrs::default();
    for attr in attrs {
        if !attr.path().is_ident("fill") {
            continue;
        }
        attr.parse_nested_meta(|meta| {
            if meta.path.is_ident("skip") {
                out.skip = true;
                Ok(())
            } else if meta.path.is_ident("column") {
                let lit: LitStr = meta.value()?.parse()?;
                out.column = Some(lit.value());
                Ok(())
            } else {
                Err(meta
                    .error("unknown #[fill(...)] option; expected `skip` or `column = \"...\"`"))
            }
        })?;
    }
    Ok(out)
}
