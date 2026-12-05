use serde::Serialize;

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
            let entries: Vec<(&str, &str, &str, bool)> = resolved
                .entries()
                .map(|(key, entry)| {
                    (
                        key,
                        entry.expose_value(),
                        entry.source(),
                        entry.is_from_file(),
                    )
                })
                .collect();
            let output = build_env_check_output(env_name, entries, all, unredacted);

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

/// Builds the report for `rume env check` from resolved entries.
///
/// Entries are `(key, value, source, from_file)`. File-sourced variables are
/// always listed (sorted by key); process-only variables are listed with
/// `all` or merely counted otherwise.
fn build_env_check_output(
    environment: String,
    entries: Vec<(&str, &str, &str, bool)>,
    all: bool,
    unredacted: bool,
) -> EnvCheckOutput {
    let mut output = EnvCheckOutput {
        environment,
        resolved: Vec::new(),
        process: Vec::new(),
        hidden_count: 0,
    };

    let display = |key: &str, value: &str| {
        if unredacted {
            value.to_string()
        } else {
            rume::env::redact_value(key, value)
        }
    };

    // Why: process-only secrets belong under `--all` (`process`) and
    // `hidden_count`, not `resolved`.
    let mut file_entries: Vec<_> = entries.iter().filter(|entry| entry.3).collect();
    file_entries.sort_by_key(|entry| entry.0);
    for (key, value, source, _) in file_entries {
        output.resolved.push(EnvVarEntry {
            key: key.to_string(),
            value: display(key, value),
            source: source.to_string(),
        });
    }

    if all {
        for (key, value, _, from_file) in entries {
            if from_file {
                continue;
            }
            output.process.push(EnvVarEntry {
                key: key.to_string(),
                value: display(key, value),
                source: "process env".to_string(),
            });
        }
    } else {
        output.hidden_count = entries.iter().filter(|entry| !entry.3).count();
    }

    output
}

#[cfg(test)]
mod tests {
    use super::*;

    fn entries() -> Vec<(&'static str, &'static str, &'static str, bool)> {
        vec![
            ("ZED", "z", ".env", true),
            ("API_TOKEN", "super-secret", ".env.local", true),
            ("ALPHA", "a", ".env", true),
            ("PROCESS_ONLY", "p", "process env", false),
        ]
    }

    #[test]
    fn file_entries_are_sorted_and_redacted_by_default() {
        let out = build_env_check_output("dev".into(), entries(), false, false);
        let keys: Vec<_> = out.resolved.iter().map(|e| e.key.as_str()).collect();
        assert_eq!(keys, ["ALPHA", "API_TOKEN", "ZED"]);
        let token = out.resolved.iter().find(|e| e.key == "API_TOKEN").unwrap();
        assert_ne!(token.value, "super-secret");
        assert_eq!(out.process.len(), 0);
        assert_eq!(out.hidden_count, 1);
    }

    #[test]
    fn all_lists_process_entries_and_unredacted_shows_raw_values() {
        let out = build_env_check_output("dev".into(), entries(), true, true);
        assert_eq!(out.hidden_count, 0);
        assert_eq!(out.process.len(), 1);
        assert_eq!(out.process[0].key, "PROCESS_ONLY");
        assert_eq!(out.process[0].source, "process env");
        let token = out.resolved.iter().find(|e| e.key == "API_TOKEN").unwrap();
        assert_eq!(token.value, "super-secret");
    }

    #[test]
    fn empty_input_yields_an_empty_report() {
        let out = build_env_check_output("prod".into(), Vec::new(), false, false);
        assert!(out.resolved.is_empty());
        assert!(out.process.is_empty());
        assert_eq!(out.hidden_count, 0);
        assert_eq!(out.environment, "prod");
    }
}
