//! W3C TraceContext representation and OpenTelemetry context bridging.

use std::fmt::{self, Display};

use axum::extract::FromRequestParts;
use axum::http::header::HeaderName;
use axum::http::request::Parts;
#[cfg(feature = "otel")]
use opentelemetry::Context as OtelContext;
#[cfg(feature = "otel")]
use opentelemetry::propagation::text_map_propagator::FieldIter;
#[cfg(feature = "otel")]
use opentelemetry::propagation::{Extractor, Injector, TextMapPropagator};
#[cfg(feature = "otel")]
use opentelemetry::trace::TraceContextExt;
use serde::{Deserialize, Serialize};
#[cfg(feature = "otel")]
use tracing_opentelemetry::OpenTelemetrySpanExt;

/// Minimal W3C TraceContext propagator built on the OpenTelemetry API crate.
///
/// Equivalent to the SDK's `TraceContextPropagator`, kept local so the SDK
/// dependency stays behind the `otel` feature.
#[cfg(feature = "otel")]
#[derive(Debug, Default, Clone, Copy)]
struct W3cTraceContextPropagator;

#[cfg(feature = "otel")]
static W3C_TRACE_CONTEXT_FIELDS: std::sync::LazyLock<[String; 2]> =
    std::sync::LazyLock::new(|| ["traceparent".to_owned(), "tracestate".to_owned()]);

#[cfg(feature = "otel")]
impl TextMapPropagator for W3cTraceContextPropagator {
    fn inject_context(&self, cx: &OtelContext, injector: &mut dyn Injector) {
        let span_context = cx.span().span_context().clone();
        if !span_context.is_valid() {
            return;
        }
        injector.set(
            "traceparent",
            format!(
                "00-{}-{}-{:02x}",
                span_context.trace_id(),
                span_context.span_id(),
                span_context.trace_flags() & opentelemetry::trace::TraceFlags::SAMPLED
            ),
        );
        injector.set("tracestate", span_context.trace_state().header());
    }

    fn extract_with_context(&self, cx: &OtelContext, extractor: &dyn Extractor) -> OtelContext {
        parse_span_context(extractor)
            .map(|sc| cx.with_remote_span_context(sc))
            .unwrap_or_else(|| cx.clone())
    }

    fn fields(&self) -> FieldIter<'_> {
        FieldIter::new(&W3C_TRACE_CONTEXT_FIELDS[..])
    }
}

/// Parses a W3C `traceparent`/`tracestate` pair, dropping unknown flags.
#[cfg(feature = "otel")]
fn parse_span_context(extractor: &dyn Extractor) -> Option<opentelemetry::trace::SpanContext> {
    use opentelemetry::trace::{SpanContext, SpanId, TraceFlags, TraceId, TraceState};
    use std::str::FromStr as _;

    let header_value = extractor.get("traceparent").unwrap_or("").trim();
    let parts: Vec<&str> = header_value.split_terminator('-').collect();
    if parts.len() < 4 {
        return None;
    }
    let version = u8::from_str_radix(parts[0], 16).ok()?;
    // Version 0 is exactly 4 fields; 0xff is invalid per the W3C spec.
    if version == 0xff || (version == 0 && parts.len() != 4) {
        return None;
    }
    if parts[1..=3]
        .iter()
        .any(|part| part.chars().any(|c| c.is_ascii_uppercase()))
    {
        return None;
    }
    let trace_id = TraceId::from_hex(parts[1]).ok()?;
    let span_id = SpanId::from_hex(parts[2]).ok()?;
    let flags = u8::from_str_radix(parts[3], 16).ok()?;
    let trace_flags = TraceFlags::new(flags) & TraceFlags::SAMPLED;
    let trace_state = extractor
        .get("tracestate")
        .and_then(|value| TraceState::from_str(value).ok())
        .unwrap_or_default();
    let span_context = SpanContext::new(trace_id, span_id, trace_flags, true, trace_state);
    span_context.is_valid().then_some(span_context)
}

/// Standard W3C TraceContext header name: `traceparent`.
pub static TRACEPARENT: HeaderName = HeaderName::from_static("traceparent");

/// Standard W3C TraceContext header name: `tracestate`.
pub static TRACESTATE: HeaderName = HeaderName::from_static("tracestate");

#[cfg(feature = "otel")]
struct TraceContextInjector {
    traceparent: Option<String>,
    tracestate: Option<String>,
}

#[cfg(feature = "otel")]
impl TraceContextInjector {
    fn new() -> Self {
        Self {
            traceparent: None,
            tracestate: None,
        }
    }
}

#[cfg(feature = "otel")]
impl Injector for TraceContextInjector {
    fn set(&mut self, key: &str, value: String) {
        if key.eq_ignore_ascii_case("traceparent") {
            self.traceparent = Some(value);
        } else if key.eq_ignore_ascii_case("tracestate") && !value.is_empty() {
            self.tracestate = Some(value);
        }
    }
}

/// W3C TraceContext representation propagating distributed trace identity across HTTP, jobs, and outbox.
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
/// W3C `TraceContext` propagated across HTTP, gRPC, and messaging boundaries.
///
/// ```
/// use rume_observability::TraceContext;
///
/// let ctx = TraceContext::parse_serialized(
///     "00-4bf92f3577b34da6a3ce929d0e0e4736-00f067aa0ba902b7-01",
/// )
/// .expect("valid traceparent");
/// assert_eq!(ctx.trace_id(), "4bf92f3577b34da6a3ce929d0e0e4736");
/// ```
pub struct TraceContext {
    /// W3C `traceparent` header string (e.g. `00-4bf92f3577b34da6a3ce929d0e0e4736-00f067aa0ba902b7-01`).
    pub traceparent: String,
    /// Optional W3C `tracestate` header string.
    pub tracestate: Option<String>,
}

#[cfg(feature = "otel")]
impl Extractor for TraceContext {
    fn get(&self, key: &str) -> Option<&str> {
        if key.eq_ignore_ascii_case("traceparent") {
            Some(self.traceparent.as_str())
        } else if key.eq_ignore_ascii_case("tracestate") {
            self.tracestate.as_deref()
        } else {
            None
        }
    }

    fn keys(&self) -> Vec<&str> {
        if self.tracestate.is_some() {
            vec!["traceparent", "tracestate"]
        } else {
            vec!["traceparent"]
        }
    }
}

#[cfg(not(feature = "otel"))]
tokio::task_local! {
    // Scoped by the observability layer so `TraceContext::current()` works without the OTel context.
    static CURRENT_TRACE_CONTEXT: TraceContext;
}

/// Scopes `fut` with `tc` so [`TraceContext::current`] observes it without an OTel context.
#[cfg(not(feature = "otel"))]
pub(crate) fn scope_current<F>(
    tc: TraceContext,
    fut: F,
) -> impl std::future::Future<Output = F::Output>
where
    F: std::future::Future,
{
    CURRENT_TRACE_CONTEXT.scope(tc, fut)
}

impl TraceContext {
    /// Returns the currently active trace context, if one is in scope.
    pub fn current() -> Option<Self> {
        #[cfg(feature = "otel")]
        {
            let span_cx = tracing::Span::current().context();
            if let Some(tc) = Self::from_otel_context(&span_cx) {
                return Some(tc);
            }

            // Why: when no OpenTelemetry tracing layer is installed on the global
            // subscriber (e.g. unit tests or minimal setups), `Span::context()`
            // returns an empty context. Falling back to `opentelemetry::Context::current()`
            // preserves W3C propagation attached via `FutureExt::with_context`.
            let otel_cx = OtelContext::current();
            Self::from_otel_context(&otel_cx)
        }
        #[cfg(not(feature = "otel"))]
        {
            CURRENT_TRACE_CONTEXT.try_with(Clone::clone).ok()
        }
    }

    /// Converts this `TraceContext` into an [`opentelemetry::Context`] using W3C `TraceContextPropagator`.
    #[cfg(feature = "otel")]
    pub fn to_otel_context(&self) -> OtelContext {
        // Why: `extract(self)` defaults to `&OtelContext::current()`, which would leak ambient
        // context entries (or fall back to the ambient span) when no global propagator is used.
        self.apply_to_otel_context(&OtelContext::new())
    }

    /// Layers this `TraceContext`'s span context onto `base`, preserving other entries
    /// (such as propagated baggage) already carried in `base`.
    #[cfg(feature = "otel")]
    pub fn apply_to_otel_context(&self, base: &OtelContext) -> OtelContext {
        W3cTraceContextPropagator.extract_with_context(base, self)
    }

    /// Extracts a `TraceContext` from an [`opentelemetry::Context`] if it carries a valid span context.
    #[cfg(feature = "otel")]
    pub fn from_otel_context(cx: &OtelContext) -> Option<Self> {
        if !cx.span().span_context().is_valid() {
            return None;
        }
        let mut injector = TraceContextInjector::new();
        W3cTraceContextPropagator.inject_context(cx, &mut injector);
        injector.traceparent.map(|traceparent| Self {
            traceparent,
            tracestate: injector.tracestate,
        })
    }

    /// Attaches this `TraceContext` as the OpenTelemetry parent of `span` and returns the
    /// resulting [`opentelemetry::Context`].
    #[cfg(feature = "otel")]
    pub fn attach_to_span(&self, span: &tracing::Span) -> OtelContext {
        let cx = self.to_otel_context();
        let _ = span.set_parent(cx.clone());
        cx
    }

    /// Attaches this `TraceContext` to `span` and wraps `fut` with the resulting
    /// OpenTelemetry [`opentelemetry::Context`] and `tracing::Instrument`.
    #[cfg(feature = "otel")]
    pub fn scope_future<F>(
        &self,
        span: tracing::Span,
        fut: F,
    ) -> impl std::future::Future<Output = F::Output> + use<F>
    where
        F: std::future::Future,
    {
        use opentelemetry::context::FutureExt as _;
        use tracing::Instrument as _;
        let cx = self.attach_to_span(&span);
        fut.with_context(cx).instrument(span)
    }

    /// Attaches this `TraceContext` to `span` and wraps `fut` with the scoped
    /// context and `tracing::Instrument`.
    ///
    /// Without the `otel` feature the context is carried by a task-local instead
    /// of an [`opentelemetry::Context`].
    #[cfg(not(feature = "otel"))]
    pub fn scope_future<F>(
        &self,
        span: tracing::Span,
        fut: F,
    ) -> impl std::future::Future<Output = F::Output> + use<F>
    where
        F: std::future::Future,
    {
        use tracing::Instrument as _;
        scope_current(self.clone(), fut.instrument(span))
    }

    /// Extracts the 32-character hex trace ID from the `traceparent`.
    pub fn trace_id(&self) -> &str {
        self.traceparent.split('-').nth(1).unwrap_or("")
    }

    /// Extracts the 16-character hex span ID from the `traceparent`.
    pub fn span_id(&self) -> &str {
        self.traceparent.split('-').nth(2).unwrap_or("")
    }

    /// Extracts the 2-character hex flags from the `traceparent`.
    pub fn flags(&self) -> &str {
        self.traceparent.split('-').nth(3).unwrap_or("01")
    }

    /// Creates a child `TraceContext` that preserves the trace ID and flags, but generates a new random span ID.
    pub fn new_child(&self) -> Self {
        let trace_id = self.trace_id();
        let flags = self.flags();
        let new_span_id = format!("{:016x}", rume_foundation::id::uuid_v4().as_u128() as u64);
        Self {
            traceparent: format!("00-{trace_id}-{new_span_id}-{flags}"),
            tracestate: self.tracestate.clone(),
        }
    }

    /// Generates a new valid W3C TraceContext traceparent.
    pub fn generate() -> Self {
        let trace_id = format!("{:032x}", rume_foundation::id::uuid_v4().as_u128());
        let span_id = format!("{:016x}", rume_foundation::id::uuid_v4().as_u128() as u64);
        Self {
            traceparent: format!("00-{trace_id}-{span_id}-01"),
            tracestate: None,
        }
    }

    /// Creates a `TraceContext` from an explicit `traceparent` string.
    pub fn from_traceparent(traceparent: impl Into<String>) -> Self {
        Self {
            traceparent: traceparent.into(),
            tracestate: None,
        }
    }

    /// Validates whether a string matches W3C `traceparent` specification.
    pub fn is_valid_traceparent(s: &str) -> bool {
        // Why: W3C TraceContext §3.2.2 restricts `trace-id`, `parent-id`, and
        // `trace-flags` to lowercase hexadecimal `[0-9a-f]` only.
        let is_lower_hex = |c: char| matches!(c, '0'..='9' | 'a'..='f');
        let parts: Vec<&str> = s.split('-').collect();
        // Why: W3C TraceContext §3.2.1 allows future versions with extra fields.
        // Version `00` is fixed at four fields and `ff` is invalid.
        if parts.len() < 4 {
            return false;
        }
        if parts[0].len() != 2 || !parts[0].chars().all(is_lower_hex) || parts[0] == "ff" {
            return false;
        }
        if parts[0] == "00" && parts.len() != 4 {
            return false;
        }
        if parts[1].len() != 32
            || !parts[1].chars().all(is_lower_hex)
            || parts[1] == "00000000000000000000000000000000"
        {
            return false;
        }
        if parts[2].len() != 16
            || !parts[2].chars().all(is_lower_hex)
            || parts[2] == "0000000000000000"
        {
            return false;
        }
        if parts[3].len() != 2 || !parts[3].chars().all(is_lower_hex) {
            return false;
        }
        true
    }

    /// Serializes the trace context into a persistent string preserving both `traceparent` and `tracestate`.
    pub fn to_serialized(&self) -> String {
        if let Some(ref ts) = self.tracestate {
            format!("{}\n{}", self.traceparent, ts)
        } else {
            self.traceparent.clone()
        }
    }

    /// Parses a serialized trace context string, reconstructing both `traceparent` and `tracestate`.
    pub fn parse_serialized(s: &str) -> Option<Self> {
        let s = s.trim();
        if let Some((tp, ts)) = s.split_once('\n') {
            let tp = tp.trim();
            let ts = ts.trim();
            if Self::is_valid_traceparent(tp) {
                return Some(Self {
                    traceparent: tp.to_string(),
                    tracestate: if ts.is_empty() {
                        None
                    } else {
                        Some(ts.to_string())
                    },
                });
            }
        }
        if Self::is_valid_traceparent(s) {
            Some(Self::from_traceparent(s))
        } else {
            None
        }
    }
}

impl Display for TraceContext {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}", self.to_serialized())
    }
}

impl<S> FromRequestParts<S> for TraceContext
where
    S: Send + Sync,
{
    type Rejection = std::convert::Infallible;

    async fn from_request_parts(parts: &mut Parts, _state: &S) -> Result<Self, Self::Rejection> {
        if let Some(ctx) = parts.extensions.get::<TraceContext>() {
            Ok(ctx.clone())
        } else {
            Ok(TraceContext::generate())
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[cfg(feature = "otel")]
    #[test]
    fn observability_trace_context_validates_and_roundtrips_traceparent_and_tracestate() {
        assert!(!TraceContext::is_valid_traceparent(
            "00-00000000000000000000000000000000-00f067aa0ba902b7-01"
        ));
        assert!(!TraceContext::is_valid_traceparent(
            "00-4bf92f3577b34da6a3ce929d0e0e4736-0000000000000000-01"
        ));
        assert!(!TraceContext::is_valid_traceparent("invalid"));

        let parent = TraceContext {
            traceparent: "00-4bf92f3577b34da6a3ce929d0e0e4736-00f067aa0ba902b7-01".to_string(),
            tracestate: Some("rojo=1,congo=2".to_string()),
        };

        let serialized = parent.to_serialized();
        assert_eq!(
            serialized,
            "00-4bf92f3577b34da6a3ce929d0e0e4736-00f067aa0ba902b7-01\nrojo=1,congo=2"
        );

        let parsed = TraceContext::parse_serialized(&serialized).expect("must parse successfully");
        assert_eq!(parsed.traceparent, parent.traceparent);
        assert_eq!(parsed.tracestate.as_deref(), Some("rojo=1,congo=2"));

        let otel_cx = parsed.to_otel_context();
        let roundtripped =
            TraceContext::from_otel_context(&otel_cx).expect("valid otel span context");
        assert_eq!(roundtripped.trace_id(), parent.trace_id());
        assert_eq!(roundtripped.span_id(), parent.span_id());
        assert_eq!(roundtripped.tracestate.as_deref(), Some("rojo=1,congo=2"));

        let child = parsed.new_child();
        assert_eq!(child.trace_id(), parent.trace_id());
        assert_ne!(child.span_id(), parent.span_id());
        assert_eq!(child.tracestate.as_deref(), Some("rojo=1,congo=2"));

        let single_line = "00-4bf92f3577b34da6a3ce929d0e0e4736-00f067aa0ba902b7-01";
        let parsed_single =
            TraceContext::parse_serialized(single_line).expect("must parse single line");
        assert_eq!(parsed_single.traceparent, single_line);
        assert_eq!(parsed_single.tracestate, None);
    }

    #[test]
    fn traceparent_accepts_future_versions_and_pins_version_zero() {
        let base = "4bf92f3577b34da6a3ce929d0e0e4736-00f067aa0ba902b7-01";
        assert!(TraceContext::is_valid_traceparent(&format!("00-{base}")));
        assert!(TraceContext::is_valid_traceparent(&format!("01-{base}")));
        assert!(TraceContext::is_valid_traceparent(&format!(
            "cc-{base}-extra-field"
        )));
        assert!(!TraceContext::is_valid_traceparent(&format!(
            "00-{base}-extra-field"
        )));
        assert!(!TraceContext::is_valid_traceparent(&format!("ff-{base}")));
        assert!(!TraceContext::is_valid_traceparent(&format!("0A-{base}")));
    }

    /// The OTel extraction path and the feature-less validator must agree on
    /// which `traceparent` versions are usable, or the same header starts a
    /// trace in one build and is dropped in the other.
    #[cfg(feature = "otel")]
    #[test]
    fn otel_extraction_matches_version_validation() {
        let base = "4bf92f3577b34da6a3ce929d0e0e4736-00f067aa0ba902b7-01";
        for accepted in [
            format!("00-{base}"),
            format!("01-{base}"),
            format!("cc-{base}"),
        ] {
            assert!(TraceContext::is_valid_traceparent(&accepted));
            let cx = TraceContext::from_traceparent(accepted.clone()).to_otel_context();
            let roundtripped =
                TraceContext::from_otel_context(&cx).expect("accepted version must extract");
            assert_eq!(roundtripped.trace_id(), "4bf92f3577b34da6a3ce929d0e0e4736");
        }
        for rejected in [format!("ff-{base}"), format!("00-{base}-extra-field")] {
            assert!(!TraceContext::is_valid_traceparent(&rejected));
            let cx = TraceContext::from_traceparent(rejected.clone()).to_otel_context();
            assert!(
                TraceContext::from_otel_context(&cx).is_none(),
                "{rejected:?} must not extract"
            );
        }
    }

    #[test]
    fn traceparent_rejects_uppercase_hex_per_w3c_spec() {
        assert!(TraceContext::is_valid_traceparent(
            "00-4bf92f3577b34da6a3ce929d0e0e4736-00f067aa0ba902b7-01"
        ));
        assert!(
            !TraceContext::is_valid_traceparent(
                "00-4BF92F3577B34DA6A3CE929D0E0E4736-00f067aa0ba902b7-01"
            ),
            "uppercase hex in trace-id must be rejected"
        );
        assert!(
            !TraceContext::is_valid_traceparent(
                "00-4bf92f3577b34da6a3ce929d0e0e4736-00F067AA0BA902B7-01"
            ),
            "uppercase hex in parent-id must be rejected"
        );
        assert!(
            !TraceContext::is_valid_traceparent(
                "00-4bf92f3577b34da6a3ce929d0e0e4736-00f067aa0ba902b7-0F"
            ),
            "uppercase hex in trace-flags must be rejected"
        );
    }
}
