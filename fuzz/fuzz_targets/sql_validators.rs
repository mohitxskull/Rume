#![no_main]

//! Invariants: top-level COMMIT/ROLLBACK is always rejected by the managed
//! transaction validators, and a successful SQLite validation never ignores a
//! placeholder-count mismatch for a simple statement shape.

use libfuzzer_sys::fuzz_target;
use rume_data::persistence::backend::fuzz_support::fuzz_validate_sql_validators;

fn has_top_level_tx_control(sql: &str) -> bool {
    let upper = sql.trim_start().to_ascii_uppercase();
    upper.starts_with("COMMIT") || upper.starts_with("ROLLBACK")
}

fuzz_target!(|data: &[u8]| {
    let Ok(sql) = std::str::from_utf8(data) else {
        return;
    };
    let expected_params = data.first().copied().unwrap_or(0) as usize % 16;
    let (managed_ok, sqlite_ok) = fuzz_validate_sql_validators(sql, expected_params);

    if has_top_level_tx_control(sql) {
        assert!(
            !managed_ok,
            "top-level COMMIT/ROLLBACK must be rejected: {sql:?}"
        );
    }

    // `?` placeholders outside quotes are counted by the validator: a statement
    // made only of `?` markers must reject every count that is not exact.
    if sql.chars().all(|c| c == '?' || c.is_whitespace()) {
        let markers = sql.matches('?').count();
        assert_eq!(
            sqlite_ok,
            markers == expected_params,
            "placeholder count must be enforced for {sql:?}"
        );
    }
});
