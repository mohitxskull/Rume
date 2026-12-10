//! Scaffolding and verification for standalone Rume package crates
//! (`rume package new`, `rume package test`).

use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;

use crate::commands::new::resolve_rume_dependency;
use crate::commands::sql_lint::LintSeverity;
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
    rume_dev_dependency: &'a str,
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
        // The scaffolded package test uses `rume`'s `testing` helpers.
        let rume_dev_dependency = crate::commands::new::render_dev_rume_dependency(rume_dependency);
        let context = TemplateContext {
            name,
            struct_name: &struct_name,
            rume_dependency,
            rume_dev_dependency: &rume_dev_dependency,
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
        .replace("{{rume_dev_dependency}}", context.rume_dev_dependency)
}

fn write_file(path: &Path, content: &str) -> Result<(), PackageScaffoldError> {
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent).map_err(PackageScaffoldError::Io)?;
    }
    fs::write(path, content).map_err(PackageScaffoldError::Io)
}

/// Rume version this CLI was built with.
const LOCAL_RUME_VERSION: &str = env!("CARGO_PKG_VERSION");

/// The package's declared `rume` dependency, normalized from every supported
/// `Cargo.toml` form (version string, table, or `workspace = true`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct RumeDependency {
    pub(crate) version: Option<String>,
    pub(crate) path: Option<String>,
}

/// Result of checking the declared requirement against the CLI's Rume version.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum VersionCheck {
    /// A local path dependency: always accepted; any version is advisory.
    Path { path: String },
    /// A semver requirement that matched the CLI's Rume version.
    Matched { requirement: String },
    /// No version or path was declared (for example a git-only dependency).
    Unconstrained,
}

#[derive(Debug)]
pub(crate) enum PackageTestError {
    MissingManifest(PathBuf),
    InvalidManifest {
        path: PathBuf,
        message: String,
    },
    MissingRumeDependency(PathBuf),
    WorkspaceManifestNotFound(PathBuf),
    MissingWorkspaceRumeDependency(PathBuf),
    InvalidRumeDependency {
        path: PathBuf,
        message: String,
    },
    InvalidVersionRequirement {
        requirement: String,
        message: String,
    },
    VersionMismatch {
        required: String,
        local: String,
    },
    Command(String),
}

impl std::fmt::Display for PackageTestError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::MissingManifest(root) => write!(
                f,
                "no Cargo.toml found in '{}' (run this from a package crate or pass --path)",
                display_path(root)
            ),
            Self::InvalidManifest { path, message } => {
                write!(f, "invalid manifest '{}': {message}", display_path(path))
            }
            Self::MissingRumeDependency(path) => write!(
                f,
                "'{}' does not declare a `rume` dependency (add `rume` to [dependencies])",
                display_path(path)
            ),
            Self::WorkspaceManifestNotFound(path) => write!(
                f,
                "'{}' uses `rume = {{ workspace = true }}` but no workspace Cargo.toml was found",
                display_path(path)
            ),
            Self::MissingWorkspaceRumeDependency(path) => write!(
                f,
                "workspace manifest '{}' does not define `rume` in [workspace.dependencies]",
                display_path(path)
            ),
            Self::InvalidRumeDependency { path, message } => write!(
                f,
                "invalid `rume` dependency in '{}': {message}",
                display_path(path)
            ),
            Self::InvalidVersionRequirement {
                requirement,
                message,
            } => write!(
                f,
                "invalid `rume` version requirement '{requirement}': {message}"
            ),
            Self::VersionMismatch { required, local } => write!(
                f,
                "package requires rume '{required}', but this CLI is rume '{local}' \
                 (update the package's Cargo.toml or use a matching rume CLI)"
            ),
            Self::Command(message) => f.write_str(message),
        }
    }
}

impl std::error::Error for PackageTestError {}

/// Process outcome of one external command.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct CommandOutcome {
    pub(crate) success: bool,
    pub(crate) code: Option<i32>,
}

/// Advisory result of the package migration lint.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub(crate) struct MigrationsReport {
    pub(crate) files: usize,
    pub(crate) errors: usize,
    pub(crate) warnings: usize,
    pub(crate) error: Option<String>,
}

/// Side effects of `rume package test`, kept behind a trait so unit tests never
/// spawn nested cargo builds.
pub(crate) trait PackageTestRunner {
    fn cargo_test(
        &self,
        root: &Path,
        bin: Option<&str>,
        no_run: bool,
    ) -> Result<CommandOutcome, String>;

    fn migrations_check(&self, migrations: &Path) -> Result<MigrationsReport, String>;

    fn smoke_app(
        &self,
        package_root: &Path,
        dependency: &RumeDependency,
        no_run: bool,
    ) -> Result<CommandOutcome, String>;
}

struct ProcessRunner;

impl PackageTestRunner for ProcessRunner {
    fn cargo_test(
        &self,
        root: &Path,
        bin: Option<&str>,
        no_run: bool,
    ) -> Result<CommandOutcome, String> {
        let mut command = Command::new("cargo");
        command.arg("test").current_dir(root);
        if let Some(bin) = bin {
            command.args(["--bin", bin]);
        }
        if no_run {
            command.arg("--no-run");
        }
        let status = command
            .status()
            .map_err(|err| format!("failed to execute `cargo test`: {err}"))?;
        Ok(CommandOutcome {
            success: status.success(),
            code: status.code(),
        })
    }

    fn migrations_check(&self, migrations: &Path) -> Result<MigrationsReport, String> {
        // Why: `rume sql:check --path migrations --production` runs this exact
        // `sqlparser` validation and production lint set, but exits the process on
        // failure. The package check is advisory, so call the shared lint directly
        // instead of spawning a child (which also keeps it working outside an app).
        match crate::commands::sql_check::lint_path(migrations, None) {
            Ok(findings) => {
                let files = findings
                    .iter()
                    .map(|(path, _)| path)
                    .collect::<std::collections::BTreeSet<_>>()
                    .len();
                let errors = findings
                    .iter()
                    .filter(|(_, lint)| lint.severity == LintSeverity::Error)
                    .count();
                Ok(MigrationsReport {
                    files,
                    errors,
                    warnings: findings.len() - errors,
                    error: None,
                })
            }
            Err(message) => Ok(MigrationsReport {
                files: 0,
                errors: 0,
                warnings: 0,
                error: Some(message),
            }),
        }
    }

    fn smoke_app(
        &self,
        package_root: &Path,
        dependency: &RumeDependency,
        no_run: bool,
    ) -> Result<CommandOutcome, String> {
        let package_root = package_root
            .canonicalize()
            .map_err(|err| format!("failed to resolve package path: {err}"))?;

        if !has_package_entry_point(&package_root) {
            return Err(
                "no `pub fn package()` entry point in src/ (add one to enable the smoke test)"
                    .to_string(),
            );
        }

        let package_name = package_crate_name(&package_root)?;
        let app = tempfile::TempDir::new()
            .map_err(|err| format!("failed to create temporary app: {err}"))?;
        write_smoke_app(app.path(), &package_root, &package_name, dependency)?;

        let mut command = Command::new("cargo");
        command
            .arg("test")
            .current_dir(app.path())
            // Reuse the package's dependency artifacts instead of a cold target.
            .env("CARGO_TARGET_DIR", package_root.join("target"));
        if no_run {
            command.arg("--no-run");
        }

        let status = command
            .status()
            .map_err(|err| format!("failed to execute the ephemeral app: {err}"))?;
        Ok(CommandOutcome {
            success: status.success(),
            code: status.code(),
        })
    }
}

/// Whether any Rust source under `src/` exports the smoke-test entry point.
pub(crate) fn has_package_entry_point(package_root: &Path) -> bool {
    walkdir::WalkDir::new(package_root.join("src"))
        .into_iter()
        .filter_map(Result::ok)
        .filter(|entry| {
            entry.file_type().is_file()
                && entry.path().extension().and_then(|ext| ext.to_str()) == Some("rs")
        })
        .any(|entry| {
            fs::read_to_string(entry.path())
                .map(|source| source.contains("pub fn package"))
                .unwrap_or(false)
        })
}

fn package_crate_name(package_root: &Path) -> Result<String, String> {
    let manifest = read_manifest(&package_root.join("Cargo.toml"))
        .map_err(|err| format!("failed to read package manifest: {err}"))?;
    manifest
        .get("package")
        .and_then(|package| package.get("name"))
        .and_then(toml::Value::as_str)
        .map(str::to_string)
        .ok_or_else(|| "package manifest has no [package].name".to_string())
}

fn toml_string(value: &str) -> String {
    format!("\"{}\"", value.replace('\\', "\\\\").replace('"', "\\\""))
}

/// Writes an ephemeral app that boots the package through `rume-testing`'s
/// builder path and runs its health checks.
pub(crate) fn write_smoke_app(
    app_root: &Path,
    package_root: &Path,
    package_name: &str,
    dependency: &RumeDependency,
) -> Result<(), String> {
    fs::create_dir_all(app_root.join("src"))
        .map_err(|err| format!("failed to create app source dir: {err}"))?;

    let rume_dependency = match (&dependency.path, &dependency.version) {
        (Some(path), _) => format!(
            "rume = {{ path = {}, features = [\"testing\", \"sqlite\"] }}",
            toml_string(path)
        ),
        (None, Some(version)) => format!(
            "rume = {{ version = {}, features = [\"testing\", \"sqlite\"] }}",
            toml_string(version)
        ),
        (None, None) => format!(
            "rume = {{ version = {}, features = [\"testing\", \"sqlite\"] }}",
            toml_string(env!("CARGO_PKG_VERSION"))
        ),
    };

    let manifest = format!(
        "[package]\nname = \"rume-package-smoke\"\nversion = \"0.0.0\"\nedition = \"2024\"\npublish = false\n\n[dependencies]\n{rume_dependency}\n{} = {{ path = {} }}\ntokio = {{ version = \"1\", features = [\"macros\", \"rt\"] }}\n",
        package_name,
        toml_string(&package_root.display().to_string())
    );
    fs::write(app_root.join("Cargo.toml"), manifest)
        .map_err(|err| format!("failed to write app manifest: {err}"))?;

    let ident = package_name.replace('-', "_");
    let source = format!(
        r#"#[tokio::test]
async fn package_boots() {{
    let parts = rume::Rume::new()
        .package({ident}::package())
        .into_test_parts()
        .expect("package app builds");

    let report = parts.ctx.health_checks.run().await;
    assert!(
        report.is_healthy,
        "package health checks must be healthy: {{report:?}}"
    );
}}
"#
    );
    fs::write(app_root.join("src/lib.rs"), source)
        .map_err(|err| format!("failed to write app source: {err}"))
}

/// Outcome of the ephemeral-app smoke test.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum SmokeReport {
    Ran(CommandOutcome),
    Skipped(String),
}

/// Everything `rume package test` learned and did for one package.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct PackageTestReport {
    pub(crate) root: PathBuf,
    pub(crate) version: VersionCheck,
    pub(crate) test: CommandOutcome,
    pub(crate) migrations: Option<MigrationsReport>,
    pub(crate) smoke: SmokeReport,
}

pub fn run_test(path: Option<&str>, bin: Option<&str>, no_run: bool) {
    let root = path
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from("."));
    match execute_test(&ProcessRunner, &root, bin, no_run) {
        Ok(report) => {
            print_test_report(&report, no_run);
            let smoke_failed =
                matches!(&report.smoke, SmokeReport::Ran(outcome) if !outcome.success);
            if !report.test.success || smoke_failed {
                let code = match &report.smoke {
                    SmokeReport::Ran(outcome) if !outcome.success => outcome.code,
                    _ => report.test.code,
                };
                std::process::exit(code.unwrap_or(1));
            }
        }
        Err(err) => {
            eprintln!("error: {err}");
            std::process::exit(1);
        }
    }
}

/// Validates the package manifest and runs its tests through `runner`.
pub(crate) fn execute_test(
    runner: &dyn PackageTestRunner,
    root: &Path,
    bin: Option<&str>,
    no_run: bool,
) -> Result<PackageTestReport, PackageTestError> {
    let dependency = load_rume_dependency(root)?;

    let version = match (&dependency.path, &dependency.version) {
        // A path dependency tracks the local checkout, so its version is advisory.
        (Some(path), _) => VersionCheck::Path { path: path.clone() },
        (None, Some(requirement)) => match rume_version_matches(requirement, LOCAL_RUME_VERSION) {
            Ok(true) => VersionCheck::Matched {
                requirement: requirement.clone(),
            },
            Ok(false) => {
                return Err(PackageTestError::VersionMismatch {
                    required: requirement.clone(),
                    local: LOCAL_RUME_VERSION.to_string(),
                });
            }
            Err(message) => {
                return Err(PackageTestError::InvalidVersionRequirement {
                    requirement: requirement.clone(),
                    message,
                });
            }
        },
        (None, None) => VersionCheck::Unconstrained,
    };

    let test = runner
        .cargo_test(root, bin, no_run)
        .map_err(PackageTestError::Command)?;

    let migrations_path = root.join("migrations");
    let migrations = if test.success && migrations_path.is_dir() {
        Some(
            runner
                .migrations_check(&migrations_path)
                .unwrap_or_else(|message| MigrationsReport {
                    files: 0,
                    errors: 0,
                    warnings: 0,
                    error: Some(message),
                }),
        )
    } else {
        None
    };

    let smoke = if test.success {
        match runner.smoke_app(root, &dependency, no_run) {
            Ok(outcome) => SmokeReport::Ran(outcome),
            Err(reason) => SmokeReport::Skipped(reason),
        }
    } else {
        SmokeReport::Skipped("package tests failed".to_string())
    };

    Ok(PackageTestReport {
        root: root.to_path_buf(),
        version,
        test,
        migrations,
        smoke,
    })
}

fn print_test_report(report: &PackageTestReport, no_run: bool) {
    println!("Package test");
    println!("  root: {}", display_path(&report.root));
    match &report.version {
        VersionCheck::Path { path } => {
            println!("  rume dependency: local path '{path}' (accepted)");
        }
        VersionCheck::Matched { requirement } => {
            println!("  rume dependency: '{requirement}' matches rume {LOCAL_RUME_VERSION}");
        }
        VersionCheck::Unconstrained => {
            println!("  rume dependency: no version requirement declared (accepted)");
        }
    }

    let action = if no_run {
        "cargo test --no-run"
    } else {
        "cargo test"
    };
    if report.test.success {
        println!("  {action}: passed");
    } else {
        println!(
            "  {action}: failed (exit code {})",
            report
                .test
                .code
                .map_or_else(|| "signal".to_string(), |code| code.to_string())
        );
    }

    match &report.migrations {
        None => println!("  migrations: no migrations directory (skipped)"),
        Some(migrations) => {
            if let Some(error) = &migrations.error {
                println!("  migrations: advisory check could not run: {error}");
            } else if migrations.errors == 0 {
                println!(
                    "  migrations: {} file(s) clean ({} warning(s))",
                    migrations.files, migrations.warnings
                );
            } else {
                println!(
                    "  migrations: {} error(s), {} warning(s) across {} file(s) (advisory)",
                    migrations.errors, migrations.warnings, migrations.files
                );
            }
        }
    }

    match &report.smoke {
        SmokeReport::Ran(outcome) if outcome.success => {
            println!("  ephemeral app: package booted and health checks passed");
        }
        SmokeReport::Ran(outcome) => println!(
            "  ephemeral app: failed (exit code {})",
            outcome
                .code
                .map_or_else(|| "signal".to_string(), |code| code.to_string())
        ),
        SmokeReport::Skipped(reason) => println!("  ephemeral app: skipped ({reason})"),
    }

    if report.test.success {
        if no_run {
            println!("Package test build passed.");
        } else {
            println!("Package tests passed.");
        }
    }
}

/// Reads the package's `rume` dependency, resolving `workspace = true` forms.
pub(crate) fn load_rume_dependency(root: &Path) -> Result<RumeDependency, PackageTestError> {
    let manifest_path = root.join("Cargo.toml");
    if !manifest_path.is_file() {
        return Err(PackageTestError::MissingManifest(root.to_path_buf()));
    }
    let manifest = read_manifest(&manifest_path)?;
    rume_dependency_from_manifest(&manifest, &manifest_path)?
        .ok_or(PackageTestError::MissingRumeDependency(manifest_path))
}

fn read_manifest(path: &Path) -> Result<toml::Value, PackageTestError> {
    let content = fs::read_to_string(path).map_err(|err| PackageTestError::InvalidManifest {
        path: path.to_path_buf(),
        message: err.to_string(),
    })?;
    toml::from_str(&content).map_err(|err| PackageTestError::InvalidManifest {
        path: path.to_path_buf(),
        message: err.to_string(),
    })
}

fn rume_dependency_from_manifest(
    manifest: &toml::Value,
    manifest_path: &Path,
) -> Result<Option<RumeDependency>, PackageTestError> {
    for table_name in ["dependencies", "dev-dependencies", "build-dependencies"] {
        let Some(table) = manifest.get(table_name).and_then(toml::Value::as_table) else {
            continue;
        };
        let Some(value) = table.get("rume") else {
            continue;
        };
        return parse_rume_dependency_value(value, manifest_path, 0).map(Some);
    }
    Ok(None)
}

fn parse_rume_dependency_value(
    value: &toml::Value,
    manifest_path: &Path,
    depth: usize,
) -> Result<RumeDependency, PackageTestError> {
    if depth > 8 {
        return Err(PackageTestError::InvalidRumeDependency {
            path: manifest_path.to_path_buf(),
            message: "workspace dependency chain is too deep".to_string(),
        });
    }

    match value {
        toml::Value::String(version) => Ok(RumeDependency {
            version: Some(version.clone()),
            path: None,
        }),
        toml::Value::Table(table) => {
            if table
                .get("workspace")
                .and_then(toml::Value::as_bool)
                .unwrap_or(false)
            {
                let workspace_manifest = find_workspace_manifest(manifest_path)?;
                let workspace = read_manifest(&workspace_manifest)?;
                let dependency = workspace
                    .get("workspace")
                    .and_then(|workspace| workspace.get("dependencies"))
                    .and_then(|dependencies| dependencies.get("rume"))
                    .ok_or_else(|| {
                        PackageTestError::MissingWorkspaceRumeDependency(workspace_manifest.clone())
                    })?;
                return parse_rume_dependency_value(dependency, &workspace_manifest, depth + 1);
            }

            Ok(RumeDependency {
                version: optional_string_field(table, "version", manifest_path)?,
                path: optional_string_field(table, "path", manifest_path)?,
            })
        }
        other => Err(PackageTestError::InvalidRumeDependency {
            path: manifest_path.to_path_buf(),
            message: format!(
                "expected a version string or a dependency table, found {}",
                other.type_str()
            ),
        }),
    }
}

fn optional_string_field(
    table: &toml::Table,
    field: &str,
    manifest_path: &Path,
) -> Result<Option<String>, PackageTestError> {
    match table.get(field) {
        None => Ok(None),
        Some(toml::Value::String(value)) => Ok(Some(value.clone())),
        Some(_) => Err(PackageTestError::InvalidRumeDependency {
            path: manifest_path.to_path_buf(),
            message: format!("`{field}` must be a string"),
        }),
    }
}

fn find_workspace_manifest(package_manifest: &Path) -> Result<PathBuf, PackageTestError> {
    let start = package_manifest.parent().unwrap_or_else(|| Path::new("."));
    for ancestor in start.ancestors() {
        let candidate = ancestor.join("Cargo.toml");
        if !candidate.is_file() {
            continue;
        }
        let Ok(manifest) = read_manifest(&candidate) else {
            continue;
        };
        if manifest
            .get("workspace")
            .and_then(toml::Value::as_table)
            .is_some()
        {
            return Ok(candidate);
        }
    }
    Err(PackageTestError::WorkspaceManifestNotFound(
        package_manifest.to_path_buf(),
    ))
}

/// Parsed Rume version with optional minor/patch components.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct ParsedVersion {
    major: u64,
    minor: Option<u64>,
    patch: Option<u64>,
}

fn parse_version(input: &str) -> Option<ParsedVersion> {
    let mut parts = input.split('.');
    let major = parts.next()?.parse().ok()?;
    let minor = match parts.next() {
        Some(part) => Some(part.parse().ok()?),
        None => None,
    };
    let patch = match parts.next() {
        Some(part) => Some(part.parse().ok()?),
        None => None,
    };
    if parts.next().is_some() {
        return None;
    }
    Some(ParsedVersion {
        major,
        minor,
        patch,
    })
}

fn exact_version_matches(required: ParsedVersion, current: ParsedVersion) -> bool {
    current.major == required.major
        && required
            .minor
            .is_none_or(|minor| current.minor == Some(minor))
        && required
            .patch
            .is_none_or(|patch| current.patch == Some(patch))
}

fn caret_version_matches(required: ParsedVersion, current: ParsedVersion) -> bool {
    if required.major > 0 {
        return current.major == required.major
            && (current.minor.unwrap_or(0), current.patch.unwrap_or(0))
                >= (required.minor.unwrap_or(0), required.patch.unwrap_or(0));
    }
    match (required.minor, required.patch) {
        // `^0.0.patch` only admits that exact patch.
        (Some(0), Some(patch)) => {
            current.major == 0 && current.minor == Some(0) && current.patch.unwrap_or(0) == patch
        }
        // `^0.minor[.patch]` admits later patches in the same minor.
        (Some(minor), patch) => {
            current.major == 0
                && current.minor == Some(minor)
                && current.patch.unwrap_or(0) >= patch.unwrap_or(0)
        }
        // `^0` admits any pre-1.0 version.
        (None, _) => current.major == 0,
    }
}

/// Checks a package's Rume version requirement against the CLI's Rume version.
///
/// Mirrors `crates/app/src/package`'s parser: exact requirements (`0.1`,
/// `0.1.0`, `=0.1.0`) and caret requirements (`^0.1.0`) are supported without
/// pulling in an external semver crate.
pub(crate) fn rume_version_matches(requirement: &str, actual: &str) -> Result<bool, String> {
    let requirement = requirement.trim();
    if requirement.is_empty() {
        return Err("requirement must not be empty".to_string());
    }
    let (caret, rest) = if let Some(rest) = requirement.strip_prefix('^') {
        (true, rest.trim())
    } else if let Some(rest) = requirement.strip_prefix('=') {
        (false, rest.trim())
    } else {
        (false, requirement)
    };
    if rest.is_empty() {
        return Err("requirement is missing a version".to_string());
    }
    if matches!(rest.chars().next(), Some('<' | '>' | '~' | '*' | '^' | '=')) {
        return Err(format!("unsupported version operator in '{requirement}'"));
    }
    let required = parse_version(rest).ok_or_else(|| format!("'{rest}' is not a valid version"))?;
    let current = parse_version(actual)
        .ok_or_else(|| format!("compiled Rume version '{actual}' is invalid"))?;
    Ok(if caret {
        caret_version_matches(required, current)
    } else {
        exact_version_matches(required, current)
    })
}

/// Renders a path relative to the current directory when possible so
/// diagnostics never leak machine-specific absolute paths.
fn display_path(path: &Path) -> String {
    if let Ok(cwd) = std::env::current_dir()
        && let Ok(relative) = path.strip_prefix(&cwd)
    {
        return relative.display().to_string();
    }
    path.display().to_string()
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
        assert!(lib.contains("pub fn package"));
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

    fn dependency_from(manifest: &str) -> RumeDependency {
        let manifest: toml::Value = toml::from_str(manifest).expect("valid manifest TOML");
        rume_dependency_from_manifest(&manifest, Path::new("Cargo.toml"))
            .expect("manifest parses")
            .expect("rume dependency present")
    }

    #[test]
    fn parses_path_version_and_table_dependency_forms() {
        let dep = dependency_from("[dependencies]\nrume = { path = \"../crates/core\" }\n");
        assert_eq!(dep.path.as_deref(), Some("../crates/core"));
        assert_eq!(dep.version, None);

        let dep = dependency_from("[dependencies]\nrume = \"0.1.0\"\n");
        assert_eq!(dep.version.as_deref(), Some("0.1.0"));
        assert_eq!(dep.path, None);

        let dep = dependency_from(
            "[dependencies]\nrume = { version = \"^0.1.0\", default-features = false }\n",
        );
        assert_eq!(dep.version.as_deref(), Some("^0.1.0"));
        assert_eq!(dep.path, None);
    }

    #[test]
    fn prefers_regular_dependencies_over_dev_dependencies() {
        let dep = dependency_from(
            "[dev-dependencies]\nrume = \"9.9.9\"\n[dependencies]\nrume = \"0.1.0\"\n",
        );
        assert_eq!(dep.version.as_deref(), Some("0.1.0"));
    }

    #[test]
    fn resolves_workspace_dependency_from_workspace_manifest() {
        let dir = tempfile::tempdir().expect("temp dir");
        fs::write(
            dir.path().join("Cargo.toml"),
            r#"
[workspace]
members = ["pkg"]

[workspace.dependencies]
rume = { version = "0.1.0", path = "../crates/core" }
"#,
        )
        .expect("workspace manifest");

        let package_root = dir.path().join("pkg");
        fs::create_dir_all(&package_root).expect("package dir");
        fs::write(
            package_root.join("Cargo.toml"),
            r#"
[package]
name = "rume-billing"
version = "0.1.0"

[dependencies]
rume = { workspace = true }
"#,
        )
        .expect("package manifest");

        let dep = load_rume_dependency(&package_root).expect("workspace dependency resolves");
        assert_eq!(dep.version.as_deref(), Some("0.1.0"));
        assert_eq!(dep.path.as_deref(), Some("../crates/core"));
    }

    #[test]
    fn workspace_dependency_without_workspace_entry_is_rejected() {
        let dir = tempfile::tempdir().expect("temp dir");
        fs::write(
            dir.path().join("Cargo.toml"),
            "[dependencies]\nrume = { workspace = true }\n",
        )
        .expect("manifest");

        let err = load_rume_dependency(dir.path()).expect_err("missing workspace rume dependency");
        assert!(
            matches!(err, PackageTestError::WorkspaceManifestNotFound(_))
                || matches!(err, PackageTestError::MissingWorkspaceRumeDependency(_)),
            "unexpected error: {err:?}"
        );
    }

    #[test]
    fn matches_exact_and_caret_version_requirements() {
        for requirement in ["0.1.0", "=0.1.0", "^0.1.0", "0.1"] {
            assert!(
                rume_version_matches(requirement, "0.1.0").expect("valid requirement"),
                "{requirement} should match 0.1.0"
            );
        }
        assert!(rume_version_matches("^0.1.0", "0.1.5").expect("valid requirement"));

        for requirement in ["0.2.0", "=0.1.1", "^0.2.0", "1.0.0"] {
            assert!(
                !rume_version_matches(requirement, "0.1.0").expect("valid requirement"),
                "{requirement} should not match 0.1.0"
            );
        }

        assert!(rume_version_matches(">=0.1.0", "0.1.0").is_err());
        assert!(rume_version_matches("", "0.1.0").is_err());
        assert!(rume_version_matches("^", "0.1.0").is_err());
    }

    #[test]
    fn missing_manifest_is_reported() {
        let dir = tempfile::tempdir().expect("temp dir");
        let err = load_rume_dependency(dir.path()).expect_err("missing Cargo.toml");
        assert!(matches!(err, PackageTestError::MissingManifest(_)));
    }

    #[test]
    fn missing_rume_dependency_is_reported() {
        let dir = tempfile::tempdir().expect("temp dir");
        fs::write(
            dir.path().join("Cargo.toml"),
            "[package]\nname = \"rume-billing\"\nversion = \"0.1.0\"\n",
        )
        .expect("manifest");
        let err = load_rume_dependency(dir.path()).expect_err("missing rume dependency");
        assert!(matches!(err, PackageTestError::MissingRumeDependency(_)));
    }

    #[derive(Default)]
    struct StubRunner {
        cargo_calls: std::cell::RefCell<Vec<(Option<String>, bool)>>,
        migrations_calls: std::cell::RefCell<usize>,
        smoke_calls: std::cell::RefCell<usize>,
        smoke: std::cell::RefCell<Option<Result<CommandOutcome, String>>>,
        cargo_success: bool,
        migrations: MigrationsReport,
    }

    impl StubRunner {
        fn passing() -> Self {
            Self {
                cargo_success: true,
                migrations: MigrationsReport {
                    files: 1,
                    errors: 0,
                    warnings: 0,
                    error: None,
                },
                ..Self::default()
            }
        }
    }

    impl PackageTestRunner for StubRunner {
        fn cargo_test(
            &self,
            _root: &Path,
            bin: Option<&str>,
            no_run: bool,
        ) -> Result<CommandOutcome, String> {
            self.cargo_calls
                .borrow_mut()
                .push((bin.map(str::to_string), no_run));
            Ok(CommandOutcome {
                success: self.cargo_success,
                code: Some(if self.cargo_success { 0 } else { 101 }),
            })
        }

        fn migrations_check(&self, _migrations: &Path) -> Result<MigrationsReport, String> {
            *self.migrations_calls.borrow_mut() += 1;
            Ok(self.migrations.clone())
        }

        fn smoke_app(
            &self,
            _package_root: &Path,
            _dependency: &RumeDependency,
            _no_run: bool,
        ) -> Result<CommandOutcome, String> {
            *self.smoke_calls.borrow_mut() += 1;
            self.smoke.borrow().clone().unwrap_or(Ok(CommandOutcome {
                success: true,
                code: Some(0),
            }))
        }
    }

    fn package_with_manifest(manifest: &str) -> tempfile::TempDir {
        let dir = tempfile::tempdir().expect("temp dir");
        fs::write(dir.path().join("Cargo.toml"), manifest).expect("manifest");
        dir
    }

    #[test]
    fn runs_tests_and_only_checks_migrations_when_present() {
        let dir = package_with_manifest("[dependencies]\nrume = \"0.1.0\"\n");
        let runner = StubRunner::passing();

        let report = execute_test(&runner, dir.path(), Some("rume-billing"), true)
            .expect("package test succeeds");
        assert_eq!(
            report.version,
            VersionCheck::Matched {
                requirement: "0.1.0".to_string()
            }
        );
        assert_eq!(
            runner.cargo_calls.borrow().as_slice(),
            &[(Some("rume-billing".to_string()), true)]
        );
        assert_eq!(*runner.migrations_calls.borrow(), 0);
        assert!(report.migrations.is_none());

        fs::create_dir_all(dir.path().join("migrations")).expect("migrations dir");
        let runner = StubRunner::passing();
        let report = execute_test(&runner, dir.path(), None, false).expect("package test succeeds");
        assert_eq!(*runner.migrations_calls.borrow(), 1);
        assert_eq!(report.migrations.expect("migrations report").files, 1);
    }

    #[test]
    fn smoke_app_runs_after_successful_tests_and_can_skip() {
        let dir = package_with_manifest("[dependencies]\nrume = \"0.1.0\"\n");
        let runner = StubRunner::passing();
        let report = execute_test(&runner, dir.path(), None, false).expect("package test");
        assert_eq!(*runner.smoke_calls.borrow(), 1);
        assert!(matches!(report.smoke, SmokeReport::Ran(_)));

        let runner = StubRunner::passing();
        *runner.smoke.borrow_mut() = Some(Err("no entry point".to_string()));
        let report = execute_test(&runner, dir.path(), None, false).expect("package test");
        assert!(
            matches!(report.smoke, SmokeReport::Skipped(reason) if reason.contains("no entry point"))
        );
    }

    #[test]
    fn smoke_app_is_not_attempted_when_package_tests_fail() {
        let dir = package_with_manifest("[dependencies]\nrume = \"0.1.0\"\n");
        let runner = StubRunner {
            cargo_success: false,
            ..StubRunner::default()
        };
        let report = execute_test(&runner, dir.path(), None, false).expect("package test");
        assert_eq!(*runner.smoke_calls.borrow(), 0);
        assert!(matches!(report.smoke, SmokeReport::Skipped(_)));
    }

    #[test]
    fn detects_entry_point_and_writes_a_bootable_smoke_app() {
        let package = tempfile::tempdir().expect("package dir");
        fs::create_dir_all(package.path().join("src")).expect("src");
        fs::write(package.path().join("src/lib.rs"), "pub fn package() {}").expect("lib");

        assert!(has_package_entry_point(package.path()));

        let app = tempfile::tempdir().expect("app dir");
        write_smoke_app(
            app.path(),
            package.path(),
            "rume-billing",
            &RumeDependency {
                version: Some("0.1.0".to_string()),
                path: None,
            },
        )
        .expect("smoke app");

        let cargo = fs::read_to_string(app.path().join("Cargo.toml")).expect("manifest");
        assert!(cargo.contains("rume = { version = \"0.1.0\""));
        assert!(cargo.contains("rume-billing = { path ="));
        assert!(cargo.contains("tokio = { version = \"1\""));

        let source = fs::read_to_string(app.path().join("src/lib.rs")).expect("source");
        assert!(source.contains("rume_billing::package()"));
        assert!(source.contains("into_test_parts()"));
        assert!(source.contains("health_checks.run()"));

        fs::write(package.path().join("src/lib.rs"), "pub fn other() {}").expect("lib");
        assert!(!has_package_entry_point(package.path()));
    }

    #[test]
    fn path_dependency_is_accepted_even_with_a_different_version() {
        let dir = package_with_manifest(
            "[dependencies]\nrume = { version = \"9.9.9\", path = \"../crates/core\" }\n",
        );
        let runner = StubRunner::passing();
        let report = execute_test(&runner, dir.path(), None, false).expect("path accepted");
        assert_eq!(
            report.version,
            VersionCheck::Path {
                path: "../crates/core".to_string()
            }
        );
    }

    #[test]
    fn rejects_mismatched_version_before_running_tests() {
        let dir = package_with_manifest("[dependencies]\nrume = \"0.2.0\"\n");
        let runner = StubRunner::passing();
        let err = execute_test(&runner, dir.path(), None, false).expect_err("version mismatch");
        match err {
            PackageTestError::VersionMismatch { required, local } => {
                assert_eq!(required, "0.2.0");
                assert_eq!(local, LOCAL_RUME_VERSION);
            }
            other => panic!("expected version mismatch, got {other:?}"),
        }
        assert!(runner.cargo_calls.borrow().is_empty());
    }

    #[test]
    fn failed_tests_are_reported_without_running_migrations() {
        let dir = package_with_manifest("[dependencies]\nrume = \"0.1.0\"\n");
        fs::create_dir_all(dir.path().join("migrations")).expect("migrations dir");
        let runner = StubRunner {
            cargo_success: false,
            ..StubRunner::passing()
        };

        let report = execute_test(&runner, dir.path(), None, false).expect("report is produced");
        assert!(!report.test.success);
        assert_eq!(report.test.code, Some(101));
        assert!(report.migrations.is_none());
        assert_eq!(*runner.migrations_calls.borrow(), 0);
    }
}
