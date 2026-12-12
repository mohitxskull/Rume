//! `cargo xtask lint` - stateless repository invariant checks.
//!
//! There is deliberately no baseline/ratchet file (`LD-04`): every check either
//! passes or fails. Pre-existing violations owned by a later task are named in
//! the inline allowlists together with the task that removes them, so this
//! command is green today while blocking any *new* violation immediately.

use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};
use std::process::Command;

use crate::util::workspace_root;

/// Workspace crates in dependency order (a crate may only depend on crates
/// listed before it). Derived from the DAG documented in `AGENTS.md`; keep both
/// in sync when a crate is added or rewired.
const LAYER_ORDER: &[&str] = &[
    "rume-foundation",
    "rume-macros",
    "rume-observability",
    "rume-manifest",
    "rume-data",
    "rume-views",
    "rume-grpc",
    "rume-security",
    "rume-messaging",
    "rume-ui",
    "rume-enterprise",
    "rume-http",
    "rume-ops",
    "rume-graphql",
    "rume-workflow",
    "rume-realtime",
    "rume-ai",
    "rume-app",
    "rume-testing",
    "rume",
    "rume-cli",
    "rume-crash",
    "xtask",
];

/// Boundaries that are stricter than the layer order.
const FORBIDDEN_EDGES: &[(&str, &str, &str)] = &[
    (
        "rume-http",
        "rume-views",
        "markup belongs to rume-views; rume-http must stay transport-only",
    ),
    (
        "rume-http",
        "rume-security",
        "identity policy belongs to rume-security/rume-app (LD-08)",
    ),
];

/// Raw internal messages that the redaction sweep removes in PR 4.
const APP_ERROR_INTERNAL_ALLOW: &[&str] = &[];

/// Dynamically composed SQL that moves to `sea-query` in PR 5.
const DYNAMIC_SQL_ALLOW: &[&str] = &[
    // Dialect-specific presence statements composed from placeholders; fold
    // into the same `sea-query` sweep (T-040-08).
    "crates/realtime/src/broadcast/presence/sql.rs",
    // Documented exceptions: these emit SQL text rather than execute it, or
    // are test-support code.
    "crates/cli/src/commands/generate/resource.rs",
    "crates/crash/src/main.rs",
    "crates/testing/src/fixtures/postgres.rs",
    "crates/testing/src/fixtures/tests.rs",
];

/// Duplicate helper consolidated in PR 2.
const IS_SECRET_KEY_ALLOW: &[&str] = &[];

/// Struct fields that must be redacted (or zeroizing) when the struct derives
/// `Debug`. Names are matched exactly by [`SECRET_FIELD_NAMES`], plus the
/// credential-bearing compounds handled in [`is_secret_field_name`].
const SECRET_FIELD_NAMES: &[&str] = &[
    "secret",
    "password",
    "token",
    "key",
    "api_key",
    "private_key",
];

/// True for a field name that carries a credential.
///
/// Suffixes are limited to names that are unambiguously credentials:
/// `_secret` and `_password`. A bare `_key`/`_token` suffix is too broad
/// (`cache_key`, `idempotency_key`, `continuation_token` are not secrets), so
/// the token/key compounds are listed explicitly.
fn is_secret_field_name(name: &str) -> bool {
    SECRET_FIELD_NAMES.contains(&name)
        || name.ends_with("_secret")
        || name.ends_with("_password")
        || matches!(
            name,
            "access_key"
                | "secret_key"
                | "signing_key"
                | "encryption_key"
                | "api_token"
                | "access_token"
                | "refresh_token"
                | "bearer_token"
                | "session_token"
                | "csrf_token"
        )
}

/// Field types that already redact or zeroize their contents.
const REDACTED_TYPE_MARKERS: &[&str] = &[
    "SecretString",
    "Secret<",
    "Redacted<",
    "Zeroizing<",
    "LeaseToken",
];

/// `path:field` entries that are provably not secrets, reviewed once.
const DEBUG_SECRET_ALLOW: &[&str] = &[
    // Identifiers and map keys, not credentials.
    "crates/cli/src/commands/workflow.rs:key",
    "crates/data/src/storage/mod.rs:key",
    "crates/foundation/src/config.rs:key",
    "crates/manifest/src/config.rs:key",
    "crates/messaging/src/jobs/sqlite.rs:key",
    "crates/realtime/src/broadcast/presence/connections.rs:key",
    "crates/realtime/src/realtime/hub.rs:key",
    "crates/security/src/flags/eval.rs:key",
    // Test fixture: a serde/validation payload, never logged.
    "crates/http/src/validation.rs:password",
    // Test-only deserialize targets that assert error messages are redacted;
    // the field is a `u32` marker and is never logged.
    "crates/foundation/src/config.rs:api_secret",
    "crates/foundation/src/env/loading.rs:api_secret",
    // A boolean capability marker, not a secret value.
    "crates/manifest/src/config.rs:secret",
];

/// Run every stateless invariant check, reporting all failures at once.
///
/// # Errors
///
/// Returns an error when any check reports a violation, or when `cargo metadata`
/// cannot be executed.
pub fn run_lint() -> Result<(), Box<dyn std::error::Error>> {
    let root = workspace_root()?;
    let mut failures = Vec::new();

    check_unsafe_guards(&root, &mut failures);
    check_no_ignored_tests(&root, &mut failures);
    check_layer_dag(&root, &mut failures)?;
    check_opaque_internal_errors(&root, &mut failures);
    check_two_sql_paths(&root, &mut failures);
    check_single_secret_key_helper(&root, &mut failures);
    check_debug_secret_fields(&root, &mut failures);
    check_no_production_clock_scope(&root, &mut failures);

    if failures.is_empty() {
        println!("\x1b[32m✓ lint: repository invariants hold\x1b[0m");
        return Ok(());
    }
    for failure in &failures {
        eprintln!("\x1b[31m✗ {failure}\x1b[0m");
    }
    Err(format!("{} lint violation(s)", failures.len()).into())
}

// ---------------------------------------------------------------------------
// Unsafe guards
// ---------------------------------------------------------------------------

fn check_unsafe_guards(root: &Path, failures: &mut Vec<String>) {
    for base in [root.join("crates"), root.join("apps/docs")].iter() {
        let mut files = Vec::new();
        for entry in ["src/lib.rs", "src/main.rs"] {
            let path = base.join(entry);
            if path.is_file() {
                files.push(path);
            }
        }
        if let Ok(entries) = std::fs::read_dir(base.join("src/bin")) {
            for entry in entries.flatten() {
                let path = entry.path();
                if path.extension().is_some_and(|ext| ext == "rs") {
                    files.push(path);
                }
            }
        }

        for file in files {
            let rel = relative(root, &file);
            let source = std::fs::read_to_string(&file).unwrap_or_default();
            let manifest = owning_manifest(&file)
                .and_then(|path| std::fs::read_to_string(path).ok())
                .unwrap_or_default();
            failures.extend(unsafe_guard_failures(&rel, &source, &manifest));
        }
    }
}

fn unsafe_guard_failures(rel: &str, source: &str, manifest: &str) -> Vec<String> {
    let mut failures = Vec::new();
    if !source.contains("#![forbid(unsafe_code)]") {
        failures.push(format!("{rel}: missing `#![forbid(unsafe_code)]`"));
    }
    let inherits_lints = toml::from_str::<toml::Value>(manifest)
        .ok()
        .and_then(|value| {
            value
                .get("lints")
                .and_then(|lints| lints.get("workspace"))
                .and_then(toml::Value::as_bool)
        })
        .unwrap_or(false);
    if !inherits_lints {
        failures.push(format!(
            "{rel}: owning Cargo.toml does not inherit `[lints] workspace = true`"
        ));
    }
    failures
}

// ---------------------------------------------------------------------------
// Ignored tests
// ---------------------------------------------------------------------------

fn check_no_ignored_tests(root: &Path, failures: &mut Vec<String>) {
    for dir in ["crates", "apps", "workbench"] {
        for file in rust_files(&root.join(dir)) {
            let rel = relative(root, &file);
            let source = std::fs::read_to_string(&file).unwrap_or_default();
            failures.extend(ignore_violations(&rel, &source));
        }
    }
}

fn ignore_violations(rel: &str, source: &str) -> Vec<String> {
    let code = scrub(source, true);
    code.lines()
        .enumerate()
        .filter(|(_, line)| line.contains("#[ignore"))
        .map(|(index, _)| {
            format!(
                "{rel}:{}: real `#[ignore]` attribute (tests must be deterministic)",
                index + 1
            )
        })
        .collect()
}

// ---------------------------------------------------------------------------
// Layer DAG
// ---------------------------------------------------------------------------

fn check_layer_dag(
    root: &Path,
    failures: &mut Vec<String>,
) -> Result<(), Box<dyn std::error::Error>> {
    let output = Command::new("cargo")
        .args(["metadata", "--no-deps", "--format-version", "1"])
        .current_dir(root)
        .output()?;
    if !output.status.success() {
        return Err("cargo metadata --no-deps failed".into());
    }
    let json = String::from_utf8_lossy(&output.stdout);

    // Why not serde_json: the task approves no new dependency, so the only field
    // we need is extracted directly; the manifests themselves are parsed with
    // the workspace `toml` crate.
    let mut manifests = BTreeSet::new();
    let marker = "\"manifest_path\":\"";
    let mut rest = json.as_ref();
    while let Some(pos) = rest.find(marker) {
        let after = &rest[pos + marker.len()..];
        let Some(end) = after.find('"') else { break };
        manifests.insert(PathBuf::from(&after[..end]));
        rest = &after[end..];
    }

    let mut packages = Vec::new();
    for manifest_path in manifests {
        let Ok(text) = std::fs::read_to_string(&manifest_path) else {
            continue;
        };
        let Ok(value) = toml::from_str::<toml::Value>(&text) else {
            continue;
        };
        let name = value
            .get("package")
            .and_then(|package| package.get("name"))
            .and_then(toml::Value::as_str)
            .unwrap_or_default()
            .to_string();
        packages.push((name, manifest_path, value));
    }

    let crates_dir = root.join("crates");
    let apps_dir = root.join("apps");
    let extensions_dir = root.join("extensions");
    let upper_layers: BTreeSet<String> = packages
        .iter()
        .filter(|(_, path, _)| path.starts_with(&apps_dir) || path.starts_with(&extensions_dir))
        .map(|(name, _, _)| name.clone())
        .collect();

    let rank: BTreeMap<&str, usize> = LAYER_ORDER
        .iter()
        .enumerate()
        .map(|(index, name)| (*name, index))
        .collect();

    // Shipping (normal/build) edges only: a dev-dependency may close a cycle,
    // which Cargo allows and tests legitimately use.
    let normal_deps: BTreeMap<String, BTreeSet<String>> = packages
        .iter()
        .map(|(name, _, manifest)| {
            (
                name.clone(),
                dependency_names_in(manifest, &["dependencies", "build-dependencies"]),
            )
        })
        .collect();
    // Every edge, used only to recognise a dev-only cycle.
    let all_deps: BTreeMap<String, BTreeSet<String>> = packages
        .iter()
        .map(|(name, _, manifest)| (name.clone(), dependency_names(manifest)))
        .collect();

    for (name, path, manifest) in &packages {
        if !path.starts_with(&crates_dir) {
            continue;
        }
        let deps = dependency_names(manifest);
        for upper in deps.intersection(&upper_layers) {
            failures.push(format!(
                "crates/{name} must not depend on application/extension crate {upper}"
            ));
        }
        for (from, to, reason) in FORBIDDEN_EDGES {
            if name == from && deps.contains(*to) {
                failures.push(format!("{from} must not depend on {to}: {reason}"));
            }
        }
        let Some(&own_rank) = rank.get(name.as_str()) else {
            failures.push(format!(
                "crates/{name} is not in xtask's LAYER_ORDER (add it in dependency order)"
            ));
            continue;
        };
        for dep in &deps {
            let Some(&dep_rank) = rank.get(dep.as_str()) else {
                continue;
            };
            if dep_rank <= own_rank {
                continue;
            }
            // A dev-only edge back into a crate that already depends on us is
            // a test cycle, not a layering violation.
            let dev_only = !normal_deps
                .get(name)
                .is_some_and(|normal| normal.contains(dep));
            if dev_only && depends_on(&all_deps, dep, name) {
                continue;
            }
            failures.push(format!(
                "crates/{name} (layer {own_rank}) must not depend on higher-layer {dep} (layer {dep_rank})"
            ));
        }
    }
    Ok(())
}

/// Whether `from` reaches `to` through normal/build dependencies.
fn depends_on(normal: &BTreeMap<String, BTreeSet<String>>, from: &str, to: &str) -> bool {
    let mut stack = vec![from.to_string()];
    let mut seen = BTreeSet::new();
    while let Some(current) = stack.pop() {
        if current == to {
            return true;
        }
        if !seen.insert(current.clone()) {
            continue;
        }
        if let Some(deps) = normal.get(&current) {
            stack.extend(deps.iter().cloned());
        }
    }
    false
}

/// Collects dependency keys (plus renamed `package = "..."` targets) from every
/// dependency table, including target-specific ones.
fn dependency_names(manifest: &toml::Value) -> BTreeSet<String> {
    dependency_names_in(
        manifest,
        &["dependencies", "dev-dependencies", "build-dependencies"],
    )
}

fn dependency_names_in(manifest: &toml::Value, tables: &[&str]) -> BTreeSet<String> {
    let mut names = BTreeSet::new();
    for table in tables {
        collect_deps(manifest.get(*table), &mut names);
    }
    if let Some(targets) = manifest.get("target").and_then(toml::Value::as_table) {
        for target in targets.values() {
            for table in tables {
                collect_deps(target.get(*table), &mut names);
            }
        }
    }
    names
}

fn collect_deps(table: Option<&toml::Value>, names: &mut BTreeSet<String>) {
    let Some(table) = table.and_then(toml::Value::as_table) else {
        return;
    };
    for (key, value) in table {
        names.insert(key.clone());
        if let Some(package) = value.get("package").and_then(toml::Value::as_str) {
            names.insert(package.to_string());
        }
    }
}

// ---------------------------------------------------------------------------
// Opaque internal errors
// ---------------------------------------------------------------------------

fn check_opaque_internal_errors(root: &Path, failures: &mut Vec<String>) {
    for file in crate_source_files(root) {
        let rel = relative(root, &file);
        if APP_ERROR_INTERNAL_ALLOW.contains(&rel.as_str()) {
            continue;
        }
        let source = std::fs::read_to_string(&file).unwrap_or_default();
        failures.extend(opaque_internal_violations(&rel, &source));
    }
}

fn opaque_internal_violations(rel: &str, source: &str) -> Vec<String> {
    let code = strip_cfg_test_blocks(&scrub(source, true));
    let needle = "AppError::internal";
    let mut violations = Vec::new();
    let mut offset = 0;
    while let Some(pos) = code[offset..].find(needle) {
        let start = offset + pos;
        let after = &code[start + needle.len()..];
        let line = code[..start].matches('\n').count() + 1;
        if let Some(open) = after.find('(')
            && let Some(expr) = balanced_arg(&after[open + 1..])
            && (expr.contains("format!") || expr.contains(".to_string()"))
        {
            violations.push(format!(
                "{rel}:{line}: `AppError::internal` must receive a static opaque message, not a formatted or stringified one"
            ));
        }
        offset = start + needle.len();
    }
    violations
}

/// Returns the text of a parenthesized argument, or `None` when unbalanced.
fn balanced_arg(input: &str) -> Option<&str> {
    let mut depth = 1usize;
    for (index, ch) in input.char_indices() {
        match ch {
            '(' => depth += 1,
            ')' => {
                depth -= 1;
                if depth == 0 {
                    return Some(&input[..index]);
                }
            }
            _ => {}
        }
    }
    None
}

// ---------------------------------------------------------------------------
// Two SQL paths
// ---------------------------------------------------------------------------

fn check_two_sql_paths(root: &Path, failures: &mut Vec<String>) {
    for file in crate_source_files(root) {
        let rel = relative(root, &file);
        if DYNAMIC_SQL_ALLOW.contains(&rel.as_str()) {
            continue;
        }
        let source = std::fs::read_to_string(&file).unwrap_or_default();
        failures.extend(dynamic_sql_violations(&rel, &source));
    }
}

fn dynamic_sql_violations(rel: &str, source: &str) -> Vec<String> {
    // Strings stay intact here: the SQL keyword lives inside the literal.
    let code = strip_cfg_test_blocks(&scrub(source, false));
    let mut violations = Vec::new();
    let mut offset = 0;
    while let Some(pos) = code[offset..].find("format!(") {
        let start = offset + pos;
        let line = code[..start].matches('\n').count() + 1;
        let after = code[start + "format!(".len()..].trim_start();
        let literal = after.strip_prefix('"').unwrap_or(after).trim_start();
        let upper = literal.to_ascii_uppercase();
        if ["SELECT", "INSERT", "UPDATE", "DELETE"]
            .iter()
            .any(|keyword| upper.starts_with(keyword))
        {
            violations.push(format!(
                "{rel}:{line}: dynamic SQL via `format!` (use `sea-query` or a `.sql` asset)"
            ));
        }
        offset = start + "format!(".len();
    }
    violations
}

// ---------------------------------------------------------------------------
// Single secret-key helper
// ---------------------------------------------------------------------------

fn check_single_secret_key_helper(root: &Path, failures: &mut Vec<String>) {
    let canonical = "crates/foundation/src/env/secrets.rs";
    for file in crate_source_files(root) {
        let rel = relative(root, &file);
        if rel == canonical || IS_SECRET_KEY_ALLOW.contains(&rel.as_str()) {
            continue;
        }
        let source = std::fs::read_to_string(&file).unwrap_or_default();
        if scrub(&source, true).contains("fn is_secret_key") {
            failures.push(format!(
                "{rel}: duplicate `is_secret_key` (use `rume_foundation::env::secrets`)"
            ));
        }
    }
}

// ---------------------------------------------------------------------------
// Debug on secret-bearing structs
// ---------------------------------------------------------------------------

/// Fails when a struct deriving `Debug` declares a secret-like field whose type
/// does not redact or zeroize it. Hand-written `Debug` impls are not flagged:
/// they are the escape hatch (and are themselves covered by redaction tests).
fn check_debug_secret_fields(root: &Path, failures: &mut Vec<String>) {
    for file in crate_source_files(root) {
        let rel = relative(root, &file);
        let source = std::fs::read_to_string(&file).unwrap_or_default();
        let lines: Vec<&str> = source.lines().collect();
        for (attr_idx, attr) in lines.iter().enumerate() {
            let attr = attr.trim();
            if !attr.starts_with("#[derive(") || !attr.contains("Debug") {
                continue;
            }
            let Some((struct_idx, struct_line)) = lines
                .iter()
                .enumerate()
                .skip(attr_idx + 1)
                .take(8)
                .find(|(_, line)| {
                    let line = line.trim_start();
                    line.starts_with("struct ") || line.starts_with("pub struct ")
                })
            else {
                continue;
            };
            let struct_indent = struct_line.len() - struct_line.trim_start().len();
            for (field_idx, field_line) in lines.iter().enumerate().skip(struct_idx + 1) {
                let trimmed = field_line.trim();
                let indent = field_line.len() - field_line.trim_start().len();
                if trimmed.starts_with('}') && indent == struct_indent {
                    break;
                }
                let Some((raw_name, ty)) = trimmed.split_once(':') else {
                    continue;
                };
                let name = raw_name.trim();
                let name = name.strip_prefix("pub").map_or(name, str::trim);
                let name = name
                    .strip_prefix('(')
                    .and_then(|rest| rest.split_once(')'))
                    .map_or(name, |(_, rest)| rest.trim());
                if !is_secret_field_name(name) {
                    continue;
                }
                if REDACTED_TYPE_MARKERS
                    .iter()
                    .any(|marker| ty.contains(marker))
                {
                    continue;
                }
                let entry = format!("{rel}:{name}");
                if DEBUG_SECRET_ALLOW.contains(&entry.as_str()) {
                    continue;
                }
                failures.push(format!(
                    "{rel}:{}: `{name}: {}` derives Debug without redaction (use Redacted/SecretString or allowlist it)",
                    field_idx + 1,
                    ty.trim()
                ));
            }
        }
    }
}

// ---------------------------------------------------------------------------
// No task-local clock in production code
// ---------------------------------------------------------------------------

/// Files that may install a task-local clock outside `#[cfg(test)]` code.
const CLOCK_SCOPE_ALLOW: &[&str] = &[
    // The definition of the helper itself.
    "crates/foundation/src/time.rs",
    // The test harness wraps the client call in the test's clock.
    "crates/testing/src/client.rs",
];

/// Fails when production code installs or reads the task-local clock.
///
/// The clock must be carried explicitly (`Arc<dyn Clock>` injection, or an
/// argument at a spawn boundary); a task-local re-install silently falls back to
/// the system clock in spawned tasks.
fn check_no_production_clock_scope(root: &Path, failures: &mut Vec<String>) {
    for file in crate_source_files(root) {
        let rel = relative(root, &file);
        if CLOCK_SCOPE_ALLOW.contains(&rel.as_str()) {
            continue;
        }
        // Test-only files are included from a `#[cfg(test)] mod` in another
        // file, so their own source carries no cfg attribute to strip.
        if rel.ends_with("tests.rs") {
            continue;
        }
        let source = std::fs::read_to_string(&file).unwrap_or_default();
        let code = strip_cfg_test_blocks(&scrub(&source, true));
        for (needle, reason) in [
            ("time::scope(", "install a task-local clock"),
            ("try_clock()", "read the ambient task-local clock"),
        ] {
            if let Some(position) = code.find(needle) {
                let line = code[..position].matches('\n').count() + 1;
                failures.push(format!(
                    "{rel}:{line}: production code must not {reason} (pass the clock explicitly)"
                ));
            }
        }
    }
}

// ---------------------------------------------------------------------------
// Shared helpers
// ---------------------------------------------------------------------------

/// Every `.rs` file under `crates/*/src` (the production + in-crate test code),
/// excluding the standalone `tests/` integration trees.
fn crate_source_files(root: &Path) -> Vec<PathBuf> {
    let mut files = Vec::new();
    if let Ok(entries) = std::fs::read_dir(root.join("crates")) {
        for entry in entries.flatten() {
            let src = entry.path().join("src");
            if src.is_dir() {
                collect_rust_files(&src, &mut files);
            }
        }
    }
    files.sort();
    files
}

fn rust_files(dir: &Path) -> Vec<PathBuf> {
    let mut files = Vec::new();
    collect_rust_files(dir, &mut files);
    files.sort();
    files
}

fn collect_rust_files(dir: &Path, out: &mut Vec<PathBuf>) {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return;
    };
    for entry in entries.flatten() {
        let path = entry.path();
        if path.is_dir() {
            collect_rust_files(&path, out);
        } else if path.extension().is_some_and(|ext| ext == "rs") {
            out.push(path);
        }
    }
}

fn relative(root: &Path, path: &Path) -> String {
    path.strip_prefix(root)
        .unwrap_or(path)
        .to_string_lossy()
        .replace('\\', "/")
}

fn owning_manifest(file: &Path) -> Option<PathBuf> {
    let mut dir = file.parent();
    while let Some(current) = dir {
        let manifest = current.join("Cargo.toml");
        if manifest.is_file() {
            return Some(manifest);
        }
        dir = current.parent();
    }
    None
}

/// Blanks comments (and optionally string/char literals) so textual checks only
/// see code. This is a lightweight scanner, not a Rust parser.
fn scrub(source: &str, blank_strings: bool) -> String {
    let chars: Vec<char> = source.chars().collect();
    let mut out = String::with_capacity(source.len());
    let mut i = 0;
    while i < chars.len() {
        let c = chars[i];
        if c == '/' && chars.get(i + 1) == Some(&'/') {
            while i < chars.len() && chars[i] != '\n' {
                i += 1;
            }
            continue;
        }
        if c == '/' && chars.get(i + 1) == Some(&'*') {
            let mut depth = 1usize;
            i += 2;
            while i < chars.len() && depth > 0 {
                if chars[i] == '/' && chars.get(i + 1) == Some(&'*') {
                    depth += 1;
                    i += 2;
                } else if chars[i] == '*' && chars.get(i + 1) == Some(&'/') {
                    depth -= 1;
                    i += 2;
                } else {
                    i += 1;
                }
            }
            out.push(' ');
            continue;
        }
        // Raw strings: r"..." / r#"..."# / br#"..."#
        let raw_start = if c == 'r' {
            Some(i)
        } else if c == 'b' && chars.get(i + 1) == Some(&'r') {
            Some(i + 1)
        } else {
            None
        };
        if let Some(r) = raw_start {
            let mut j = r + 1;
            let mut hashes = 0;
            while chars.get(j) == Some(&'#') {
                hashes += 1;
                j += 1;
            }
            if chars.get(j) == Some(&'"') {
                j += 1;
                loop {
                    if j >= chars.len() {
                        break;
                    }
                    if chars[j] == '"' {
                        let mut k = j + 1;
                        let mut matched = 0;
                        while matched < hashes && chars.get(k) == Some(&'#') {
                            matched += 1;
                            k += 1;
                        }
                        if matched == hashes {
                            j = k;
                            break;
                        }
                    }
                    j += 1;
                }
                if blank_strings {
                    out.push(' ');
                } else {
                    out.extend(&chars[i..j]);
                }
                i = j;
                continue;
            }
        }
        if c == '"' {
            let start = i;
            i += 1;
            while i < chars.len() {
                if chars[i] == '\\' {
                    i += 2;
                    continue;
                }
                if chars[i] == '"' {
                    i += 1;
                    break;
                }
                i += 1;
            }
            if blank_strings {
                out.push(' ');
            } else {
                out.extend(&chars[start..i]);
            }
            continue;
        }
        if c == '\'' {
            // Only treat it as a char literal when it closes immediately;
            // otherwise it is a lifetime such as `'a`.
            let mut j = i + 1;
            let mut closed = None;
            if chars.get(j) == Some(&'\\') {
                j += 2;
                while j < chars.len() && j < i + 12 {
                    if chars[j] == '\'' {
                        closed = Some(j);
                        break;
                    }
                    j += 1;
                }
            } else if j < chars.len() && chars[j] != '\'' && chars.get(j + 1) == Some(&'\'') {
                closed = Some(j + 1);
            }
            if let Some(end) = closed {
                if blank_strings {
                    out.push(' ');
                } else {
                    out.extend(&chars[i..=end]);
                }
                i = end + 1;
                continue;
            }
        }
        out.push(c);
        i += 1;
    }
    out
}

/// Removes `#[cfg(test)]` items by brace matching so test-only code is not
/// treated as production code. Other `cfg` forms are left in place.
fn strip_cfg_test_blocks(code: &str) -> String {
    let attribute = "#[cfg(test)]";
    let mut out = String::with_capacity(code.len());
    let mut rest = code;
    loop {
        let Some(pos) = rest.find(attribute) else {
            out.push_str(rest);
            break;
        };
        out.push_str(&rest[..pos]);
        let after = &rest[pos + attribute.len()..];
        let Some(open) = after.find('{') else {
            out.push_str(&rest[pos..]);
            break;
        };
        let mut depth = 0usize;
        let mut end = None;
        for (index, ch) in after[open..].char_indices() {
            match ch {
                '{' => depth += 1,
                '}' => {
                    depth -= 1;
                    if depth == 0 {
                        end = Some(open + index + 1);
                        break;
                    }
                }
                _ => {}
            }
        }
        match end {
            Some(end) => rest = &after[end..],
            None => {
                out.push_str(&rest[pos..]);
                break;
            }
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn unsafe_guard_requires_attribute_and_inherited_lints() {
        assert!(
            unsafe_guard_failures(
                "crates/x/src/lib.rs",
                "#![forbid(unsafe_code)]\n",
                "[lints]\nworkspace = true\n"
            )
            .is_empty()
        );

        let missing_attribute = unsafe_guard_failures(
            "crates/x/src/lib.rs",
            "pub fn f() {}\n",
            "[lints]\nworkspace = true\n",
        );
        assert_eq!(missing_attribute.len(), 1);
        assert!(missing_attribute[0].contains("forbid(unsafe_code)"));

        let missing_lints = unsafe_guard_failures(
            "crates/x/src/lib.rs",
            "#![forbid(unsafe_code)]",
            "[package]\n",
        );
        assert_eq!(missing_lints.len(), 1);
        assert!(missing_lints[0].contains("[lints]"));
    }

    #[test]
    fn secret_field_names_cover_exact_and_compound_credentials() {
        for name in [
            "secret",
            "token",
            "api_key",
            "private_key",
            "client_secret",
            "db_password",
            "access_token",
            "signing_key",
        ] {
            assert!(
                is_secret_field_name(name),
                "{name} must be treated as secret"
            );
        }
        for name in [
            "cache_key",
            "idempotency_key",
            "continuation_token",
            "tenant_id",
            "key_id",
        ] {
            assert!(!is_secret_field_name(name), "{name} is not a credential");
        }
    }

    #[test]
    fn ignore_check_sees_only_real_attributes() {
        assert!(
            ignore_violations("x.rs", "// #[ignore]\nfn f() { let s = \"#[ignore]\"; }").is_empty()
        );
        assert_eq!(
            ignore_violations("x.rs", "#[ignore]\n#[tokio::test]\nasync fn f() {}").len(),
            1
        );
        assert_eq!(
            ignore_violations("x.rs", "#[ignore = \"flaky on CI\"]\nfn f() {}").len(),
            1
        );
    }

    #[test]
    fn internal_error_check_requires_an_opaque_message() {
        assert!(
            opaque_internal_violations("x.rs", "AppError::internal(\"static message\")").is_empty()
        );
        assert_eq!(
            opaque_internal_violations("x.rs", "AppError::internal(format!(\"db: {err}\"))").len(),
            1
        );
        assert_eq!(
            opaque_internal_violations("x.rs", "AppError::internal(err.to_string())").len(),
            1
        );
        assert!(
            opaque_internal_violations(
                "x.rs",
                "#[cfg(test)]\nmod tests { fn f() { let _ = AppError::internal(format!(\"{x}\")); } }"
            )
            .is_empty(),
            "cfg(test) code is out of scope"
        );
    }

    #[test]
    fn dynamic_sql_check_flags_formatted_statements() {
        assert_eq!(
            dynamic_sql_violations(
                "x.rs",
                "let sql = format!(\"SELECT * FROM t WHERE id = {}\", id);"
            )
            .len(),
            1
        );
        assert!(
            dynamic_sql_violations("x.rs", "let clause = format!(\"tenant {} = {}\", col, ph);")
                .is_empty()
        );
        assert!(
            dynamic_sql_violations(
                "x.rs",
                "#[cfg(test)]\nmod tests { fn f() { let _ = format!(\"SELECT 1\"); } }"
            )
            .is_empty()
        );
    }

    #[test]
    fn dependency_names_covers_all_tables_and_renames() {
        let manifest: toml::Value = toml::from_str(
            r#"
[dependencies]
rume-views = { path = "../views" }
renamed = { package = "rume-ui", path = "../ui" }
[target.'cfg(unix)'.dev-dependencies]
rume-realtime = { path = "../realtime" }
"#,
        )
        .unwrap();
        let names = dependency_names(&manifest);
        assert!(names.contains("rume-views"));
        assert!(names.contains("rume-ui"));
        assert!(names.contains("rume-realtime"));
    }

    #[test]
    fn cfg_test_stripping_is_brace_matched() {
        let code = "#[cfg(test)]\nmod tests { fn f() { if true { } } }\nfn prod() {}";
        let stripped = strip_cfg_test_blocks(code);
        assert!(!stripped.contains("mod tests"));
        assert!(stripped.contains("fn prod"));
    }
}
