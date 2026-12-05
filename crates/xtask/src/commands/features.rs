use std::path::PathBuf;

use crate::util::{run, workspace_root};

/// Verify isolated backend and optional feature combinations for `rume`.
///
/// The checked feature names are derived from `crates/core/Cargo.toml`'s
/// `[features]` table so a newly added feature is never silently skipped.
pub fn run_features() -> Result<(), Box<dyn std::error::Error>> {
    let core_manifest = core_manifest_path()?;
    let manifest = std::fs::read_to_string(&core_manifest)?;
    let features = parse_core_features(&manifest);

    run(
        "cargo",
        &["check", "-j", "2", "-p", "rume", "--no-default-features"],
    )?;
    for feature in &features {
        run(
            "cargo",
            &[
                "check",
                "-j",
                "2",
                "-p",
                "rume",
                "--no-default-features",
                "--features",
                feature.as_str(),
            ],
        )?;
    }
    run(
        "cargo",
        &["check", "-j", "2", "-p", "rume", "--all-features"],
    )?;
    Ok(())
}

fn core_manifest_path() -> Result<PathBuf, Box<dyn std::error::Error>> {
    Ok(workspace_root()?
        .join("crates")
        .join("core")
        .join("Cargo.toml"))
}

/// Extracts the feature names declared in a Cargo manifest's `[features]` table.
///
/// Handles inline and multi-line arrays, comments, and stops at the next table
/// header. Values are irrelevant here; only the keys are returned in declaration
/// order.
fn parse_core_features(manifest: &str) -> Vec<String> {
    let mut features: Vec<String> = Vec::new();
    let mut in_features = false;
    let mut array_depth = 0usize;

    for raw in manifest.lines() {
        let line = raw.trim();
        if line.is_empty() || line.starts_with('#') {
            continue;
        }

        if array_depth == 0 {
            if line.starts_with('[') {
                in_features = line == "[features]";
                continue;
            }
            if !in_features {
                continue;
            }
            if let Some((key, value)) = line.split_once('=') {
                let key = key.trim();
                if !key.is_empty()
                    && key
                        .chars()
                        .all(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.' | '+'))
                    && !features.iter().any(|existing| existing == key)
                {
                    features.push(key.to_string());
                }
                array_depth = array_depth
                    .saturating_add(value.matches('[').count())
                    .saturating_sub(value.matches(']').count());
            }
        } else {
            array_depth = array_depth
                .saturating_add(line.matches('[').count())
                .saturating_sub(line.matches(']').count());
        }
    }

    features
}

#[cfg(test)]
mod tests {
    use super::parse_core_features;

    #[test]
    fn parses_inline_and_multiline_feature_tables() {
        let manifest = r#"
[package]
name = "rume"

[features]
default = ["sqlite"]
model = ["rume-data/model", "rume-http/model"]
postgres = [
    "rume-data/postgres",
    # a comment inside the array
    "rume-messaging/postgres",
]
views = ["dep:rume-views"]
workflow = ["dep:rume-workflow"]

[dev-dependencies]
tokio = { workspace = true }
"#;

        assert_eq!(
            parse_core_features(manifest),
            ["default", "model", "postgres", "views", "workflow"]
        );
    }

    #[test]
    fn stops_at_the_next_table_and_ignores_comments() {
        let manifest = r#"
# [features]
[features]
# sqlite = ["rume-data/sqlite"]
sqlite = ["rume-data/sqlite"]

[dependencies]
serde = "1"
"#;
        assert_eq!(parse_core_features(manifest), ["sqlite"]);
    }
}
