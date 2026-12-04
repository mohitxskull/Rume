//! Integration tests for the `html!` expansion against the real runtime.

use rume_views::{Html, ViewContext, html};

#[test]
fn renders_nested_tags_attributes_and_literals() {
    let post_id = 42;
    let rendered = html! {
        crate = rume_views;
        <article class="card" data-id=(post_id) hidden>
            <h2>"Hello"</h2>
            <p>"Body"</p>
        </article>
    };

    assert_eq!(
        rendered.as_str(),
        "<article class=\"card\" data-id=\"42\" hidden><h2>Hello</h2><p>Body</p></article>"
    );
}

#[test]
fn escapes_text_and_attribute_interpolation() {
    let payload = r#"<script>alert("x") & 'y'</script>"#;
    let rendered = html! {
        crate = rume_views;
        <p title=(payload)>{ payload }</p>
    };

    let escaped = "&lt;script&gt;alert(&quot;x&quot;) &amp; &#x27;y&#x27;&lt;/script&gt;";
    assert_eq!(
        rendered.as_str(),
        format!("<p title=\"{escaped}\">{escaped}</p>")
    );
}

#[test]
fn escapes_literal_text() {
    let rendered = html! {
        crate = rume_views;
        <p>"a < b & c"</p>
    };

    assert_eq!(rendered.as_str(), "<p>a &lt; b &amp; c</p>");
}

#[test]
fn html_interpolation_is_not_double_escaped() {
    let trusted = Html::raw("<strong>bold</strong>");
    let rendered = html! {
        crate = rume_views;
        <div>{ trusted.clone() } { &trusted }</div>
    };

    assert_eq!(
        rendered.as_str(),
        "<div><strong>bold</strong><strong>bold</strong></div>"
    );
}

#[test]
fn renders_void_elements() {
    let rendered = html! {
        crate = rume_views;
        <div><br><hr /><input type="text" disabled /></div>
    };

    assert_eq!(
        rendered.as_str(),
        "<div><br><hr /><input type=\"text\" disabled /></div>"
    );
}

#[test]
fn supports_custom_elements_and_braced_attribute_expressions() {
    let name = String::from("value");
    let rendered = html! {
        crate = rume_views;
        <my-widget data-name={ name } data-count-hint=(1 + 1)></my-widget>
    };

    assert_eq!(
        rendered.as_str(),
        "<my-widget data-name=\"value\" data-count-hint=\"2\"></my-widget>"
    );
}

#[test]
fn components_are_plain_functions_over_the_context() {
    fn tenant_badge(ctx: &ViewContext) -> Html {
        html! {
            crate = rume_views;
            <span class="tenant" data-tenant=(ctx.tenant().unwrap_or("none"))>
                { ctx.subject().unwrap_or("anonymous") }
            </span>
        }
    }

    let ctx = ViewContext::new()
        .with_tenant("acme")
        .with_subject("user-42");

    assert_eq!(
        tenant_badge(&ctx).as_str(),
        "<span class=\"tenant\" data-tenant=\"acme\">user-42</span>"
    );
}

#[test]
fn empty_markup_renders_empty_html() {
    let rendered = html! { crate = rume_views; };
    assert!(rendered.is_empty());
}

#[test]
fn renders_conditional_attributes() {
    let enabled = true;
    let rendered = html! {
        crate = rume_views;
        <button
            type="button"
            @if (enabled) { aria-pressed="true" }
            @else { disabled }
        >"Toggle"</button>
    };
    assert_eq!(
        rendered.as_str(),
        "<button type=\"button\" aria-pressed=\"true\">Toggle</button>"
    );

    let enabled = false;
    let rendered = html! {
        crate = rume_views;
        <button
            type="button"
            @if (enabled) { aria-pressed="true" }
            @else { disabled }
        >"Toggle"</button>
    };
    assert_eq!(
        rendered.as_str(),
        "<button type=\"button\" disabled>Toggle</button>"
    );
}
