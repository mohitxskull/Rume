#![no_main]

//! Invariants: interpolation output stays bounded, and an injected secret
//! variable value is always removed by the redaction helper.

use std::collections::BTreeMap;

use libfuzzer_sys::fuzz_target;
use rume_foundation::env::interpolation::interpolate_value;
use rume_foundation::env::secrets::redact_diagnostic_text;

const SECRET: &str = "RUME_FUZZ_ENV_SECRET_4c1d";

fuzz_target!(|data: &[u8]| {
    let Ok(text) = std::str::from_utf8(data) else {
        return;
    };
    let mut lines = text.split('\n');
    let input = lines.next().unwrap_or_default();
    let mut vars = BTreeMap::new();
    vars.insert("SECRET".to_string(), SECRET.to_string());
    for line in lines.take(32) {
        if let Some((k, v)) = line.split_once('=')
            && !k.is_empty()
        {
            vars.insert(k.to_string(), v.to_string());
        }
    }

    if let Ok(output) = interpolate_value(input, &vars) {
        assert!(
            output.len() <= 1_048_576,
            "interpolation output must stay bounded"
        );
        let redacted = redact_diagnostic_text(&output, &[SECRET]);
        assert!(
            !redacted.contains(SECRET),
            "secret escaped interpolation redaction"
        );
    }
});
