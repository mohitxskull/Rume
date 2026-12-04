//! Internal attribute rendering shared by the primitives.
//!
//! Attribute names are always static strings chosen by this crate, and values
//! are escaped for a double-quoted HTML attribute.

use std::fmt::Display;

use rume_views::escape_attribute;

/// A rendered attribute list, including the leading spaces.
#[derive(Clone, Debug, Default)]
pub(crate) struct Attrs {
    rendered: String,
}

impl Attrs {
    pub(crate) fn new() -> Self {
        Self::default()
    }

    /// Adds ` name="value"` with the value escaped.
    pub(crate) fn value(mut self, name: &str, value: impl Display) -> Self {
        self.rendered.push(' ');
        self.rendered.push_str(name);
        self.rendered.push_str("=\"");
        self.rendered
            .push_str(&escape_attribute(&value.to_string()));
        self.rendered.push('"');
        self
    }

    /// Adds ` name="value"` when `value` is set.
    pub(crate) fn optional(self, name: &str, value: Option<impl Display>) -> Self {
        match value {
            Some(value) => self.value(name, value),
            None => self,
        }
    }

    /// Adds the boolean attribute `name` when `enabled`.
    pub(crate) fn flag(mut self, name: &str, enabled: bool) -> Self {
        if enabled {
            self.rendered.push(' ');
            self.rendered.push_str(name);
        }
        self
    }

    pub(crate) fn finish(self) -> String {
        self.rendered
    }
}

#[cfg(test)]
mod tests {
    use super::Attrs;

    #[test]
    fn escapes_values_and_keeps_flags_boolean() {
        let attrs = Attrs::new()
            .value("title", "\"><script>")
            .flag("disabled", true)
            .flag("hidden", false)
            .finish();
        assert_eq!(attrs, " title=\"&quot;&gt;&lt;script&gt;\" disabled");
    }
}
