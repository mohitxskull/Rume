//! Implementation of the `html!` markup macro.
//!
//! The grammar is intentionally small and explicit:
//!
//! ```text
//! markup      := node*
//! node        := element | string-literal | "{" expr "}"
//! element     := "<" name attribute* ( "/>" | ">" node* "</" name ">" )
//! attribute   := name ( "=" ( string-literal | "(" expr ")" | "{" expr "}" ) )?
//! name        := ident ( "-" ident )*
//! ```
//!
//! Tags are balanced and validated at compile time; the generated code is a
//! straight-line sequence of builder calls with no runtime registry.

use std::collections::BTreeSet;

use proc_macro::TokenStream;
use proc_macro2::{Span, TokenStream as TokenStream2};
use quote::quote;
use syn::ext::IdentExt;
use syn::parse::{Parse, ParseStream};
use syn::{Expr, Ident, LitStr, Path, Token, braced, parenthesized, parse_quote};

/// HTML void elements: they never take children or a closing tag.
const VOID_ELEMENTS: &[&str] = &[
    "area", "base", "br", "col", "embed", "hr", "img", "input", "link", "meta", "param", "source",
    "track", "wbr",
];

pub(crate) fn expand(input: TokenStream) -> TokenStream {
    match syn::parse::<HtmlInput>(input).and_then(HtmlInput::expand) {
        Ok(tokens) => tokens.into(),
        Err(err) => err.to_compile_error().into(),
    }
}

struct HtmlInput {
    crate_path: Path,
    nodes: Vec<Node>,
}

impl Parse for HtmlInput {
    fn parse(input: ParseStream) -> syn::Result<Self> {
        // Optional `crate = path;` prefix for callers that depend on
        // `rume-views` directly instead of through the `rume` facade.
        let crate_path = if input.peek(Token![crate]) && input.peek2(Token![=]) {
            input.parse::<Token![crate]>()?;
            input.parse::<Token![=]>()?;
            let path: Path = input.parse()?;
            input.parse::<Token![;]>()?;
            path
        } else {
            parse_quote!(::rume::views)
        };

        Ok(Self {
            crate_path,
            nodes: parse_nodes(input)?,
        })
    }
}

impl HtmlInput {
    fn expand(self) -> syn::Result<TokenStream2> {
        let crate_path = &self.crate_path;
        let out = Ident::new("__rume_views_html", Span::call_site());
        let mut body = TokenStream2::new();
        for node in &self.nodes {
            expand_node(node, &out, crate_path, &mut body);
        }

        Ok(quote! {
            {
                use #crate_path::__private::RenderContent as _;
                let mut #out = #crate_path::__private::HtmlBuilder::new();
                #body
                #out.finish()
            }
        })
    }
}

enum Node {
    Element(Element),
    Text(LitStr),
    Interpolation(Expr),
}

struct Element {
    tag: String,
    attrs: Vec<Attribute>,
    children: Vec<Node>,
    self_closing: bool,
}

struct Attribute {
    name: String,
    span: Span,
    value: Option<AttributeValue>,
}

enum AttributeValue {
    Literal(LitStr),
    Expression(Expr),
}

fn parse_nodes(input: ParseStream) -> syn::Result<Vec<Node>> {
    let mut nodes = Vec::new();
    while !input.is_empty() {
        if input.peek(Token![<]) && input.peek2(Token![/]) {
            return Err(input.error("unexpected closing tag"));
        }
        nodes.push(parse_node(input)?);
    }
    Ok(nodes)
}

fn parse_node(input: ParseStream) -> syn::Result<Node> {
    if input.peek(Token![<]) {
        Ok(Node::Element(parse_element(input)?))
    } else if input.peek(LitStr) {
        Ok(Node::Text(input.parse()?))
    } else if input.peek(syn::token::Brace) {
        let content;
        braced!(content in input);
        Ok(Node::Interpolation(content.parse()?))
    } else {
        Err(input.error("expected an element `<tag>`, a string literal, or `{ expression }`"))
    }
}

fn parse_element(input: ParseStream) -> syn::Result<Element> {
    input.parse::<Token![<]>()?;
    let (tag, tag_span) = parse_name(input)?;
    validate_tag_name(&tag, tag_span)?;

    let mut attrs = Vec::new();
    let mut seen = BTreeSet::new();
    let self_closing = loop {
        if input.peek(Token![>]) {
            input.parse::<Token![>]>()?;
            break false;
        }
        if input.peek(Token![/]) {
            input.parse::<Token![/]>()?;
            input.parse::<Token![>]>()?;
            break true;
        }
        if input.is_empty() {
            return Err(syn::Error::new(
                tag_span,
                format!("unclosed tag `<{tag}>`: expected `>`"),
            ));
        }

        let attr = parse_attribute(input)?;
        if !seen.insert(attr.name.clone()) {
            return Err(syn::Error::new(
                attr.span,
                format!("duplicate attribute `{}` on `<{tag}>`", attr.name),
            ));
        }
        attrs.push(attr);
    };

    let void = is_void(&tag);
    if self_closing && !void {
        return Err(syn::Error::new(
            tag_span,
            format!(
                "self-closing syntax is only supported for void elements; write `<{tag}></{tag}>`"
            ),
        ));
    }

    let children = if void || self_closing {
        Vec::new()
    } else {
        parse_children(input, &tag, tag_span)?
    };

    Ok(Element {
        tag,
        attrs,
        children,
        self_closing,
    })
}

fn parse_children(input: ParseStream, tag: &str, tag_span: Span) -> syn::Result<Vec<Node>> {
    let mut children = Vec::new();
    loop {
        if input.is_empty() {
            return Err(syn::Error::new(
                tag_span,
                format!("unclosed tag `<{tag}>`: missing `</{tag}>`"),
            ));
        }

        if input.peek(Token![<]) && input.peek2(Token![/]) {
            input.parse::<Token![<]>()?;
            input.parse::<Token![/]>()?;
            let (closing, closing_span) = parse_name(input)?;
            input.parse::<Token![>]>()?;

            if !closing.eq_ignore_ascii_case(tag) {
                return Err(syn::Error::new(
                    closing_span,
                    format!("mismatched closing tag `</{closing}>`; expected `</{tag}>`"),
                ));
            }
            return Ok(children);
        }

        children.push(parse_node(input)?);
    }
}

fn parse_attribute(input: ParseStream) -> syn::Result<Attribute> {
    let (name, span) = parse_name(input)?;
    validate_attribute_name(&name, span)?;

    if !input.peek(Token![=]) {
        return Ok(Attribute {
            name,
            span,
            value: None,
        });
    }
    input.parse::<Token![=]>()?;

    let value = if input.peek(LitStr) {
        AttributeValue::Literal(input.parse()?)
    } else if input.peek(syn::token::Paren) {
        let content;
        parenthesized!(content in input);
        AttributeValue::Expression(content.parse()?)
    } else if input.peek(syn::token::Brace) {
        let content;
        braced!(content in input);
        AttributeValue::Expression(content.parse()?)
    } else {
        return Err(input.error(
            "expected a string literal, `(expression)`, or `{ expression }` as the attribute value",
        ));
    };

    Ok(Attribute {
        name,
        span,
        value: Some(value),
    })
}

fn parse_name(input: ParseStream) -> syn::Result<(String, Span)> {
    let first: Ident = input.call(Ident::parse_any)?;
    let span = first.span();
    let mut name = first.unraw().to_string();

    while input.peek(Token![-]) {
        input.parse::<Token![-]>()?;
        let segment: Ident = input.call(Ident::parse_any)?;
        name.push('-');
        name.push_str(&segment.unraw().to_string());
    }

    Ok((name, span))
}

fn validate_tag_name(name: &str, span: Span) -> syn::Result<()> {
    let mut chars = name.chars();
    match chars.next() {
        Some(first) if first.is_ascii_alphabetic() => {}
        _ => {
            return Err(syn::Error::new(
                span,
                format!("invalid tag name `<{name}>`: must start with an ASCII letter"),
            ));
        }
    }
    if !chars.all(|c| c.is_ascii_alphanumeric() || c == '-') {
        return Err(syn::Error::new(
            span,
            format!("invalid tag name `<{name}>`: only ASCII letters, digits, and `-` are allowed"),
        ));
    }
    Ok(())
}

fn validate_attribute_name(name: &str, span: Span) -> syn::Result<()> {
    let mut chars = name.chars();
    match chars.next() {
        Some(first) if first.is_ascii_alphabetic() || first == '_' => {}
        _ => {
            return Err(syn::Error::new(
                span,
                format!("invalid attribute name `{name}`: must start with an ASCII letter or `_`"),
            ));
        }
    }
    if !chars.all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_') {
        return Err(syn::Error::new(
            span,
            format!(
                "invalid attribute name `{name}`: only ASCII letters, digits, `-`, and `_` are allowed"
            ),
        ));
    }
    Ok(())
}

fn is_void(tag: &str) -> bool {
    VOID_ELEMENTS
        .iter()
        .any(|void| tag.eq_ignore_ascii_case(void))
}

fn expand_node(node: &Node, out: &Ident, crate_path: &Path, body: &mut TokenStream2) {
    match node {
        Node::Element(element) => expand_element(element, out, crate_path, body),
        Node::Text(text) => {
            let value = text.value();
            body.extend(quote! { #out.text(#value); });
        }
        Node::Interpolation(expr) => body.extend(quote! {
            #out.html(#crate_path::__private::Content(&(#expr)).render_content());
        }),
    }
}

fn expand_element(element: &Element, out: &Ident, crate_path: &Path, body: &mut TokenStream2) {
    let tag = &element.tag;
    let open = format!("<{tag}");
    body.extend(quote! { #out.raw(#open); });

    for attr in &element.attrs {
        let name = &attr.name;
        match &attr.value {
            None => {
                let rendered = format!(" {name}");
                body.extend(quote! { #out.raw(#rendered); });
            }
            Some(AttributeValue::Literal(value)) => {
                let value = value.value();
                let prefix = format!(" {name}=\"");
                body.extend(quote! {
                    #out.raw(#prefix);
                    #out.attr(#value);
                    #out.raw("\"");
                });
            }
            Some(AttributeValue::Expression(expr)) => {
                let prefix = format!(" {name}=\"");
                body.extend(quote! {
                    #out.raw(#prefix);
                    #out.attr(&(#expr));
                    #out.raw("\"");
                });
            }
        }
    }

    if element.self_closing {
        body.extend(quote! { #out.raw(" />"); });
        return;
    }

    body.extend(quote! { #out.raw(">"); });
    if is_void(tag) {
        return;
    }

    for child in &element.children {
        expand_node(child, out, crate_path, body);
    }

    let close = format!("</{tag}>");
    body.extend(quote! { #out.raw(#close); });
}

#[cfg(test)]
mod tests {
    use super::HtmlInput;

    fn parse_error(input: &str) -> String {
        syn::parse_str::<HtmlInput>(input)
            .err()
            .expect("input must fail to parse")
            .to_string()
    }

    #[test]
    fn rejects_unclosed_tag() {
        assert!(parse_error("<div>").contains("unclosed tag `<div>`"));
    }

    #[test]
    fn rejects_mismatched_closing_tag() {
        let err = parse_error("<div><span></div>");
        assert!(err.contains("mismatched closing tag `</div>`"), "{err}");
        assert!(err.contains("expected `</span>`"), "{err}");
    }

    #[test]
    fn rejects_unexpected_closing_tag() {
        assert!(parse_error("</div>").contains("unexpected closing tag"));
    }

    #[test]
    fn rejects_self_closing_non_void_element() {
        assert!(parse_error("<div />").contains("self-closing syntax is only supported"));
    }

    #[test]
    fn rejects_duplicate_attributes() {
        assert!(parse_error(r#"<div class="a" class="b"></div>"#).contains("duplicate attribute"));
    }

    #[test]
    fn accepts_nested_void_and_custom_elements() {
        syn::parse_str::<HtmlInput>(
            r#"<my-widget data-id=(1) hidden><br><input type="text" /></my-widget>"#,
        )
        .expect("valid markup");
    }
}
