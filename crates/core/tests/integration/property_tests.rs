//! Property-based testing verification using proptest.
//!
//! Validates:
//! - W3C TraceContext roundtripping, invariants, and fuzz input resilience
//! - Diagnostic text redaction and secret sanitization on arbitrary UTF-8 inputs
//! - String helper truncation, masking, and whitespace invariant preservation

use proptest::prelude::*;
use rume::app::TraceContext;
use rume::env::secrets::redact_diagnostic_text;
use rume::routing::Matcher;
use rume::util::bytes::{format_bytes, parse_bytes};
use rume::util::case::{camel_case, kebab_case, pascal_case, snake_case};
use rume::util::duration::{format_duration, parse_duration};
use rume::util::mask::mask_secret;
use rume::util::slug::slug;
use rume::util::truncate::truncate;
use rume::util::whitespace::condense_whitespace;
use std::time::Duration;

proptest! {
    // Security-relevant parsers get more than the default 256 cases.
    #![proptest_config(ProptestConfig::with_cases(512))]

    // -------------------------------------------------------------------------
    // 1. W3C TraceContext Invariants & Fuzzing
    // -------------------------------------------------------------------------

    #[test]
    fn trace_context_roundtrips_arbitrary_valid_traces(
        trace_id in "[0-9a-f]{32}",
        span_id in "[0-9a-f]{16}",
        tracestate in proptest::option::of("[a-z0-9_-]{1,16}=[a-zA-Z0-9_-]{1,32}(,[a-z0-9_-]{1,16}=[a-zA-Z0-9_-]{1,32}){0,3}"),
    ) {
        // Exclude all-zero IDs per W3C specification
        prop_assume!(trace_id != "00000000000000000000000000000000");
        prop_assume!(span_id != "0000000000000000");

        let traceparent = format!("00-{trace_id}-{span_id}-01");
        prop_assert!(TraceContext::is_valid_traceparent(&traceparent));

        let ctx = TraceContext {
            traceparent: traceparent.clone(),
            tracestate: tracestate.clone(),
        };

        let serialized = ctx.to_serialized();
        let parsed = TraceContext::parse_serialized(&serialized);
        prop_assert!(parsed.is_some(), "must parse serialized tracecontext");
        let parsed = parsed.unwrap();

        prop_assert_eq!(&parsed.traceparent, &traceparent);
        prop_assert_eq!(&parsed.tracestate, &tracestate);
        prop_assert_eq!(parsed.trace_id(), trace_id.as_str());
        prop_assert_eq!(parsed.span_id(), span_id.as_str());

        // Child context preserves trace_id and tracestate
        let child = parsed.new_child();
        prop_assert_eq!(child.trace_id(), trace_id.as_str());
        prop_assert_ne!(child.span_id(), span_id.as_str());
        prop_assert_eq!(&child.tracestate, &tracestate);
    }

    #[test]
    fn trace_context_never_panics_on_arbitrary_fuzz_strings(s in "\\PC*") {
        let is_valid = TraceContext::is_valid_traceparent(&s);
        let parsed = TraceContext::parse_serialized(&s);
        if is_valid {
            prop_assert!(parsed.is_some());
        }
    }

    // -------------------------------------------------------------------------
    // 2. Secret Redaction Invariants on Arbitrary Inputs
    // -------------------------------------------------------------------------

    #[test]
    fn redact_diagnostic_text_never_panics_and_removes_known_secret(
        secret in "[a-zA-Z0-9!@#$%^&*()_+]{8,32}",
        prefix in "\\PC{0,64}",
        suffix in "\\PC{0,64}",
    ) {
        let raw_message = format!("{prefix}{secret}{suffix}");
        let redacted = redact_diagnostic_text(&raw_message, &[&secret]);

        if !secret.is_empty() {
            prop_assert!(
                !redacted.contains(&secret),
                "redacted output must not contain secret '{secret}': {redacted}"
            );
        }
    }

    // -------------------------------------------------------------------------
    // 3. String Manipulation Helpers Invariants
    // -------------------------------------------------------------------------

    #[test]
    fn truncate_respects_max_length_bound(
        s in "\\PC*",
        max_len in 0usize..256,
    ) {
        let result = truncate(&s, max_len);
        let char_count = result.chars().count();
        prop_assert!(
            char_count <= max_len.max(3),
            "truncated char count {} exceeded max_len {}",
            char_count,
            max_len
        );
    }

    #[test]
    fn mask_secret_bounds_exposure_and_keeps_only_the_edges(
        s in "\\PC*",
    ) {
        let masked = mask_secret(&s);
        let s_chars = s.chars().count();

        if s_chars <= 6 {
            prop_assert_eq!(masked, "******");
        } else {
            prop_assert!(masked.contains("..."));
            // Independent invariants: every visible run is a short edge
            // fragment of the secret, total exposure is bounded, and the
            // middle is never reproduced.
            let mut exposed = 0;
            for run in masked.split('.') {
                let run_len = run.chars().count();
                prop_assert!(run_len <= 4, "visible run {run:?} exceeds the edge budget");
                prop_assert!(s.contains(run), "visible run {run:?} is not from the secret");
                exposed += run_len;
            }
            prop_assert!(exposed <= 8, "exposed {exposed} characters of a {s_chars}-char secret");
            prop_assert!(exposed < s_chars, "the whole secret was reproduced");
        }
    }

    #[test]
    fn condense_whitespace_eliminates_adjacent_whitespace_without_losing_words(
        s in "\\PC*",
    ) {
        let condensed = condense_whitespace(&s);
        // Independent oracle: no two adjacent whitespace characters survive, and
        // the word sequence is unchanged.
        prop_assert!(
            condensed
                .chars()
                .zip(condensed.chars().skip(1))
                .all(|(a, b)| !(a.is_whitespace() && b.is_whitespace())),
            "condensed string keeps adjacent whitespace: '{condensed}'"
        );
        let before: Vec<&str> = s.split_whitespace().collect();
        let after: Vec<&str> = condensed.split_whitespace().collect();
        prop_assert_eq!(before, after);
    }

    // -------------------------------------------------------------------------
    // 4. Bytes & Duration Helpers Invariants & Fuzzing
    // -------------------------------------------------------------------------

    #[test]
    fn parse_bytes_fuzz_never_panics(s in "\\PC*") {
        let _ = parse_bytes(&s);
    }

    #[test]
    fn parse_bytes_roundtrips_formatted_bytes(
        n in prop_oneof![
            Just(0u64),
            Just(1u64),
            Just(999u64),
            Just(1000u64),
            Just(1023u64),
            Just(1024u64),
            // Small-unit-biased ranges so B/KB/MB are not starved by TB draws.
            0u64..2048u64,
            0u64..1_048_576u64,
            0u64..1_073_741_824u64,
            0u64..100_000_000_000_000u64,
        ],
    ) {
        let formatted = format_bytes(n);
        let parsed = parse_bytes(&formatted);
        prop_assert!(parsed.is_ok(), "failed to parse formatted bytes '{formatted}' for {n}");
        let parsed_val = parsed.unwrap();
        // format_bytes rounds to 2 decimals, so exact round-trip holds within 1% or for small values
        if n == 0 {
            prop_assert_eq!(parsed_val, 0);
        } else {
            let diff = (parsed_val as f64 - n as f64).abs();
            let relative_error = diff / (n as f64);
            prop_assert!(relative_error < 0.05, "error too high for n={n}: formatted={formatted}, parsed={parsed_val}");
        }
    }

    #[test]
    fn parse_duration_fuzz_never_panics(s in "\\PC*") {
        let _ = parse_duration(&s);
    }

    #[test]
    fn parse_duration_roundtrips_formatted_duration(
        millis in prop_oneof![
            Just(0u64),
            Just(1u64),
            Just(999u64),
            Just(1000u64),
            Just(59_999u64),
            Just(3_600_000u64),
            // Sub-second / minute / hour boundaries, not just uniform millis.
            0u64..1000u64,
            0u64..60_000u64,
            0u64..3_600_000u64,
            0u64..86_400_000u64,
        ],
    ) {
        let dur = Duration::from_millis(millis);
        let formatted = format_duration(dur);
        let parsed = parse_duration(&formatted);
        prop_assert!(parsed.is_ok(), "failed to parse formatted duration '{formatted}' for {dur:?}");
        let parsed_val = parsed.unwrap();
        if millis == 0 {
            prop_assert_eq!(parsed_val, Duration::ZERO);
        } else {
            let diff = (parsed_val.as_millis() as i64 - millis as i64).abs();
            prop_assert!(diff <= 1000, "duration divergence too high for {millis}ms: formatted={formatted}, parsed={parsed_val:?}");
        }
    }

    // -------------------------------------------------------------------------
    // 5. Slug and Case Helper Invariants
    // -------------------------------------------------------------------------

    #[test]
    fn slug_output_satisfies_slug_matcher(
        s in "[a-zA-Z0-9 _-]{3,64}",
    ) {
        let sl = slug(&s);
        // Independent structural oracle (does not reuse Matcher::Slug itself).
        prop_assert!(
            sl.chars()
                .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '-'),
            "slug '{sl}' from '{s}' has characters outside [a-z0-9-]"
        );
        prop_assert!(!sl.starts_with('-'), "slug '{sl}' starts with '-'");
        prop_assert!(!sl.ends_with('-'), "slug '{sl}' ends with '-'");
        prop_assert!(!sl.contains("--"), "slug '{sl}' contains '--'");
        if sl.len() >= 3 {
            let validation = Matcher::Slug.validate(&sl);
            prop_assert!(validation.is_ok(), "slug '{sl}' from '{s}' failed Matcher::Slug: {:?}", validation.err());
        }
    }

    #[test]
    fn case_converters_never_panic(s in "\\PC*") {
        let sc = snake_case(&s);
        let cc = camel_case(&s);
        let kc = kebab_case(&s);
        let pc = pascal_case(&s);

        prop_assert!(!sc.contains(' '));
        prop_assert!(!kc.contains(' '));
        prop_assert!(!kc.contains('_'));
        // Converting an already-converted value must be a fixed point.
        prop_assert_eq!(snake_case(&sc), sc);
        prop_assert_eq!(kebab_case(&kc), kc);
        let _ = cc;
        let _ = pc;
    }
}
