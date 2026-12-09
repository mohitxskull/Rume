//! Form primitives: buttons, inputs, labels, and fields.

use rume_views::{Html, html};

use crate::IntoContent;

/// The `type` of a [`Button`].
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum ButtonKind {
    /// `type="button"`.
    #[default]
    Button,
    /// `type="submit"`.
    Submit,
    /// `type="reset"`.
    Reset,
}

impl ButtonKind {
    fn as_str(self) -> &'static str {
        match self {
            Self::Button => "button",
            Self::Submit => "submit",
            Self::Reset => "reset",
        }
    }
}

/// An accessible, unstyled `<button>`.
#[derive(Clone, Debug, Default)]
pub struct Button {
    label: Html,
    kind: ButtonKind,
    name: Option<String>,
    value: Option<String>,
    disabled: bool,
    busy: bool,
    class: Option<String>,
}

impl Button {
    /// Creates a button with escaped text (or trusted [`Html`]).
    ///
    /// ```
    /// use rume_ui::{Button, ButtonKind};
    ///
    /// let html = Button::new("Save").kind(ButtonKind::Submit).render();
    /// assert_eq!(html.as_str(), "<button type=\"submit\">Save</button>");
    /// ```
    pub fn new(label: impl IntoContent) -> Self {
        Self {
            label: label.into_content(),
            ..Self::default()
        }
    }

    /// Sets the `type` attribute.
    pub fn kind(mut self, kind: ButtonKind) -> Self {
        self.kind = kind;
        self
    }

    /// Sets the form field name.
    pub fn name(mut self, name: impl Into<String>) -> Self {
        self.name = Some(name.into());
        self
    }

    /// Sets the form field value.
    pub fn value(mut self, value: impl Into<String>) -> Self {
        self.value = Some(value.into());
        self
    }

    /// Disables the button.
    pub fn disabled(mut self, disabled: bool) -> Self {
        self.disabled = disabled;
        self
    }

    /// Marks the button as busy for assistive technology.
    pub fn busy(mut self, busy: bool) -> Self {
        self.busy = busy;
        self
    }

    /// Adds a class hook.
    pub fn class(mut self, class: impl Into<String>) -> Self {
        self.class = Some(class.into());
        self
    }

    /// Renders the button.
    pub fn render(&self) -> Html {
        html! {
            crate = rume_views;
            <button
                type=(self.kind.as_str())
                @if (let Some(name) = self.name.as_deref()) { name=(name) }
                @if (let Some(value) = self.value.as_deref()) { value=(value) }
                @if (let Some(class) = self.class.as_deref()) { class=(class) }
                @if (self.disabled) { disabled }
                @if (self.busy) { aria-busy="true" }
            >{ &self.label }</button>
        }
    }
}

/// The `type` of an [`Input`].
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum InputKind {
    /// `type="text"`.
    #[default]
    Text,
    /// `type="email"`.
    Email,
    /// `type="password"`.
    Password,
    /// `type="search"`.
    Search,
    /// `type="tel"`.
    Tel,
    /// `type="url"`.
    Url,
    /// `type="number"`.
    Number,
    /// `type="date"`.
    Date,
    /// `type="checkbox"`.
    Checkbox,
    /// `type="radio"`.
    Radio,
    /// `type="hidden"`.
    Hidden,
}

impl InputKind {
    fn as_str(self) -> &'static str {
        match self {
            Self::Text => "text",
            Self::Email => "email",
            Self::Password => "password",
            Self::Search => "search",
            Self::Tel => "tel",
            Self::Url => "url",
            Self::Number => "number",
            Self::Date => "date",
            Self::Checkbox => "checkbox",
            Self::Radio => "radio",
            Self::Hidden => "hidden",
        }
    }
}

/// An accessible, unstyled `<input>`.
#[derive(Clone, Debug, Default)]
pub struct Input {
    id: Option<String>,
    name: String,
    kind: InputKind,
    value: Option<String>,
    placeholder: Option<String>,
    autocomplete: Option<String>,
    described_by: Option<String>,
    required: bool,
    invalid: bool,
    checked: Option<bool>,
    disabled: bool,
}

impl Input {
    /// Creates an input with the given form field name.
    pub fn new(name: impl Into<String>) -> Self {
        Self {
            name: name.into(),
            ..Self::default()
        }
    }

    /// Sets the element ID.
    pub fn id(mut self, id: impl Into<String>) -> Self {
        self.id = Some(id.into());
        self
    }

    /// Sets the input type.
    pub fn kind(mut self, kind: InputKind) -> Self {
        self.kind = kind;
        self
    }

    /// Sets the initial value.
    pub fn value(mut self, value: impl Into<String>) -> Self {
        self.value = Some(value.into());
        self
    }

    /// Sets the placeholder.
    pub fn placeholder(mut self, placeholder: impl Into<String>) -> Self {
        self.placeholder = Some(placeholder.into());
        self
    }

    /// Sets the `autocomplete` hint.
    pub fn autocomplete(mut self, autocomplete: impl Into<String>) -> Self {
        self.autocomplete = Some(autocomplete.into());
        self
    }

    /// Points assistive technology at describing element IDs.
    pub fn described_by(mut self, ids: impl Into<String>) -> Self {
        self.described_by = Some(ids.into());
        self
    }

    /// Marks the input as required.
    pub fn required(mut self, required: bool) -> Self {
        self.required = required;
        self
    }

    /// Sets the `checked` state for checkbox and radio inputs.
    pub fn checked(mut self, checked: bool) -> Self {
        self.checked = Some(checked);
        self
    }

    /// Marks the input as invalid (`aria-invalid="true"`).
    pub fn invalid(mut self, invalid: bool) -> Self {
        self.invalid = invalid;
        self
    }

    /// Disables the input.
    pub fn disabled(mut self, disabled: bool) -> Self {
        self.disabled = disabled;
        self
    }

    /// Renders the input.
    pub fn render(&self) -> Html {
        html! {
            crate = rume_views;
            <input
                type=(self.kind.as_str())
                name=(&self.name)
                @if (let Some(id) = self.id.as_deref()) { id=(id) }
                @if (let Some(value) = self.value.as_deref()) { value=(value) }
                @if (let Some(placeholder) = self.placeholder.as_deref()) { placeholder=(placeholder) }
                @if (let Some(autocomplete) = self.autocomplete.as_deref()) { autocomplete=(autocomplete) }
                @if (let Some(described_by) = self.described_by.as_deref()) { aria-describedby=(described_by) }
                @if (self.invalid) { aria-invalid="true" }
                @if (self.checked == Some(true)) { checked }
                @if (self.required) { required }
                @if (self.disabled) { disabled }
            />
        }
    }
}

/// An accessible, unstyled `<label>`.
#[derive(Clone, Debug, Default)]
pub struct Label {
    for_id: String,
    text: Html,
    class: Option<String>,
}

impl Label {
    /// Creates a label for `for_id`.
    pub fn new(for_id: impl Into<String>, text: impl IntoContent) -> Self {
        Self {
            for_id: for_id.into(),
            text: text.into_content(),
            class: None,
        }
    }

    /// Adds a class hook.
    pub fn class(mut self, class: impl Into<String>) -> Self {
        self.class = Some(class.into());
        self
    }

    /// Renders the label.
    pub fn render(&self) -> Html {
        html! {
            crate = rume_views;
            <label
                for=(&self.for_id)
                @if (let Some(class) = self.class.as_deref()) { class=(class) }
            >{ &self.text }</label>
        }
    }
}

/// A labelled form field with hint and error wiring.
///
/// The field owns its [`Input`] so `aria-describedby`, `aria-invalid`, and
/// `required` are always consistent with the rendered hint, error, and label.
#[derive(Clone, Debug)]
pub struct Field {
    id: String,
    label: Html,
    input: Input,
    hint: Option<String>,
    error: Option<String>,
    required: bool,
}

impl Field {
    /// Creates a field whose input is named after `id`.
    ///
    /// ```
    /// use rume_ui::{Field, InputKind};
    ///
    /// let html = Field::new("email", "Email")
    ///     .input(|input| input.kind(InputKind::Email))
    ///     .hint("We never share it.")
    ///     .render();
    /// assert!(html.as_str().contains("aria-describedby=\"email-hint\""));
    /// ```
    pub fn new(id: impl Into<String>, label: impl IntoContent) -> Self {
        let id = id.into();
        Self {
            input: Input::new(id.clone()),
            id,
            label: label.into_content(),
            hint: None,
            error: None,
            required: false,
        }
    }

    /// Configures the owned input.
    pub fn input(mut self, configure: impl FnOnce(Input) -> Input) -> Self {
        self.input = configure(self.input);
        self
    }

    /// Adds a hint, wired through `aria-describedby`.
    pub fn hint(mut self, hint: impl Into<String>) -> Self {
        self.hint = Some(hint.into());
        self
    }

    /// Adds an error, wired through `aria-describedby` and `aria-invalid`.
    pub fn error(mut self, error: impl Into<String>) -> Self {
        self.error = Some(error.into());
        self
    }

    /// Marks the field as required.
    pub fn required(mut self, required: bool) -> Self {
        self.required = required;
        self
    }

    /// Renders the label, input, hint, and error.
    pub fn render(&self) -> Html {
        let hint_id = format!("{}-hint", self.id);
        let error_id = format!("{}-error", self.id);
        let described_by = match (self.hint.is_some(), self.error.is_some()) {
            (true, true) => Some(format!("{hint_id} {error_id}")),
            (true, false) => Some(hint_id.clone()),
            (false, true) => Some(error_id.clone()),
            (false, false) => None,
        };
        // Why merge instead of overwrite: callers configure the inner input
        // through `Field::input`, and the field must not silently discard
        // required/invalid/id/described_by they set there.
        let mut input = self.input.clone();
        if input.id.is_none() {
            input.id = Some(self.id.clone());
        }
        input.required = self.required || input.required;
        input.invalid = self.error.is_some() || input.invalid;
        if let Some(described_by) = described_by {
            input.described_by = Some(match input.described_by.take() {
                Some(existing) => format!("{existing} {described_by}"),
                None => described_by,
            });
        }
        let input = input.render();
        let required = if self.required {
            html! { crate = rume_views; <span aria-hidden="true">" *"</span> }
        } else {
            Html::empty()
        };
        let hint = self
            .hint
            .as_ref()
            .map(|hint| html! { crate = rume_views; <p id=(hint_id) class="field-hint">{ hint }</p> })
            .unwrap_or_default();
        let error = self
            .error
            .as_ref()
            .map(|error| html! { crate = rume_views; <p id=(error_id) class="field-error" role="alert">{ error }</p> })
            .unwrap_or_default();

        html! {
            crate = rume_views;
            <div class="field">
                <label for=(self.id.as_str())>{ &self.label }{ required }</label>
                { input }
                { hint }
                { error }
            </div>
        }
    }
}

#[cfg(test)]
mod tests {
    use rume_views::Html;

    use super::{Button, ButtonKind, Field, Input, InputKind, Label};

    #[test]
    fn button_escapes_text_and_sets_kind() {
        let button = Button::new("<script>")
            .kind(ButtonKind::Submit)
            .disabled(true)
            .busy(true)
            .render();
        assert_eq!(
            button.as_str(),
            "<button type=\"submit\" disabled aria-busy=\"true\">&lt;script&gt;</button>"
        );
    }

    #[test]
    fn button_trusts_html_content() {
        let button = Button::new(Html::raw("<strong>Save</strong>")).render();
        assert_eq!(
            button.as_str(),
            "<button type=\"button\"><strong>Save</strong></button>"
        );
    }

    #[test]
    fn input_renders_aria_state() {
        let input = Input::new("email")
            .id("email")
            .kind(InputKind::Email)
            .required(true)
            .invalid(true)
            .described_by("email-hint")
            .render();
        assert_eq!(
            input.as_str(),
            "<input type=\"email\" name=\"email\" id=\"email\" aria-describedby=\"email-hint\" aria-invalid=\"true\" required />"
        );
    }

    #[test]
    fn field_wires_hint_and_error_ids() {
        let field = Field::new("email", "Email")
            .input(|input| input.kind(InputKind::Email))
            .required(true)
            .hint("We never share it.")
            .error("Enter a valid address.")
            .render();
        let html = field.as_str();
        assert!(
            html.contains("<label for=\"email\">Email<span aria-hidden=\"true\"> *</span></label>")
        );
        assert!(html.contains("aria-describedby=\"email-hint email-error\""));
        assert!(html.contains("aria-invalid=\"true\""));
        assert!(html.contains("<p id=\"email-hint\" class=\"field-hint\">We never share it.</p>"));
        assert!(html.contains(
            "<p id=\"email-error\" class=\"field-error\" role=\"alert\">Enter a valid address.</p>"
        ));
    }

    #[test]
    fn label_escapes_and_targets() {
        let label = Label::new("name", "<Name>").render();
        assert_eq!(label.as_str(), "<label for=\"name\">&lt;Name&gt;</label>");
    }

    #[test]
    fn input_kind_matrix_maps_every_variant_to_an_html_type() {
        let cases = [
            (InputKind::Text, "text"),
            (InputKind::Email, "email"),
            (InputKind::Password, "password"),
            (InputKind::Search, "search"),
            (InputKind::Tel, "tel"),
            (InputKind::Url, "url"),
            (InputKind::Number, "number"),
            (InputKind::Date, "date"),
            (InputKind::Checkbox, "checkbox"),
            (InputKind::Radio, "radio"),
            (InputKind::Hidden, "hidden"),
        ];
        for (kind, expected) in cases {
            assert_eq!(kind.as_str(), expected, "wrong type for {kind:?}");
        }
    }

    #[test]
    fn button_kind_matrix_maps_every_variant_to_an_html_type() {
        for (kind, expected) in [
            (ButtonKind::Button, "button"),
            (ButtonKind::Submit, "submit"),
            (ButtonKind::Reset, "reset"),
        ] {
            assert_eq!(kind.as_str(), expected);
        }
    }

    #[test]
    fn input_renders_optional_attributes_only_when_set() {
        assert_eq!(
            Input::new("q").render().as_str(),
            "<input type=\"text\" name=\"q\" />"
        );
        assert_eq!(
            Input::new("q")
                .value("v")
                .placeholder("p")
                .autocomplete("off")
                .disabled(true)
                .render()
                .as_str(),
            "<input type=\"text\" name=\"q\" value=\"v\" placeholder=\"p\" autocomplete=\"off\" disabled />"
        );
    }

    #[test]
    fn field_without_hint_or_error_omits_describedby_and_required_marker() {
        let field = Field::new("name", "Name").render();
        let html = field.as_str();
        assert!(html.contains("<label for=\"name\">Name</label>"));
        assert!(!html.contains("aria-describedby"));
        assert!(!html.contains("aria-invalid"));
        assert!(!html.contains("aria-hidden"));
    }

    #[test]
    fn field_wires_hint_only_and_error_only_describedby() {
        let hint = Field::new("a", "A").hint("h").render();
        assert!(hint.as_str().contains("aria-describedby=\"a-hint\""));
        assert!(!hint.as_str().contains("aria-invalid"));

        let error = Field::new("b", "B").error("e").render();
        assert!(error.as_str().contains("aria-describedby=\"b-error\""));
        assert!(error.as_str().contains("aria-invalid=\"true\""));
    }

    #[test]
    fn field_preserves_configuration_set_on_the_inner_input() {
        let field = Field::new("email", "Email")
            .input(|input| {
                input
                    .id("custom-id")
                    .required(true)
                    .invalid(true)
                    .described_by("extra-help")
            })
            .hint("We never share it.");
        let rendered = field.render();
        let html = rendered.as_str();
        assert!(html.contains("id=\"custom-id\""), "{html}");
        assert!(html.contains("required"), "{html}");
        assert!(html.contains("aria-invalid=\"true\""), "{html}");
        assert!(
            html.contains("aria-describedby=\"extra-help email-hint\""),
            "{html}"
        );
    }

    #[test]
    fn checkbox_and_radio_inputs_render_checked() {
        let checked = Input::new("remember")
            .kind(InputKind::Checkbox)
            .checked(true)
            .render();
        assert!(checked.as_str().contains("checked"), "{checked}");
        let unchecked = Input::new("remember")
            .kind(InputKind::Checkbox)
            .checked(false)
            .render();
        assert!(!unchecked.as_str().contains("checked"), "{unchecked}");
    }
}
