//! Implementation of the `html!` markup macro.
//!
//! The grammar is intentionally small and explicit:
//!
//! ```text
//! markup      := node*
//! node        := element | string-literal | "{" expr "}"
//! element     := "<" name attribute* ( "/>" | ">" node* "</" name ">" )
//! attribute   := name ( "=" ( string-literal | "(" expr ")" | "{" expr "}" ) )?
//!              | "@if" "(" expr ")" "{" attribute* "}" ( "@else" "{" attribute* "}" )?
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
        // Why: mixed-site hygiene keeps the internal binding from colliding with
        // a user identifier of the same name inside the html! block.
        let out = Ident::new("__rume_views_html", Span::mixed_site());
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
    span: Span,
    kind: AttributeKind,
}

enum AttributeKind {
    Plain {
        name: String,
        value: Option<AttributeValue>,
    },
    Conditional {
        condition: Expr,
        then_attrs: Vec<Attribute>,
        else_attrs: Vec<Attribute>,
    },
}

impl Attribute {
    /// The name of an unconditional attribute, for duplicate detection.
    fn plain_name(&self) -> Option<&str> {
        match &self.kind {
            AttributeKind::Plain { name, .. } => Some(name),
            AttributeKind::Conditional { .. } => None,
        }
    }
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
        if let Some(name) = attr.plain_name()
            // Why: HTML attribute names are ASCII case-insensitive.
            && !seen.insert(name.to_ascii_lowercase())
        {
            return Err(syn::Error::new(
                attr.span,
                format!("duplicate attribute `{name}` on `<{tag}>`"),
            ));
        }
        attrs.push(attr);
    };

    let void = is_void(&tag);
    if self_closing && !void && !allows_self_closing_svg(&tag) {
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

        let node = parse_node(input)?;
        if matches!(tag.to_ascii_lowercase().as_str(), "script" | "style")
            && matches!(node, Node::Interpolation(_))
        {
            return Err(syn::Error::new(
                tag_span,
                format!(
                    "dynamic interpolation inside <{tag}> is not allowed; use an external asset or a JSON data attribute"
                ),
            ));
        }
        children.push(node);
    }
}

fn parse_attribute(input: ParseStream) -> syn::Result<Attribute> {
    if input.peek(Token![@]) {
        return parse_conditional_attribute(input);
    }

    let (name, span) = parse_name(input)?;
    validate_attribute_name(&name, span)?;

    if !input.peek(Token![=]) {
        return Ok(Attribute {
            span,
            kind: AttributeKind::Plain { name, value: None },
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
        span,
        kind: AttributeKind::Plain {
            name,
            value: Some(value),
        },
    })
}

fn parse_conditional_attribute(input: ParseStream) -> syn::Result<Attribute> {
    let at: Token![@] = input.parse()?;
    let keyword: Ident = input.call(Ident::parse_any)?;
    if keyword != "if" {
        return Err(syn::Error::new(
            keyword.span(),
            "expected `@if (condition) { attributes }`",
        ));
    }
    let condition;
    parenthesized!(condition in input);
    let condition: Expr = condition.parse()?;
    let then_attrs = parse_attribute_group(input)?;
    let else_attrs = if peek_else(input) {
        input.parse::<Token![@]>()?;
        input.call(Ident::parse_any)?;
        parse_attribute_group(input)?
    } else {
        Vec::new()
    };
    Ok(Attribute {
        span: at.span,
        kind: AttributeKind::Conditional {
            condition,
            then_attrs,
            else_attrs,
        },
    })
}

fn peek_else(input: ParseStream) -> bool {
    if !input.peek(Token![@]) {
        return false;
    }
    let fork = input.fork();
    fork.parse::<Token![@]>()
        .and_then(|_| fork.call(Ident::parse_any))
        .is_ok_and(|ident| ident == "else")
}

fn parse_attribute_group(input: ParseStream) -> syn::Result<Vec<Attribute>> {
    let content;
    braced!(content in input);
    let mut attrs = Vec::new();
    let mut seen = BTreeSet::new();
    while !content.is_empty() {
        let attr = parse_attribute(&content)?;
        if let Some(name) = attr.plain_name()
            && !seen.insert(name.to_ascii_lowercase())
        {
            return Err(syn::Error::new(
                attr.span,
                format!("duplicate attribute `{name}`"),
            ));
        }
        attrs.push(attr);
    }
    Ok(attrs)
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
    // Why: inline event handlers execute attacker-controlled JavaScript when
    // any interpolated value reaches them; Rume views must use external assets
    // or declarative attributes instead.
    if name.len() > 2 && name.as_bytes()[..2].eq_ignore_ascii_case(b"on") {
        return Err(syn::Error::new(
            span,
            format!("inline event handler attribute `{name}` is not allowed in html!"),
        ));
    }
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

/// SVG elements commonly written self-closing (`<path d=".."/>`).
///
/// Unlike HTML void elements they may also have children, so this only
/// permits the self-closing form; it never forces it.
const SVG_SELF_CLOSING_ELEMENTS: [&str; 10] = [
    "path", "circle", "rect", "line", "polygon", "polyline", "ellipse", "use", "stop", "g",
];

fn allows_self_closing_svg(tag: &str) -> bool {
    SVG_SELF_CLOSING_ELEMENTS
        .iter()
        .any(|element| tag.eq_ignore_ascii_case(element))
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
        expand_attribute(attr, out, body);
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

fn expand_attribute(attr: &Attribute, out: &Ident, body: &mut TokenStream2) {
    match &attr.kind {
        AttributeKind::Plain { name, value } => match value {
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
                if matches!(
                    name.to_ascii_lowercase().as_str(),
                    "href" | "action" | "src" | "formaction"
                ) {
                    body.extend(quote! { #out.url_attr(#name, &(#expr)); });
                } else {
                    let prefix = format!(" {name}=\"");
                    body.extend(quote! {
                        #out.raw(#prefix);
                        #out.attr(&(#expr));
                        #out.raw("\"");
                    });
                }
            }
        },
        AttributeKind::Conditional {
            condition,
            then_attrs,
            else_attrs,
        } => {
            let mut then_body = TokenStream2::new();
            for attr in then_attrs {
                expand_attribute(attr, out, &mut then_body);
            }
            let mut else_body = TokenStream2::new();
            for attr in else_attrs {
                expand_attribute(attr, out, &mut else_body);
            }
            body.extend(quote! {
                if #condition {
                    #then_body
                } else {
                    #else_body
                }
            });
        }
    }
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
        // Attribute names are ASCII case-insensitive.
        assert!(parse_error(r#"<div Class="a" class="b"></div>"#).contains("duplicate attribute"));
    }

    #[test]
    fn accepts_self_closing_svg_elements() {
        syn::parse_str::<HtmlInput>(r#"<svg><path d="M0 0" /><circle cx="1" /></svg>"#)
            .expect("SVG elements may self-close");
        // Non-SVG, non-void elements still require a closing tag.
        assert!(parse_error("<g2 />").contains("self-closing"));
    }

    #[test]
    fn accepts_conditional_attributes() {
        syn::parse_str::<HtmlInput>(
            r#"<button @if (disabled) { disabled aria-disabled="true" } @else { type="button" }>"Go"</button>"#,
        )
        .expect("conditional attributes");
        syn::parse_str::<HtmlInput>(r#"<input @if (let Some(name) = name) { name=(name) } />"#)
            .expect("let-conditional attributes");
    }

    #[test]
    fn rejects_unknown_attribute_directive() {
        assert!(parse_error(r#"<div @for (x) { id="a" }></div>"#).contains("@if"));
    }

    #[test]
    fn accepts_nested_void_and_custom_elements() {
        syn::parse_str::<HtmlInput>(
            r#"<my-widget data-id=(1) hidden><br><input type="text" /></my-widget>"#,
        )
        .expect("valid markup");
    }
}
