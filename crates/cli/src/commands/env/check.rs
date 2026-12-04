use serde::Serialize;
use std::collections::BTreeSet;

#[derive(Serialize)]
struct EnvCheckOutput {
    environment: String,
    resolved: Vec<EnvVarEntry>,
    process: Vec<EnvVarEntry>,
    hidden_count: usize,
}

#[derive(Serialize)]
struct EnvVarEntry {
    key: String,
    value: String,
    source: String,
}

pub fn run(all: bool, unredacted: bool, format: &str) {
    let env_name = rume::env::resolve_env_name();

    match rume::env::ResolvedEnv::load() {
        Ok(resolved) => {
            let mut output = EnvCheckOutput {
                environment: env_name,
                resolved: Vec::new(),
                process: Vec::new(),
                hidden_count: 0,
            };

            // Collect all file-sourced keys (both plain and secret).
            // Why: process-only secrets belong under `--all` (`process`) and
            // `hidden_count`, not `resolved`.
            let file_keys: BTreeSet<String> = resolved.file_keys().map(str::to_string).collect();

            for key in file_keys {
                let value = resolved.expose_value(&key).unwrap_or("");
                let source = resolved.source(&key).unwrap_or("unknown");
                let display = if unredacted {
                    value.to_string()
                } else {
                    rume::env::redact_value(&key, value)
                };
                output.resolved.push(EnvVarEntry {
                    key,
                    value: display,
                    source: source.to_string(),
                });
            }

            if all {
                // Show process-env-only variables (not from .env files).
                for (key, entry) in resolved.entries() {
                    if entry.is_from_file() {
                        continue;
                    }
                    let value = entry.expose_value();
                    let display = if unredacted {
                        value.to_string()
                    } else {
                        rume::env::redact_value(key, value)
                    };
                    output.process.push(EnvVarEntry {
                        key: key.to_string(),
                        value: display,
                        source: "process env".to_string(),
                    });
                }
            } else {
                output.hidden_count = resolved
                    .entries()
                    .filter(|(_, entry)| !entry.is_from_file())
                    .count();
            }

            match format {
                "json" => {
                    println!(
                        "{}",
                        serde_json::to_string_pretty(&output).unwrap_or_default()
                    );
                }
                _ => {
                    println!("environment: {}", output.environment);

                    if output.resolved.is_empty() && output.process.is_empty() && !all {
                        println!("(no environment variables resolved from .env files)");
                    }

                    if !output.resolved.is_empty() {
                        use crate::ui::table::TableBuilder;
                        println!("resolved environment:");
                        let mut table = TableBuilder::new();
                        table.head(&["Variable", "Value", "Source"]);
                        for entry in &output.resolved {
                            table.row(&[&entry.key, &entry.value, &entry.source]);
                        }
                        table.render();
                    }

                    if all && !output.process.is_empty() {
                        println!("process environment:");
                        for entry in &output.process {
                            println!("  {}={}  (process env)", entry.key, entry.value);
                        }
                    }

                    if output.hidden_count > 0 {
                        println!(
                            "\n  {} process environment variable(s) hidden. \
                             Use `rume env check --all` to show them.",
                            output.hidden_count
                        );
                    }
                }
            }
        }
        Err(err) => {
            if format == "json" {
                let err_json = serde_json::json!({"error": err.to_string()});
                println!(
                    "{}",
                    serde_json::to_string_pretty(&err_json).unwrap_or_default()
                );
            } else {
                eprintln!("error: {err}");
            }
            std::process::exit(1);
        }
    }
}
