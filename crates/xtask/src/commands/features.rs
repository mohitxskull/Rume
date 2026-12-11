use std::path::PathBuf;

use crate::util::{run, workspace_root};

/// Verify isolated backend and optional feature combinations for `rume`.
///
/// The checked feature names are derived from `crates/core/Cargo.toml`'s
/// `[features]` table so a newly added feature is never silently skipped.
pub fn run_features() -> Result<(), Box<dyn std::error::Error>> {
    let core_manifest = core_manifest_path()?;
    let manifest = std::fs::read_to_string(&core_manifest)?;
    let features = parse_core_features(&manifest)?;

    run(
        "cargo",
        &[
            "check",
            "-p",
            "rume",
            "--no-default-features",
            "--all-targets",
        ],
    )?;
    for feature in &features {
        run(
            "cargo",
            &[
                "check",
                "-p",
                "rume",
                "--no-default-features",
                "--all-targets",
                "--features",
                feature.as_str(),
            ],
        )?;
    }
    run(
        "cargo",
        &["check", "-p", "rume", "--all-features", "--all-targets"],
    )?;
    // `rume-views` must stay transport-free: the live adapter moved to
    // `rume-realtime`, so there is no `live` feature left to check.
    run(
        "cargo",
        &["check", "-p", "rume-views", "--no-default-features"],
    )?;
    Ok(())
}

fn core_manifest_path() -> Result<PathBuf, Box<dyn std::error::Error>> {
    Ok(workspace_root()?
        .join("crates")
        .join("core")
        .join("Cargo.toml"))
}

/// Extracts the non-`default` feature names from a Cargo manifest.
///
/// Parsed with the workspace `toml` crate rather than a hand-rolled scanner so
/// inline arrays, multi-line arrays, comments, and future syntax are handled by
/// the TOML parser. `default` is skipped: it is checked by the plain
/// `--no-default-features` run and would otherwise duplicate `sqlite`.
fn parse_core_features(manifest: &str) -> Result<Vec<String>, Box<dyn std::error::Error>> {
    let value: toml::Value = toml::from_str(manifest)?;
    let mut features: Vec<String> = value
        .get("features")
        .and_then(toml::Value::as_table)
        .map(|table| {
            table
                .keys()
                .filter(|key| key.as_str() != "default")
                .cloned()
                .collect()
        })
        .unwrap_or_default();
    features.sort();
    Ok(features)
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
            parse_core_features(manifest).unwrap(),
            ["model", "postgres", "views", "workflow"],
            "default is skipped and keys are sorted"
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
        assert_eq!(parse_core_features(manifest).unwrap(), ["sqlite"]);
    }

    #[test]
    fn rejects_invalid_toml() {
        assert!(parse_core_features("[features\nbroken").is_err());
    }
}
