//! Scaffolding for standalone Rume package crates (`rume package new`).

use std::fs;
use std::path::Path;

use crate::commands::new::resolve_rume_dependency;
use crate::ui::sticker::{Instructions, Sticker};

#[derive(Debug)]
pub enum PackageScaffoldError {
    InvalidName(String),
    AlreadyExists(String),
    Io(std::io::Error),
}

impl std::fmt::Display for PackageScaffoldError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::InvalidName(reason) => write!(f, "invalid package name: {reason}"),
            Self::AlreadyExists(path) => write!(f, "directory '{path}' already exists"),
            Self::Io(err) => write!(f, "{err}"),
        }
    }
}

impl std::error::Error for PackageScaffoldError {}

struct TemplateContext<'a> {
    name: &'a str,
    struct_name: &'a str,
    rume_dependency: &'a str,
}

const TEMPLATES: &[(&str, &str)] = &[
    (
        "Cargo.toml",
        include_str!("../../templates/package/Cargo.toml.tpl"),
    ),
    (
        "src/lib.rs",
        include_str!("../../templates/package/src/lib.rs.tpl"),
    ),
    (
        "README.md",
        include_str!("../../templates/package/README.md.tpl"),
    ),
    (
        ".gitignore",
        include_str!("../../templates/package/.gitignore.tpl"),
    ),
];

pub fn run(name: &str, path_override: Option<&str>, rume_version: Option<&str>) {
    let (rume_dependency, resolved_path) = resolve_rume_dependency(path_override, rume_version);
    let rume_dependency = with_default_features_disabled(&rume_dependency);

    if let Err(err) = run_inner(name, Path::new(name), &rume_dependency) {
        eprintln!("error: {err}");
        std::process::exit(1);
    }

    let mut sticker = Sticker::new();
    sticker.add(&format!("Created package `{name}`"));
    sticker.render();
    println!();

    let mut instructions = Instructions::new();
    instructions.add(&format!("cd {name}"));
    instructions.add("cargo test              # run the scaffolded package test");
    instructions.add("cargo doc --open        # browse the package API");
    instructions.render();

    println!();
    match resolved_path {
        Some(path) => eprintln!(
            "note: this package depends on rume via a local path ({path}). \
             Before publishing, update Cargo.toml to pin a released rume version."
        ),
        None => {
            let version = rume_version.unwrap_or(env!("CARGO_PKG_VERSION"));
            eprintln!("note: this package depends on published rume version {version}.");
        }
    }
}

fn run_inner(name: &str, root: &Path, rume_dependency: &str) -> Result<(), PackageScaffoldError> {
    super::new::validate_name(name).map_err(PackageScaffoldError::InvalidName)?;

    if root.exists() {
        return Err(PackageScaffoldError::AlreadyExists(
            root.display().to_string(),
        ));
    }

    // `root` did not exist before we started, so anything we create below is
    // owned by this command and ours to clean up on failure.
    let result = (|| -> Result<(), PackageScaffoldError> {
        fs::create_dir_all(root.join("src")).map_err(PackageScaffoldError::Io)?;

        let struct_name = to_struct_name(name);
        let context = TemplateContext {
            name,
            struct_name: &struct_name,
            rume_dependency,
        };

        for (relative_path, template) in TEMPLATES {
            let rendered = render(template, &context);
            write_file(&root.join(relative_path), &rendered)?;
        }

        Ok(())
    })();

    if result.is_err() {
        let _ = fs::remove_dir_all(root);
    }

    result
}

/// Renders a Rume dependency with default features disabled.
///
/// Packages opt into exactly the capabilities they need; enabling Rume's
/// defaults (such as the SQLite backend) would leak an application's choices
/// into every consumer.
fn with_default_features_disabled(rume_dependency: &str) -> String {
    if let Some(prefix) = rume_dependency.strip_suffix(" }") {
        format!("{prefix}, default-features = false }}")
    } else if let Some(version) = rume_dependency
        .strip_prefix("rume = \"")
        .and_then(|s| s.strip_suffix('"'))
    {
        format!("rume = {{ version = \"{version}\", default-features = false }}")
    } else {
        rume_dependency.to_string()
    }
}

/// Converts a crate name such as `rume-billing` into `RumeBilling`.
fn to_struct_name(name: &str) -> String {
    let mut out = String::new();
    for part in name.split(['-', '_']).filter(|part| !part.is_empty()) {
        let mut chars = part.chars();
        let Some(first) = chars.next() else {
            continue;
        };
        if first.is_ascii_digit() {
            out.push('_');
        }
        out.push(first.to_ascii_uppercase());
        out.extend(chars);
    }
    if out.is_empty() {
        "Package".to_string()
    } else {
        out
    }
}

fn render(template: &str, context: &TemplateContext<'_>) -> String {
    template
        .replace("{{name}}", context.name)
        .replace("{{struct_name}}", context.struct_name)
        .replace("{{rume_dependency}}", context.rume_dependency)
}

fn write_file(path: &Path, content: &str) -> Result<(), PackageScaffoldError> {
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent).map_err(PackageScaffoldError::Io)?;
    }
    fs::write(path, content).map_err(PackageScaffoldError::Io)
}

#[cfg(test)]
mod tests {
    use super::*;

    const DEP: &str = "rume = { version = \"0.1.0\", default-features = false }";

    fn temp_root(name: &str) -> (tempfile::TempDir, std::path::PathBuf) {
        let dir = tempfile::tempdir().expect("temp dir");
        let root = dir.path().join(name);
        (dir, root)
    }

    #[test]
    fn scaffolds_expected_files_and_contents() {
        let (_dir, root) = temp_root("rume-billing");

        run_inner("rume-billing", &root, DEP).expect("scaffold package");

        for relative in ["Cargo.toml", "src/lib.rs", "README.md", ".gitignore"] {
            assert!(
                root.join(relative).is_file(),
                "expected {relative} to be scaffolded"
            );
        }

        let cargo = fs::read_to_string(root.join("Cargo.toml")).expect("Cargo.toml");
        assert!(cargo.contains("name = \"rume-billing\""));
        assert!(cargo.contains("default-features = false"));
        assert!(
            !cargo.contains("/home/"),
            "scaffolded Cargo.toml must not embed absolute local paths:\n{cargo}"
        );

        let lib = fs::read_to_string(root.join("src/lib.rs")).expect("lib.rs");
        assert!(lib.contains("impl RumePackage for RumeBilling"));
        assert!(lib.contains("fn register"));
        assert!(lib.contains("registrar.health_check(RumeBillingHealth)"));
        assert!(lib.contains("mod tests"));
        assert!(lib.contains("rume::app::package"));

        let readme = fs::read_to_string(root.join("README.md")).expect("README.md");
        assert!(readme.contains("# rume-billing"));
        assert!(readme.contains("RumeBilling::new()"));

        let gitignore = fs::read_to_string(root.join(".gitignore")).expect(".gitignore");
        assert!(gitignore.contains("/target"));
    }

    #[test]
    fn scaffolded_sources_parse_as_rust_and_toml() {
        let (_dir, root) = temp_root("rume-billing");
        run_inner("rume-billing", &root, DEP).expect("scaffold package");

        let lib = fs::read_to_string(root.join("src/lib.rs")).expect("lib.rs");
        syn::parse_file(&lib).expect("scaffolded lib.rs must be valid Rust");

        let cargo = fs::read_to_string(root.join("Cargo.toml")).expect("Cargo.toml");
        let manifest: toml::Value =
            toml::from_str(&cargo).expect("scaffolded Cargo.toml is valid TOML");
        assert_eq!(manifest["package"]["name"].as_str(), Some("rume-billing"));
        assert_eq!(
            manifest["dependencies"]["rume"]["default-features"].as_bool(),
            Some(false)
        );
    }

    #[test]
    fn rejects_invalid_names() {
        for name in ["", "demo app", "demo/app", "2fa", "type", "-app"] {
            let (_dir, root) = temp_root("output");
            let err = run_inner(name, &root, DEP).expect_err("invalid name must be rejected");
            assert!(
                matches!(err, PackageScaffoldError::InvalidName(_)),
                "name {name:?} should be rejected as invalid, got {err:?}"
            );
            assert!(!root.exists(), "invalid names must not create output");
        }
    }

    #[test]
    fn refuses_to_overwrite_existing_directory() {
        let (_dir, root) = temp_root("existing");
        fs::create_dir_all(&root).expect("create existing dir");
        fs::write(root.join("keep.txt"), "original contents").expect("write keep.txt");

        let err = run_inner("existing", &root, DEP).expect_err("existing directory must fail");
        assert!(matches!(err, PackageScaffoldError::AlreadyExists(_)));
        assert_eq!(
            fs::read_to_string(root.join("keep.txt")).expect("keep.txt"),
            "original contents"
        );
    }

    #[test]
    fn disables_default_features_for_both_dependency_forms() {
        assert_eq!(
            with_default_features_disabled("rume = \"0.1.0\""),
            "rume = { version = \"0.1.0\", default-features = false }"
        );
        assert_eq!(
            with_default_features_disabled(
                "rume = { version = \"0.1.0\", path = \"../crates/core\" }"
            ),
            "rume = { version = \"0.1.0\", path = \"../crates/core\", default-features = false }"
        );
    }

    #[test]
    fn struct_names_are_valid_rust_identifiers() {
        assert_eq!(to_struct_name("rume-billing"), "RumeBilling");
        assert_eq!(to_struct_name("rume_billing"), "RumeBilling");
        assert_eq!(to_struct_name("_1"), "_1");
        assert_eq!(to_struct_name("a"), "A");
    }
}
