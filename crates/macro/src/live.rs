//! Implementation of the `#[live]` attribute macro.
//!
//! ```text
//! #[live(room = "orders", target = "orders", crate = rume_views)]
//! async fn order_table(ctx: ViewContext) -> Html { ... }
//! ```
//!
//! expands to a function returning a [`LiveFragment`] whose render closure
//! clones the `ViewContext` and awaits the original body. `room` is required;
//! `target` defaults to the function name; `crate` defaults to `::rume::views`.
//!
//! [`LiveFragment`]: rume_views::LiveFragment

use proc_macro2::{Span, TokenStream as TokenStream2};
use quote::quote;
use syn::ext::IdentExt;
use syn::parse::{Parse, ParseStream};
use syn::{FnArg, Ident, ItemFn, LitStr, Pat, Path, ReturnType, Token, Type, parse_quote};

struct LiveArgs {
    crate_path: Path,
    room: LitStr,
    target: Option<LitStr>,
}

impl Parse for LiveArgs {
    fn parse(input: ParseStream) -> syn::Result<Self> {
        let mut crate_path = None;
        let mut room = None;
        let mut target = None;

        while !input.is_empty() {
            let key = Ident::parse_any(input)?;
            input.parse::<Token![=]>()?;
            match key.to_string().as_str() {
                "crate" => crate_path = Some(input.parse()?),
                "room" => room = Some(input.parse()?),
                "target" => target = Some(input.parse()?),
                other => {
                    return Err(syn::Error::new(
                        key.span(),
                        format!(
                            "unknown `#[live]` option `{other}`; expected `room`, `target`, or `crate`"
                        ),
                    ));
                }
            }
            if input.peek(Token![,]) {
                input.parse::<Token![,]>()?;
            }
        }

        let room = room.ok_or_else(|| {
            syn::Error::new(Span::call_site(), "`#[live]` requires `room = \"...\"`")
        })?;

        Ok(Self {
            crate_path: crate_path.unwrap_or_else(|| parse_quote!(::rume::views)),
            room,
            target,
        })
    }
}

pub(crate) fn expand(args: TokenStream2, item: TokenStream2) -> syn::Result<TokenStream2> {
    let args: LiveArgs = syn::parse2(args)?;
    let function: ItemFn = syn::parse2(item)?;
    expand_function(args, function)
}

fn expand_function(args: LiveArgs, function: ItemFn) -> syn::Result<TokenStream2> {
    let LiveArgs {
        crate_path,
        room,
        target,
    } = args;

    if function.sig.asyncness.is_none() {
        return Err(syn::Error::new_spanned(
            function.sig.fn_token,
            "`#[live]` functions must be `async`",
        ));
    }
    if !function.sig.generics.params.is_empty() {
        return Err(syn::Error::new_spanned(
            &function.sig.generics,
            "`#[live]` functions cannot be generic",
        ));
    }

    let mut inputs = function.sig.inputs.iter();
    let Some(FnArg::Typed(argument)) = inputs.next() else {
        return Err(syn::Error::new_spanned(
            &function.sig,
            "`#[live]` functions must take exactly one `ViewContext` argument",
        ));
    };
    if inputs.next().is_some() {
        return Err(syn::Error::new_spanned(
            &function.sig,
            "`#[live]` functions must take exactly one `ViewContext` argument",
        ));
    }
    let Pat::Ident(pattern) = argument.pat.as_ref() else {
        return Err(syn::Error::new_spanned(
            &argument.pat,
            "`#[live]` argument must be a plain identifier binding",
        ));
    };
    let context = &pattern.ident;

    let fallible = matches!(
        &function.sig.output,
        ReturnType::Type(_, ty) if returns_result(ty)
    );
    match &function.sig.output {
        ReturnType::Default => {
            return Err(syn::Error::new_spanned(
                &function.sig,
                "`#[live]` functions must return `Html` or `Result<Html, ViewError>`",
            ));
        }
        ReturnType::Type(_, ty) if !returns_html(ty) && !returns_result(ty) => {
            return Err(syn::Error::new_spanned(
                ty,
                "`#[live]` functions must return `Html` or `Result<Html, ViewError>`",
            ));
        }
        ReturnType::Type(..) => {}
    }

    validate_identifier(&room, "room")?;
    // Why: `r#box`.to_string() is "r#box", which is not a valid live target;
    // `unraw()` gives the underlying name "box".
    let target = target
        .unwrap_or_else(|| LitStr::new(&function.sig.ident.unraw().to_string(), Span::call_site()));
    validate_identifier(&target, "target")?;

    let attrs = &function.attrs;
    let vis = &function.vis;
    let name = &function.sig.ident;
    let argument = &argument.ty;
    let block = &function.block;
    let constructor = if fallible {
        quote!(try_new)
    } else {
        quote!(new)
    };

    Ok(quote! {
        #(#attrs)*
        #vis fn #name(#context: #argument) -> #crate_path::LiveFragment {
            #crate_path::LiveFragment::#constructor(#target, #room, move || {
                let #context = ::core::clone::Clone::clone(&#context);
                async move #block
            })
        }
    })
}

fn returns_html(ty: &Type) -> bool {
    matches!(
        ty,
        Type::Path(path) if path.path.segments.last().is_some_and(|segment| segment.ident == "Html")
    )
}

fn returns_result(ty: &Type) -> bool {
    matches!(
        ty,
        Type::Path(path) if path.path.segments.last().is_some_and(|segment| segment.ident == "Result")
    )
}

fn validate_identifier(value: &LitStr, kind: &str) -> syn::Result<()> {
    let text = value.value();
    if text.is_empty() {
        return Err(syn::Error::new(
            value.span(),
            format!("`#[live]` {kind} must not be empty"),
        ));
    }
    if !text
        .chars()
        .all(|c| c.is_ascii_alphanumeric() || matches!(c, '_' | '-'))
    {
        return Err(syn::Error::new(
            value.span(),
            format!(
                "`#[live]` {kind} `{text}` may only contain ASCII letters, digits, `_`, and `-`"
            ),
        ));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use proc_macro2::TokenStream;
    use quote::quote;

    use super::expand;

    fn expand_ok(args: TokenStream, item: TokenStream) -> String {
        expand(args, item)
            .expect("expansion must succeed")
            .to_string()
    }

    fn expand_err(args: TokenStream, item: TokenStream) -> String {
        expand(args, item)
            .expect_err("expansion must fail")
            .to_string()
    }

    #[test]
    fn raw_identifier_function_uses_its_unraw_target() {
        let out = expand_ok(
            quote!(room = "orders"),
            quote! {
                async fn r#box(ctx: rume_views::ViewContext) -> rume_views::Html {
                    rume_views::html! { <div></div> }
                }
            },
        );
        assert!(out.contains("\"box\""), "{out}");
        assert!(!out.contains("r#box\""), "{out}");
    }

    #[test]
    fn expands_async_function_into_live_fragment() {
        let out = expand_ok(
            quote!(room = "orders"),
            quote! {
                /// Orders table.
                async fn order_table(ctx: rume_views::ViewContext) -> rume_views::Html {
                    rume_views::Html::empty()
                }
            },
        );

        assert!(out.contains("LiveFragment :: new"), "{out}");
        assert!(out.contains("\"order_table\""), "{out}");
        assert!(out.contains("\"orders\""), "{out}");
        assert!(out.contains("fn order_table"), "{out}");
        assert!(out.contains("Clone :: clone"), "{out}");
        assert!(out.contains("Orders table"), "{out}");
    }

    #[test]
    fn uses_try_new_for_result_return_and_explicit_target() {
        let out = expand_ok(
            quote!(room = "orders", target = "orders-table", crate = rume_views),
            quote! {
                async fn order_table(ctx: rume_views::ViewContext)
                    -> Result<rume_views::Html, rume_views::ViewError>
                {
                    Ok(rume_views::Html::empty())
                }
            },
        );

        assert!(out.contains("LiveFragment :: try_new"), "{out}");
        assert!(out.contains("\"orders-table\""), "{out}");
        assert!(out.contains("rume_views :: LiveFragment"), "{out}");
    }

    #[test]
    fn rejects_missing_room() {
        let err = expand_err(
            quote!(),
            quote!(
                async fn f(ctx: Ctx) -> Html {
                    Html::empty()
                }
            ),
        );
        assert!(err.contains("requires `room"), "{err}");
    }

    #[test]
    fn rejects_non_async_function() {
        let err = expand_err(
            quote!(room = "orders"),
            quote!(
                fn f(ctx: Ctx) -> Html {
                    Html::empty()
                }
            ),
        );
        assert!(err.contains("must be `async`"), "{err}");
    }

    #[test]
    fn rejects_multiple_arguments() {
        let err = expand_err(
            quote!(room = "orders"),
            quote!(
                async fn f(ctx: Ctx, other: usize) -> Html {
                    Html::empty()
                }
            ),
        );
        assert!(err.contains("exactly one"), "{err}");
    }

    #[test]
    fn rejects_unknown_return_type() {
        let err = expand_err(
            quote!(room = "orders"),
            quote!(
                async fn f(ctx: Ctx) -> String {
                    String::new()
                }
            ),
        );
        assert!(err.contains("must return `Html`"), "{err}");
    }

    #[test]
    fn rejects_invalid_target_characters() {
        let err = expand_err(
            quote!(room = "orders", target = "orders table"),
            quote!(
                async fn f(ctx: Ctx) -> Html {
                    Html::empty()
                }
            ),
        );
        assert!(err.contains("may only contain"), "{err}");
    }

    #[test]
    fn rejects_unknown_option() {
        let err = expand_err(
            quote!(room = "orders", tenant = "acme"),
            quote!(
                async fn f(ctx: Ctx) -> Html {
                    Html::empty()
                }
            ),
        );
        assert!(err.contains("unknown `#[live]` option"), "{err}");
    }
}
