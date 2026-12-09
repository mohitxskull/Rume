//! `insta` settings helpers for deterministic snapshots.

/// Redaction filters for identifiers that change between runs.
pub mod redactions {
    /// Installs filters scrubbing request ids, trace context, UUIDs and RFC 3339 timestamps.
    ///
    /// ```
    /// let mut settings = insta::Settings::clone_current();
    /// rume_testing::snapshots::redactions::apply(&mut settings);
    /// settings.bind(|| {
    ///     insta::assert_snapshot!(
    ///         r#"{"request_id":"abc","at":"2026-01-01T00:00:00Z"}"#,
    ///         @r#"{"request_id":"[request_id]","at":"[timestamp]"}"#
    ///     );
    /// });
    /// ```
    pub fn apply(settings: &mut insta::Settings) {
        settings.add_filter(
            r#""request_id"\s*:\s*"[^"]*""#,
            r#""request_id":"[request_id]""#,
        );
        settings.add_filter(r"request_id=[^\s&,;]+", "request_id=[request_id]");
        settings.add_filter(
            r#"traceparent["']?\s*[:=]\s*["']?[^"'\s,]+"#,
            "traceparent=[traceparent]",
        );
        settings.add_filter(
            r"\b[0-9a-fA-F]{8}-[0-9a-fA-F]{4}-[0-9a-fA-F]{4}-[0-9a-fA-F]{4}-[0-9a-fA-F]{12}\b",
            "[uuid]",
        );
        settings.add_filter(
            r"\b\d{4}-\d{2}-\d{2}T\d{2}:\d{2}:\d{2}(?:\.\d+)?(?:Z|[+-]\d{2}:\d{2})\b",
            "[timestamp]",
        );
    }
}

#[cfg(test)]
mod tests {
    #[test]
    fn redaction_filters_scrub_unstable_values() {
        let mut settings = insta::Settings::clone_current();
        super::redactions::apply(&mut settings);
        settings.bind(|| {
            insta::assert_snapshot!(
                "request_id=abc123 traceparent=00-4bf92f3577b34da6a3ce929d0e0e4736-00f067aa0ba902b7-01 at 2026-01-02T03:04:05Z id 123e4567-e89b-12d3-a456-426614174000",
                @"request_id=[request_id] traceparent=[traceparent] at [timestamp] id [uuid]"
            );
        });
    }
}
