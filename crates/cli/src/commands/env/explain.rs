//! Explain how a single environment variable was resolved.
//!
//! Shows the resolved value (redacted if secret), source, and provenance
//! for a given environment variable key.

use rume::env::{ResolvedEnv, is_secret_key, redact_value};

pub fn run(key: &str, json: bool) {
    let resolved = match ResolvedEnv::load() {
        Ok(r) => r,
        Err(err) => {
            if json {
                let err_json = serde_json::json!({ "error": err.to_string() });
                println!(
                    "{}",
                    serde_json::to_string_pretty(&err_json).unwrap_or_default()
                );
            } else {
                eprintln!("error: failed to load environment: {err}");
            }
            std::process::exit(1);
        }
    };

    // Look up the entry without exposing secret plaintext, so raw secret values
    // never flow into CLI stdout/JSON output.
    let entry = resolved.entry(key);
    let (display_value, is_secret) = match describe_entry(key, entry.map(|entry| entry.as_plain()))
    {
        Ok(described) => described,
        Err(message) => {
            if json {
                let err_json = serde_json::json!({ "error": message });
                println!(
                    "{}",
                    serde_json::to_string_pretty(&err_json).unwrap_or_default()
                );
            } else {
                eprintln!("error: {message}");
                eprintln!("hint: check your .env files or process environment");
            }
            std::process::exit(1);
        }
    };

    let source = resolved.source(key).unwrap_or("unknown");
    let from_file = resolved.is_from_file(key);
    let source_type = if from_file { "env file" } else { "process env" };

    if json {
        let out = serde_json::json!({
            "key": key,
            "value": display_value,
            "is_secret": is_secret,
            "source": source,
            "source_type": source_type,
        });
        println!("{}", serde_json::to_string_pretty(&out).unwrap_or_default());
        return;
    }

    println!("KEY: {key}");
    println!("Resolved value: {display_value}");
    println!("Type: string");
    println!("Status: Valid");
    println!();
    println!("Sources:");
    println!(
        "  {}: {}  ({})",
        source,
        rume::util::truncate(&display_value, 60),
        source_type
    );
    if !from_file {
        println!("  (not set in any .env file)");
    }
    println!();
    println!("Winning source:");
    println!("  {}", source);
    println!();
    println!("Precedence:");
    println!("  Highest priority wins.");
    if is_secret {
        println!();
        println!("Note: this value is treated as a secret and is redacted in output.");
    }
}

/// Maps a resolved entry to its safe display value and secret flag.
///
/// The caller only ever passes [`EnvEntry::as_plain`], so a secret's plaintext
/// cannot reach this command in the first place. A plain value stored under a
/// secret-looking key is still redacted and flagged.
fn describe_entry(key: &str, entry: Option<Option<&str>>) -> Result<(String, bool), String> {
    match entry {
        Some(None) => Ok(("[redacted]".to_string(), true)),
        Some(Some(value)) => Ok((redact_value(key, value), is_secret_key(key))),
        None => Err(format!("environment variable '{key}' is not defined")),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn secret_entries_never_expose_plaintext() {
        assert_eq!(
            describe_entry("DB_PASSWORD", Some(None)),
            Ok(("[redacted]".to_string(), true))
        );
    }

    #[test]
    fn plain_values_under_secret_keys_are_still_redacted_and_flagged() {
        let (value, secret) = describe_entry("API_TOKEN", Some(Some("abc123"))).unwrap();
        assert_ne!(value, "abc123");
        assert!(secret);
    }

    #[test]
    fn ordinary_values_pass_through_unflagged() {
        assert_eq!(
            describe_entry("HOST", Some(Some("localhost"))),
            Ok(("localhost".to_string(), false))
        );
    }

    #[test]
    fn missing_entries_report_the_key() {
        let err = describe_entry("MISSING", None).unwrap_err();
        assert!(err.contains("MISSING"));
    }
}
