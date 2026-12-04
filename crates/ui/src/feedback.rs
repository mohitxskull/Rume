//! Feedback primitives: alerts, badges, spinners, and visually hidden text.

use rume_views::{Html, html};

use crate::IntoContent;
use crate::attrs::Attrs;

/// Semantic tone shared by feedback and badge components.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum Tone {
    /// No emphasis.
    #[default]
    Neutral,
    /// Informational.
    Info,
    /// Success.
    Success,
    /// Warning.
    Warning,
    /// Error or danger.
    Danger,
}

impl Tone {
    fn class(self) -> &'static str {
        match self {
            Self::Neutral => "neutral",
            Self::Info => "info",
            Self::Success => "success",
            Self::Warning => "warning",
            Self::Danger => "danger",
        }
    }

    fn alert_role(self) -> &'static str {
        match self {
            Self::Warning | Self::Danger => "alert",
            _ => "status",
        }
    }
}

/// An accessible alert: `role="alert"` for urgent tones and `role="status"`
/// otherwise.
#[derive(Clone, Debug)]
pub struct Alert {
    tone: Tone,
    title: Option<Html>,
    body: Html,
}

impl Alert {
    /// Creates an alert with escaped text (or trusted [`Html`]).
    ///
    /// ```
    /// use rume_ui::{Alert, Tone};
    ///
    /// let html = Alert::new("Saved.").tone(Tone::Success).render();
    /// assert!(html.as_str().contains("role=\"status\""));
    /// ```
    pub fn new(body: impl IntoContent) -> Self {
        Self {
            tone: Tone::default(),
            title: None,
            body: body.into_content(),
        }
    }

    /// Sets the tone.
    pub fn tone(mut self, tone: Tone) -> Self {
        self.tone = tone;
        self
    }

    /// Adds a title.
    pub fn title(mut self, title: impl IntoContent) -> Self {
        self.title = Some(title.into_content());
        self
    }

    /// Renders the alert.
    pub fn render(&self) -> Html {
        let attrs = Attrs::new()
            .value("role", self.tone.alert_role())
            .value("class", format!("alert alert-{}", self.tone.class()))
            .finish();
        let title = self
            .title
            .as_ref()
            .map(|title| {
                html! { crate = rume_views; <p class="alert-title">{ title }</p> }
            })
            .unwrap_or_default();
        Html::raw(format!(
            "<div{attrs}>{}{}</div>",
            title.as_str(),
            self.body.as_str()
        ))
    }
}

/// An unstyled status badge.
#[derive(Clone, Debug)]
pub struct Badge {
    text: Html,
    tone: Tone,
}

impl Badge {
    /// Creates a badge with escaped text (or trusted [`Html`]).
    pub fn new(text: impl IntoContent) -> Self {
        Self {
            text: text.into_content(),
            tone: Tone::default(),
        }
    }

    /// Sets the tone.
    pub fn tone(mut self, tone: Tone) -> Self {
        self.tone = tone;
        self
    }

    /// Renders the badge.
    pub fn render(&self) -> Html {
        let attrs = Attrs::new()
            .value("class", format!("badge badge-{}", self.tone.class()))
            .finish();
        Html::raw(format!("<span{attrs}>{}</span>", self.text.as_str()))
    }
}

/// A busy indicator announced to assistive technology.
#[derive(Clone, Debug)]
pub struct Spinner {
    label: Html,
}

impl Spinner {
    /// Creates a spinner with the given status label.
    pub fn new(label: impl IntoContent) -> Self {
        Self {
            label: label.into_content(),
        }
    }

    /// Renders the spinner.
    pub fn render(&self) -> Html {
        html! {
            crate = rume_views;
            <span class="spinner" role="status" aria-live="polite">
                <span class="visually-hidden">{ &self.label }</span>
            </span>
        }
    }
}

/// Text that is hidden visually but available to assistive technology.
#[derive(Clone, Debug)]
pub struct VisuallyHidden {
    content: Html,
}

impl VisuallyHidden {
    /// Creates visually hidden content.
    pub fn new(content: impl IntoContent) -> Self {
        Self {
            content: content.into_content(),
        }
    }

    /// Renders the hidden content.
    pub fn render(&self) -> Html {
        html! {
            crate = rume_views;
            <span class="visually-hidden">{ &self.content }</span>
        }
    }
}

#[cfg(test)]
mod tests {
    use super::{Alert, Badge, Spinner, Tone, VisuallyHidden};

    #[test]
    fn alert_role_depends_on_tone() {
        assert!(
            Alert::new("Saved")
                .tone(Tone::Success)
                .render()
                .as_str()
                .contains("role=\"status\"")
        );
        assert!(
            Alert::new("Boom")
                .tone(Tone::Danger)
                .render()
                .as_str()
                .contains("role=\"alert\"")
        );
        assert!(
            Alert::new("Careful")
                .tone(Tone::Warning)
                .render()
                .as_str()
                .contains("role=\"alert\"")
        );
    }

    #[test]
    fn alert_escapes_title_and_body() {
        let alert = Alert::new("<body>")
            .tone(Tone::Info)
            .title("<title>")
            .render();
        assert_eq!(
            alert.as_str(),
            "<div role=\"status\" class=\"alert alert-info\"><p class=\"alert-title\">&lt;title&gt;</p>&lt;body&gt;</div>"
        );
    }

    #[test]
    fn badge_and_spinner_are_accessible() {
        assert_eq!(
            Badge::new("New").tone(Tone::Success).render().as_str(),
            "<span class=\"badge badge-success\">New</span>"
        );
        let spinner = Spinner::new("Loading orders").render();
        assert!(spinner.as_str().contains("role=\"status\""));
        assert!(
            spinner
                .as_str()
                .contains("<span class=\"visually-hidden\">Loading orders</span>")
        );
    }

    #[test]
    fn visually_hidden_escapes() {
        assert_eq!(
            VisuallyHidden::new("<secret>").render().as_str(),
            "<span class=\"visually-hidden\">&lt;secret&gt;</span>"
        );
    }
}
