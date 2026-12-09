//! Inspect the application manifest for `rume inspect`.
//!
//! Boots the application in `Inspect` mode with `RUME_INSPECT=manifest` and
//! prints the versioned, redacted manifest (or one of its sections) as JSON.
//! The manifest is produced by `rume-manifest` from the same runtime
//! registries the application uses, so no source parsing is involved.

use std::process::Command;

use rume::manifest::{Manifest, ManifestSection};

const START_TAG: &str = "__RUME_MANIFEST_JSON_START__";
const END_TAG: &str = "__RUME_MANIFEST_JSON_END__";

pub fn run(bin: Option<&str>, section: Option<&str>, compact: bool) {
    let section = match section {
        Some(raw) => match raw.parse::<ManifestSection>() {
            Ok(section) => Some(section),
            Err(err) => {
                eprintln!("error: {err}");
                std::process::exit(2);
            }
        },
        None => None,
    };

    let manifest = load_manifest(bin);

    let value = match section {
        Some(section) => match manifest.section_json(section) {
            Ok(value) => value,
            Err(err) => {
                eprintln!("error: failed to project manifest section: {err}");
                std::process::exit(1);
            }
        },
        None => match serde_json::to_value(&manifest) {
            Ok(value) => value,
            Err(err) => {
                eprintln!("error: failed to serialize manifest: {err}");
                std::process::exit(1);
            }
        },
    };

    let rendered = if compact {
        serde_json::to_string(&value)
    } else {
        serde_json::to_string_pretty(&value)
    };
    match rendered {
        Ok(rendered) => println!("{rendered}"),
        Err(err) => {
            eprintln!("error: failed to render manifest JSON: {err}");
            std::process::exit(1);
        }
    }
}

/// Boots the application in Inspect mode and returns its parsed manifest.
///
/// Shared by `rume inspect` and `rume mcp` so both speak the exact same
/// tagged-stdout protocol.
pub(crate) fn load_manifest(bin: Option<&str>) -> Manifest {
    match try_load_manifest(bin) {
        Ok(manifest) => manifest,
        Err(err) => {
            eprintln!("error: {err}");
            std::process::exit(1);
        }
    }
}

/// Fallible variant of [`load_manifest`] for callers that can degrade
/// gracefully (for example `rume doctor` falling back to source parsing when
/// the application binary is not built yet).
pub(crate) fn try_load_manifest(bin: Option<&str>) -> Result<Manifest, String> {
    let stdout = run_inspect(bin, "manifest", "--rume-inspect=manifest")?;
    parse_manifest_json(&stdout)
}

/// A manifest plus the OpenAPI spec, captured from one application boot.
pub(crate) struct InspectBundle {
    /// The application manifest.
    pub manifest: Manifest,
    /// The OpenAPI spec, when the application exposes one.
    pub openapi: Option<serde_json::Value>,
}

/// Loads the manifest and OpenAPI spec by booting the application once.
///
/// A `None` OpenAPI spec is not an error: the manifest is still usable and
/// OpenAPI is an optional capability for `rume mcp`.
pub(crate) fn try_load_bundle(bin: Option<&str>) -> Result<InspectBundle, String> {
    let stdout = run_inspect(bin, "bundle", "--rume-inspect=bundle")?;
    let manifest = parse_manifest_json(&stdout)?;
    let openapi = crate::commands::openapi::parse_openapi_json(&stdout).ok();
    Ok(InspectBundle { manifest, openapi })
}

/// Boots the application in inspect mode and returns its raw stdout.
fn run_inspect(bin: Option<&str>, mode: &str, flag: &str) -> Result<String, String> {
    let mut args = vec!["run", "--quiet"];
    if let Some(bin) = bin {
        args.push("--bin");
        args.push(bin);
    }
    args.extend(["--", flag]);

    let output = Command::new("cargo")
        .args(&args)
        .env("RUME_INSPECT", mode)
        .output()
        .map_err(|err| format!("failed to execute cargo to inspect the application: {err}"))?;

    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr);
        let stdout = String::from_utf8_lossy(&output.stdout);
        return Err(format!(
            "failed to inspect the application.\n{stderr}\n{stdout}"
        ));
    }

    Ok(String::from_utf8_lossy(&output.stdout).into_owned())
}

pub(crate) fn parse_manifest_json(stdout: &str) -> Result<Manifest, String> {
    let json = stdout
        .find(START_TAG)
        .and_then(|start| {
            let after_start = &stdout[start + START_TAG.len()..];
            after_start
                .find(END_TAG)
                .map(|end| after_start[..end].trim())
        })
        .ok_or_else(|| {
            format!("application did not produce manifest inspection metadata.\n{stdout}")
        })?;

    Manifest::from_json(json).map_err(|err| format!("failed to parse manifest JSON: {err}"))
}

#[cfg(test)]
mod tests {
    use super::*;
    use rume::manifest::{ManifestBuilder, ProjectInfo, RouteEntry};

    #[test]
    fn parse_manifest_json_extracts_tagged_payload() {
        let manifest = ManifestBuilder::new(ProjectInfo::new("test-app"))
            .route(RouteEntry::new("GET", "/health"))
            .build()
            .expect("valid manifest");
        let json = manifest.to_json().expect("json");
        let stdout = format!("booting...\n{START_TAG}\n{json}\n{END_TAG}\ndone");

        let parsed = parse_manifest_json(&stdout).expect("tagged payload");
        assert_eq!(parsed, manifest);
    }

    #[test]
    fn parse_manifest_json_rejects_missing_tags() {
        let err = parse_manifest_json("no tags here").expect_err("must fail");
        assert!(err.contains("did not produce manifest"));
    }
}
