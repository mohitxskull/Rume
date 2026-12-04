//! Accessible dialog primitive.

use rume_views::{Html, html};

use crate::IntoContent;
use crate::attrs::Attrs;

/// A labelled `<dialog>` with a close action.
#[derive(Clone, Debug)]
pub struct Dialog {
    id: String,
    title: Html,
    body: Html,
    open: bool,
}

impl Dialog {
    /// Creates a dialog with a stable ID and escaped title.
    ///
    /// ```
    /// use rume_ui::Dialog;
    ///
    /// let html = Dialog::new("confirm", "Delete?").body("Gone").render();
    /// assert!(html.as_str().contains("aria-labelledby=\"confirm-title\""));
    /// ```
    pub fn new(id: impl Into<String>, title: impl IntoContent) -> Self {
        Self {
            id: id.into(),
            title: title.into_content(),
            body: Html::empty(),
            open: false,
        }
    }

    /// Sets the dialog body.
    pub fn body(mut self, body: impl IntoContent) -> Self {
        self.body = body.into_content();
        self
    }

    /// Renders the dialog open (non-modal) when `open`.
    pub fn open(mut self, open: bool) -> Self {
        self.open = open;
        self
    }

    /// Renders the dialog.
    pub fn render(&self) -> Html {
        let title_id = format!("{}-title", self.id);
        let attrs = Attrs::new()
            .value("id", &self.id)
            .value("aria-labelledby", &title_id)
            .flag("open", self.open)
            .finish();
        let inner = html! {
            crate = rume_views;
            <h2 id=(title_id)>{ &self.title }</h2>
            <div class="dialog-body">{ &self.body }</div>
            <form method="dialog">
                <button type="submit">"Close"</button>
            </form>
        };
        Html::raw(format!("<dialog{attrs}>{}</dialog>", inner.as_str()))
    }
}

#[cfg(test)]
mod tests {
    use super::Dialog;

    #[test]
    fn dialog_is_labelled_and_closable() {
        let dialog = Dialog::new("confirm", "Delete?")
            .body("<p>Gone</p>")
            .open(true)
            .render();
        let html = dialog.as_str();
        assert!(html.starts_with("<dialog id=\"confirm\" aria-labelledby=\"confirm-title\" open>"));
        assert!(html.contains("<h2 id=\"confirm-title\">Delete?</h2>"));
        assert!(html.contains("<div class=\"dialog-body\">&lt;p&gt;Gone&lt;/p&gt;</div>"));
        assert!(html.contains("<form method=\"dialog\">"));
    }
}
