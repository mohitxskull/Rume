#![no_main]

//! Invariants: SQL identifiers and tenant names containing quotes, semicolons,
//! NUL, or path separators are always rejected.

use libfuzzer_sys::fuzz_target;
use rume_data::persistence::{validate_sql_identifier, validate_tenant_id};

fuzz_target!(|data: &[u8]| {
    let Ok(input) = std::str::from_utf8(data) else {
        return;
    };

    for bad in ["a;b", "a\"b", "a'b", "a\0b", "a.b", "1abc", ""] {
        assert!(
            validate_sql_identifier(bad).is_err(),
            "{bad:?} must be rejected as a SQL identifier"
        );
    }
    let _ = validate_sql_identifier(input);

    for bad in ["a/b", "a b", "", "a;b"] {
        assert!(
            validate_tenant_id(bad).is_err(),
            "{bad:?} must be rejected as a tenant id"
        );
    }
    let _ = validate_tenant_id(input);
});
