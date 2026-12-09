//! Accessible table primitive.

use rume_views::{Html, html};

use crate::IntoContent;

/// A caption-, header-, and empty-state-aware table.
#[derive(Clone, Debug, Default)]
pub struct Table {
    caption: Option<Html>,
    headers: Vec<Html>,
    rows: Vec<Vec<Html>>,
    empty: Option<Html>,
    class: Option<String>,
}

impl Table {
    /// Creates a table with column headers.
    ///
    /// ```
    /// use rume_ui::Table;
    ///
    /// let html = Table::new(["Name", "Role"]).row(["Ada", "Engineer"]).render();
    /// assert!(html.as_str().contains("<th scope=\"col\">Name</th>"));
    /// ```
    pub fn new(headers: impl IntoIterator<Item = impl IntoContent>) -> Self {
        Self {
            headers: headers.into_iter().map(IntoContent::into_content).collect(),
            ..Self::default()
        }
    }

    /// Adds a caption.
    pub fn caption(mut self, caption: impl IntoContent) -> Self {
        self.caption = Some(caption.into_content());
        self
    }

    /// Appends a row. Cells are escaped text unless they are [`Html`].
    pub fn row(mut self, cells: impl IntoIterator<Item = impl IntoContent>) -> Self {
        self.rows
            .push(cells.into_iter().map(IntoContent::into_content).collect());
        self
    }

    /// Renders this message in a full-width cell when there are no rows.
    pub fn empty(mut self, message: impl IntoContent) -> Self {
        self.empty = Some(message.into_content());
        self
    }

    /// Adds a class hook.
    pub fn class(mut self, class: impl Into<String>) -> Self {
        self.class = Some(class.into());
        self
    }

    /// Renders the table.
    pub fn render(&self) -> Html {
        let caption = self
            .caption
            .as_ref()
            .map(|caption| html! { crate = rume_views; <caption>{ caption }</caption> })
            .unwrap_or_default();

        let mut head = Html::empty();
        for header in &self.headers {
            head.push(html! { crate = rume_views; <th scope="col">{ header }</th> });
        }

        let mut body = Html::empty();
        if self.rows.is_empty() {
            if let Some(empty) = &self.empty {
                // Why: `colspan="0"` is invalid HTML; omit it when there are
                // no header cells to span.
                let span = self.headers.len();
                body.push(html! {
                    crate = rume_views;
                    <tr>
                        <td @if (span > 0) { colspan=(span) }>{ empty }</td>
                    </tr>
                });
            }
        } else {
            for row in &self.rows {
                let mut cells = Html::empty();
                for cell in row {
                    cells.push(html! { crate = rume_views; <td>{ cell }</td> });
                }
                body.push(html! { crate = rume_views; <tr>{ cells }</tr> });
            }
        }

        let head = format!("<thead><tr>{}</tr></thead>", head.as_str());
        let body = format!("<tbody>{}</tbody>", body.as_str());
        html! {
            crate = rume_views;
            <table class=(self.class.as_deref().unwrap_or("table"))>
                { caption }
                { Html::raw(head) }
                { Html::raw(body) }
            </table>
        }
    }
}

#[cfg(test)]
mod tests {
    use rume_views::Html;

    use super::Table;

    #[test]
    fn table_scopes_headers_and_escapes_cells() {
        let table = Table::new(["Name", "Notes"])
            .caption("People")
            .row(["<Ada>", "first"])
            .row([Html::raw("<strong>Grace</strong>"), Html::raw("second")])
            .render();
        assert_eq!(
            table.as_str(),
            "<table class=\"table\"><caption>People</caption><thead><tr><th scope=\"col\">Name</th><th scope=\"col\">Notes</th></tr></thead><tbody><tr><td>&lt;Ada&gt;</td><td>first</td></tr><tr><td><strong>Grace</strong></td><td>second</td></tr></tbody></table>"
        );
    }

    #[test]
    fn empty_table_renders_a_full_width_message() {
        let table = Table::new(["A", "B"]).empty("Nothing yet").render();
        assert!(
            table
                .as_str()
                .contains("<tbody><tr><td colspan=\"2\">Nothing yet</td></tr></tbody>")
        );
    }

    #[test]
    fn empty_table_without_headers_omits_colspan() {
        let table = Table::new(std::iter::empty::<&str>())
            .empty("Nothing yet")
            .render();
        let html = table.as_str();
        assert!(html.contains("<td>Nothing yet</td>"), "{html}");
        assert!(!html.contains("colspan"), "{html}");
    }
}
