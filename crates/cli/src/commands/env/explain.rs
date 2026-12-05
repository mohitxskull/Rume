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
    let (display_value, is_secret) = match entry {
        Some(entry) if entry.is_secret() => ("[redacted]".to_string(), true),
        Some(entry) => (
            redact_value(key, entry.as_plain().unwrap_or("")),
            is_secret_key(key),
        ),
        None => {
            if json {
                let err_json = serde_json::json!({
                    "error": format!("environment variable '{key}' is not defined")
                });
                println!(
                    "{}",
                    serde_json::to_string_pretty(&err_json).unwrap_or_default()
                );
            } else {
                eprintln!("error: environment variable '{key}' is not defined");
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
