//! Environment loading and resolution.
//!
//! Provides [`ResolvedEnv`] and [`load`] for reading, interpolating, and
//! validating environment variables from `.env` files and the process
//! environment.

use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::path::{Path, PathBuf};

use figment::Figment;
use figment::providers::Serialized;
use secrecy::{ExposeSecret, SecretString};
use serde::de::DeserializeOwned;

use crate::env::error::EnvError;
use crate::env::interpolation::interpolate_value_with_literals;
use crate::env::secrets::{is_secret_key, value_looks_sensitive};

/// A resolved environment value.
#[derive(Clone)]
pub enum EnvValue {
    /// Non-secret plaintext value.
    Plain(String),
    /// Secret value held in [`SecretString`]; expose only explicitly.
    Secret(SecretString),
}

impl EnvValue {
    /// Plain value, or `None` when the value is secret.
    pub fn as_plain(&self) -> Option<&str> {
        match self {
            Self::Plain(value) => Some(value),
            Self::Secret(_) => None,
        }
    }

    /// Secret plaintext, or `None` when the value is not secret.
    pub fn expose_secret(&self) -> Option<&str> {
        match self {
            Self::Secret(secret) => Some(secret.expose_secret()),
            Self::Plain(_) => None,
        }
    }

    /// Effective value regardless of secret-ness.
    ///
    /// This is the explicit escape hatch for consumers that must use the value
    /// (for example to open a connection); never log its result.
    pub fn expose_value(&self) -> &str {
        match self {
            Self::Plain(value) => value,
            Self::Secret(secret) => secret.expose_secret(),
        }
    }

    /// Whether this value is secret.
    pub fn is_secret(&self) -> bool {
        matches!(self, Self::Secret(_))
    }
}

impl std::fmt::Debug for EnvValue {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Plain(value) => f.debug_tuple("Plain").field(value).finish(),
            Self::Secret(_) => f.debug_tuple("Secret").field(&"[REDACTED]").finish(),
        }
    }
}

/// One resolved environment entry: value, provenance, and origin kept together.
#[derive(Debug, Clone)]
pub struct EnvEntry {
    value: EnvValue,
    source: String,
    from_file: bool,
}

impl EnvEntry {
    /// The value, plaintext or secret.
    pub fn value(&self) -> &EnvValue {
        &self.value
    }

    /// Plain value, or `None` when this entry is secret.
    pub fn as_plain(&self) -> Option<&str> {
        self.value.as_plain()
    }

    /// Secret plaintext, or `None` when this entry is not secret.
    pub fn expose_secret(&self) -> Option<&str> {
        self.value.expose_secret()
    }

    /// Effective value regardless of secret-ness; explicit and never logged.
    pub fn expose_value(&self) -> &str {
        self.value.expose_value()
    }

    /// Provenance label (for example `.env`, `.env.local`, or `process env`).
    pub fn source(&self) -> &str {
        &self.source
    }

    /// Whether the value originated from an env file rather than process env.
    pub fn is_from_file(&self) -> bool {
        self.from_file
    }

    /// Whether the value is secret.
    pub fn is_secret(&self) -> bool {
        self.value.is_secret()
    }
}

/// A resolved environment: one entry per key carrying its value, provenance,
/// and secret-ness inseparably.
///
/// Secret-typed values (detected via [`is_secret_key`]) are held in
/// [`secrecy::SecretString`] and only exposed through explicit
/// [`EnvEntry::expose_secret`] / [`EnvValue::expose_secret`] calls, never in
/// [`Debug`] output or error responses.
#[derive(Debug, Default)]
pub struct ResolvedEnv {
    entries: BTreeMap<String, EnvEntry>,
}

impl ResolvedEnv {
    /// Load the environment for the current working directory.
    pub fn load() -> Result<Self, EnvError> {
        Self::load_in(Path::new("."))
    }

    /// Load the environment rooted at `dir`.
    pub fn load_in(dir: &Path) -> Result<Self, EnvError> {
        load_merged_map_in(dir)
    }

    /// Load the environment rooted at `dir` for a specific environment name.
    pub fn load_for_env_in(dir: &Path, env_name: &str) -> Result<Self, EnvError> {
        Self::load_for_env_with_vars(dir, env_name, std::env::vars())
    }

    /// Load the environment rooted at `dir` for a specific environment name,
    /// overlaying an explicit set of process environment variables instead of
    /// reading `std::env::vars()`.
    pub fn load_for_env_with_vars<I>(
        dir: &Path,
        env_name: &str,
        process_vars: I,
    ) -> Result<Self, EnvError>
    where
        I: IntoIterator<Item = (String, String)>,
    {
        load_merged_map_for_env_with_vars(dir, env_name, process_vars)
    }

    /// Look up an entry by key.
    pub fn entry(&self, key: &str) -> Option<&EnvEntry> {
        self.entries.get(key)
    }

    /// Look up a non-secret plain value.
    ///
    /// Secret entries return `None`; use [`Self::expose_secret`] for those.
    pub fn get(&self, key: &str) -> Option<&str> {
        self.entries.get(key).and_then(EnvEntry::as_plain)
    }

    /// Explicitly look up a secret value's plaintext.
    pub fn expose_secret(&self, key: &str) -> Option<&str> {
        self.entries.get(key).and_then(EnvEntry::expose_secret)
    }

    /// Explicitly look up the effective value regardless of secret-ness.
    pub fn expose_value(&self, key: &str) -> Option<&str> {
        self.entries.get(key).map(EnvEntry::expose_value)
    }

    /// Look up a resolved secret value, returning the [`SecretString`] without
    /// exposing the plaintext.
    pub fn get_secret(&self, key: &str) -> Option<&SecretString> {
        match &self.entries.get(key)?.value {
            EnvValue::Secret(secret) => Some(secret),
            EnvValue::Plain(_) => None,
        }
    }

    /// Iterate over every entry in key order.
    pub fn entries(&self) -> impl Iterator<Item = (&str, &EnvEntry)> {
        self.entries
            .iter()
            .map(|(key, entry)| (key.as_str(), entry))
    }

    /// Iterate over keys in order.
    pub fn keys(&self) -> impl Iterator<Item = &str> {
        self.entries.keys().map(String::as_str)
    }

    /// Iterate over keys that originated from an env file.
    pub fn file_keys(&self) -> impl Iterator<Item = &str> {
        self.entries
            .iter()
            .filter(|(_, entry)| entry.is_from_file())
            .map(|(key, _)| key.as_str())
    }

    /// Provenance for `key`, when resolved.
    pub fn source(&self, key: &str) -> Option<&str> {
        self.entries.get(key).map(EnvEntry::source)
    }

    /// Whether `key` is secret.
    pub fn is_secret(&self, key: &str) -> bool {
        self.entries.get(key).is_some_and(EnvEntry::is_secret)
    }

    /// Whether `key` originated from an env file.
    pub fn is_from_file(&self, key: &str) -> bool {
        self.entries.get(key).is_some_and(EnvEntry::is_from_file)
    }

    /// Whether `key` was resolved.
    pub fn contains_key(&self, key: &str) -> bool {
        self.entries.contains_key(key)
    }

    /// Number of resolved entries.
    pub fn len(&self) -> usize {
        self.entries.len()
    }

    /// Whether no entries were resolved.
    pub fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }
}

/// Load and validate a typed environment from the current directory.
pub fn load<T>() -> Result<T, EnvError>
where
    T: DeserializeOwned,
{
    load_in(Path::new("."))
}

/// Load and validate a typed environment from the current directory for a specific environment name.
pub fn load_for_env<T>(env_name: &str) -> Result<T, EnvError>
where
    T: DeserializeOwned,
{
    load_for_env_in(Path::new("."), env_name)
}

/// Load and validate a typed environment rooted at `dir`.
pub fn load_in<T>(dir: &Path) -> Result<T, EnvError>
where
    T: DeserializeOwned,
{
    let resolved = load_merged_map_in(dir)?;
    load_from_resolved(resolved)
}

/// Load and validate a typed environment rooted at `dir` for a specific environment name.
pub fn load_for_env_in<T>(dir: &Path, env_name: &str) -> Result<T, EnvError>
where
    T: DeserializeOwned,
{
    load_for_env_with_vars(dir, env_name, std::env::vars())
}

/// Load and validate a typed environment rooted at `dir` for a specific environment name,
/// overlaying an explicit set of process environment variables instead of reading `std::env::vars()`.
pub fn load_for_env_with_vars<T, I>(
    dir: &Path,
    env_name: &str,
    process_vars: I,
) -> Result<T, EnvError>
where
    T: DeserializeOwned,
    I: IntoIterator<Item = (String, String)>,
{
    load_for_env_with_options(dir, env_name, process_vars, &EnvLoadOptions::default())
}

/// Options controlling how environment files are resolved.
#[derive(Debug, Clone, Default)]
pub struct EnvLoadOptions {
    /// Absolute directory from which `file:` values may be read.
    ///
    /// By default `file:` indirection is confined to the project directory;
    /// set this to an explicit mount such as `/run/secrets` (Docker/Kubernetes
    /// secret mounts) to allow absolute paths inside it.
    pub allow_absolute_secret_dir: Option<PathBuf>,
}

impl EnvLoadOptions {
    /// Allows absolute `file:` paths inside `dir` (for example `/run/secrets`).
    pub fn allow_absolute_secret_dir(mut self, dir: impl Into<PathBuf>) -> Self {
        self.allow_absolute_secret_dir = Some(dir.into());
        self
    }
}

/// Loads and validates a typed environment with explicit [`EnvLoadOptions`].
pub fn load_for_env_with_options<T, I>(
    dir: &Path,
    env_name: &str,
    process_vars: I,
    options: &EnvLoadOptions,
) -> Result<T, EnvError>
where
    T: DeserializeOwned,
    I: IntoIterator<Item = (String, String)>,
{
    let resolved = load_merged_map_with_secret_dir(
        dir,
        env_name,
        process_vars,
        options.allow_absolute_secret_dir.as_deref(),
    )?;
    load_from_resolved(resolved)
}

fn load_from_resolved<T>(resolved: ResolvedEnv) -> Result<T, EnvError>
where
    T: DeserializeOwned,
{
    let mut parsed: BTreeMap<String, figment::value::Value> = BTreeMap::new();
    let known_secrets: Vec<&str> = resolved
        .entries
        .values()
        .filter_map(|entry| entry.expose_secret())
        .collect();
    let secret_keys: BTreeSet<String> = resolved
        .entries
        .iter()
        .filter(|(_, entry)| entry.is_secret())
        .map(|(key, _)| key.clone())
        .collect();

    // Why: insert all exact keys before any lowercase aliases so an uppercase
    // key (e.g. `DATABASE_URL`, held as a secret) can never overwrite an
    // explicit lowercase key (e.g. `database_url`, held as plaintext).
    for (key, entry) in &resolved.entries {
        parsed.insert(
            key.clone(),
            figment::value::Value::from(entry.expose_value()),
        );
    }
    for (key, entry) in &resolved.entries {
        parsed
            .entry(key.to_ascii_lowercase())
            .or_insert_with(|| figment::value::Value::from(entry.expose_value()));
    }

    // Why: `extract_lossy` uses figment's `LossyInterpreter`, which coerces a
    // raw `Value::String` into `bool`/`u16`/`usize`/etc. at extraction time
    // ("true" -> true, "8080" -> 8080) while keeping `String`/`SecretString`
    // targets as the literal string ("001234" keeps its leading zeros).
    //
    // `LossyInterpreter` does not parse structured strings into sequences/maps,
    // so if extraction fails because a target requested a sequence/map/struct/tuple
    // for a `Value::String` key, parse just that key as a structured `Value`
    // (`Array`/`Dict`) and retry. Keeping `Value::String` as the default
    // ensures `String` fields still receive literal text (including "[a,b]").
    let max_upgrades = parsed.len();
    for _ in 0..=max_upgrades {
        let figment = Figment::from(Serialized::defaults(&parsed));
        match figment.extract_lossy::<T>() {
            Ok(value) => return Ok(value),
            Err(err) => {
                if !upgrade_structured_fields(&err, &mut parsed) {
                    return Err(EnvError::from_figment_with_secrets(
                        err,
                        &known_secrets,
                        &secret_keys,
                    ));
                }
            }
        }
    }

    let figment = Figment::from(Serialized::defaults(&parsed));
    figment
        .extract_lossy::<T>()
        .map_err(|err| EnvError::from_figment_with_secrets(err, &known_secrets, &secret_keys))
}

fn expects_structured_target(expected: &str) -> bool {
    expected == "a sequence"
        || expected == "a map"
        || expected.starts_with("a tuple")
        || expected.starts_with("struct ")
}

fn upgrade_structured_fields(
    err: &figment::Error,
    parsed: &mut BTreeMap<String, figment::value::Value>,
) -> bool {
    use figment::error::{Actual, Kind};
    use figment::value::Value;

    let mut upgraded = false;
    for sub_err in err.clone() {
        let Kind::InvalidType(Actual::Str(_), ref expected) = sub_err.kind else {
            continue;
        };
        if !expects_structured_target(expected) || sub_err.path.len() != 1 {
            continue;
        }
        let key = &sub_err.path[0];
        if let Some(Value::String(_, raw)) = parsed.get(key)
            && let Ok(structured @ (Value::Array(..) | Value::Dict(..))) = raw.parse::<Value>()
        {
            parsed.insert(key.clone(), structured);
            upgraded = true;
        }
    }
    upgraded
}

/// Load the merged environment map for the current directory.
pub fn load_merged_map() -> Result<ResolvedEnv, EnvError> {
    load_merged_map_in(Path::new("."))
}

/// Load the merged environment map rooted at `dir`.
fn load_merged_map_in(dir: &Path) -> Result<ResolvedEnv, EnvError> {
    let env_name = resolve_env_name();
    load_merged_map_for_env_with_vars(dir, &env_name, std::env::vars())
}

/// Load the merged environment map rooted at `dir` for a specific environment name,
/// using `process_vars` as the process-environment overlay.
fn load_merged_map_for_env_with_vars<I>(
    dir: &Path,
    env_name: &str,
    process_vars: I,
) -> Result<ResolvedEnv, EnvError>
where
    I: IntoIterator<Item = (String, String)>,
{
    load_merged_map_with_secret_dir(dir, env_name, process_vars, None)
}

fn load_merged_map_with_secret_dir<I>(
    dir: &Path,
    env_name: &str,
    process_vars: I,
    allowed_absolute_dir: Option<&Path>,
) -> Result<ResolvedEnv, EnvError>
where
    I: IntoIterator<Item = (String, String)>,
{
    validate_env_name(env_name)?;

    // Collect raw values from all file sources, lowest to highest priority.
    // Why: parse `.env` files raw (without `dotenvy`'s eager per-file `${VAR}`
    // expansion) so overrides in `.env.{env}`, `.env.local`, or process env
    // drive `${VAR}` expansion after all layers are merged. `file:` resolution
    // happens here, per value, before interpolation.
    let mut merged: BTreeMap<String, (String, String)> = BTreeMap::new();
    let mut file_keys: BTreeSet<String> = BTreeSet::new();
    let mut literal_file_keys: BTreeSet<String> = BTreeSet::new();

    for (path, label) in dotenv_candidates(dir, env_name) {
        if !path.is_file() {
            continue;
        }

        let content = fs::read_to_string(&path).map_err(|source| EnvError::Io {
            path: path.clone(),
            source,
        })?;

        for (key, raw_value, is_single_quoted) in parse_dotenv(&content, &path)? {
            // Why: single-quoted `.env` values are literal by definition; only
            // double-quoted and bare values may use the `file:` indirection.
            let (value, is_file_sourced) = if is_single_quoted {
                (raw_value, false)
            } else {
                resolve_value(raw_value, dir, allowed_absolute_dir).map_err(|source| {
                    EnvError::Io {
                        path: path.clone(),
                        source,
                    }
                })?
            };

            // Why: both single-quoted values and `file:`-sourced secrets must be treated
            // as literal values so `${...}` sequences inside secret files are never
            // interpolated or rejected at boot (`RC-15`).
            if is_single_quoted || is_file_sourced {
                literal_file_keys.insert(key.clone());
            } else {
                literal_file_keys.remove(&key);
            }
            merged.insert(key.clone(), (value, label.clone()));
            file_keys.insert(key);
        }
    }

    // Process environment always wins. Overlay process env on top of the
    // merged file values so process variables participate in interpolation
    // lookup (file variables can reference process-overridden variables) and
    // take precedence over file values. Process env keys are not added to
    // `file_keys` because they did not originate from an env file.
    for (key, value) in process_vars {
        literal_file_keys.remove(&key);
        // Why: an overridden key is process-sourced now; keeping it in
        // `file_keys` misreports its provenance (and is_from_file).
        file_keys.remove(&key);
        merged.insert(key, (value, "process env".to_string()));
    }

    // The final merged variable map (files + process env) is the interpolation
    // context: every file-sourced variable can reference any other, including
    // process-overridden variables.
    let vars: BTreeMap<String, String> = merged
        .iter()
        .map(|(key, (value, _))| (key.clone(), value.clone()))
        .collect();
    // Why: single-quoted `.env` values (`KEY='val${literal}'`), `file:`-sourced
    // secrets (`RC-15`), and process env variables must never be interpolated (`RC-36`).
    let mut literal_keys: BTreeSet<String> = merged
        .iter()
        .filter(|(_, (_, source))| source == "process env")
        .map(|(key, _)| key.clone())
        .collect();
    literal_keys.extend(literal_file_keys.iter().cloned());

    let mut entries: BTreeMap<String, EnvEntry> = BTreeMap::new();

    // Why: only interpolate values whose winning source is an env file
    // (`file_keys`, not overridden by `"process env"`, and not marked literal via
    // single quotes or `file:` loading). Inherited OS variables and mounted secret files
    // frequently contain literal `${...}` syntax unrelated to Rume; interpolating them
    // would fail boot or corrupt credentials on healthy environments.
    // Process-env, single-quoted, and `file:` values still remain in `vars` as lookup
    // targets so file variables can reference them, and `literal_keys` ensures they are
    // substituted verbatim without recursive `${...}` expansion.
    for (key, (value, source)) in &merged {
        let resolved_value = if file_keys.contains(key)
            && source != "process env"
            && !literal_file_keys.contains(key)
        {
            interpolate_value_with_literals(value, &vars, &literal_keys)?
        } else {
            value.clone()
        };
        let value = if is_secret_key(key) || value_looks_sensitive(&resolved_value) {
            EnvValue::Secret(SecretString::from(resolved_value))
        } else {
            EnvValue::Plain(resolved_value)
        };
        entries.insert(
            key.clone(),
            EnvEntry {
                value,
                source: source.clone(),
                from_file: file_keys.contains(key),
            },
        );
    }

    Ok(ResolvedEnv { entries })
}

/// Parse a `.env` file into raw `(key, value, is_single_quoted)` triples without expanding `${VAR}` references.
pub(crate) fn parse_dotenv(
    content: &str,
    path: &Path,
) -> Result<Vec<(String, String, bool)>, EnvError> {
    let mut entries = Vec::new();
    for (idx, raw_line) in content.lines().enumerate() {
        let line_no = idx + 1;
        // Why: editors on Windows commonly write a UTF-8 BOM; it would otherwise
        // become part of the first key (or break an initial comment).
        let raw_line = if idx == 0 {
            raw_line.strip_prefix('\u{feff}').unwrap_or(raw_line)
        } else {
            raw_line
        };
        let trimmed = raw_line.trim_start();
        if trimmed.is_empty() || trimmed.starts_with('#') {
            continue;
        }

        let after_export = trimmed
            .strip_prefix("export ")
            .or_else(|| trimmed.strip_prefix("export\t"))
            .map(str::trim_start)
            .unwrap_or(trimmed);

        let Some((raw_key, raw_val)) = after_export.split_once('=') else {
            return Err(EnvError::Dotenv {
                path: path.to_path_buf(),
                line: line_no,
                message: "missing '='".to_string(),
            });
        };

        let key = raw_key.trim();
        if key.is_empty() || key.chars().any(char::is_whitespace) {
            return Err(EnvError::Dotenv {
                path: path.to_path_buf(),
                line: line_no,
                message: "invalid variable name".to_string(),
            });
        }

        let (value, is_single_quoted) = parse_dotenv_value(raw_val, path, line_no)?;
        entries.push((key.to_string(), value, is_single_quoted));
    }
    Ok(entries)
}

/// Fuzzing-only entry point for the `.env` parser.
#[cfg(feature = "fuzzing")]
#[doc(hidden)]
pub fn fuzz_parse_dotenv(content: &str) -> Option<usize> {
    parse_dotenv(content, Path::new("<fuzz>"))
        .ok()
        .map(|entries| {
            for (key, _, _) in &entries {
                assert!(!key.is_empty() && !key.chars().any(char::is_whitespace));
            }
            entries.len()
        })
}

fn parse_dotenv_value(
    raw_val: &str,
    path: &Path,
    line_no: usize,
) -> Result<(String, bool), EnvError> {
    let val = raw_val.trim_start();
    if let Some(rest) = val.strip_prefix('"') {
        let mut out = String::new();
        let mut chars = rest.chars();
        let mut closed = false;
        while let Some(ch) = chars.next() {
            match ch {
                '"' => {
                    closed = true;
                    break;
                }
                '\\' => match chars.next() {
                    Some('n') => out.push('\n'),
                    Some('r') => out.push('\r'),
                    Some('t') => out.push('\t'),
                    Some('"') => out.push('"'),
                    Some('\\') => out.push('\\'),
                    Some(other) => {
                        out.push('\\');
                        out.push(other);
                    }
                    None => break,
                },
                other => out.push(other),
            }
        }
        if !closed {
            return Err(EnvError::Dotenv {
                path: path.to_path_buf(),
                line: line_no,
                message: "unclosed double quote".to_string(),
            });
        }
        let trailing = chars.as_str().trim_start();
        if !trailing.is_empty() && !trailing.starts_with('#') {
            return Err(EnvError::Dotenv {
                path: path.to_path_buf(),
                line: line_no,
                message: "unexpected trailing characters".to_string(),
            });
        }
        Ok((out, false))
    } else if let Some(rest) = val.strip_prefix('\'') {
        let Some((inner, trailing)) = rest.split_once('\'') else {
            return Err(EnvError::Dotenv {
                path: path.to_path_buf(),
                line: line_no,
                message: "unclosed single quote".to_string(),
            });
        };
        let trailing = trailing.trim_start();
        if !trailing.is_empty() && !trailing.starts_with('#') {
            return Err(EnvError::Dotenv {
                path: path.to_path_buf(),
                line: line_no,
                message: "unexpected trailing characters".to_string(),
            });
        }
        Ok((inner.to_string(), true))
    } else {
        // Strip inline `# comment` only when preceded by whitespace.
        let mut end = val.len();
        let mut prev_ws = false;
        for (i, ch) in val.char_indices() {
            if ch == '#' && prev_ws {
                end = i;
                break;
            }
            prev_ws = ch.is_whitespace();
        }
        Ok((val[..end].trim_end().to_string(), false))
    }
}

pub(crate) fn is_running_in_test() -> bool {
    if cfg!(test) {
        return true;
    }
    if let Ok(exe) = std::env::current_exe() {
        let path = exe.to_string_lossy();
        if path.contains("/deps/") || path.ends_with(".test") {
            return true;
        }
    }
    false
}

/// Returns `true` if `env_name` is a safe environment identifier (`^[A-Za-z0-9_-]+$`).
///
/// Why: `env_name` is interpolated into `.env.{env_name}` and `config/app.{env_name}.toml`
/// filenames; disallowing path separators, dots, and whitespace prevents path traversal.
pub(crate) fn is_valid_env_name(env_name: &str) -> bool {
    !env_name.is_empty()
        && env_name
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-')
}

pub(crate) fn validate_env_name(env_name: &str) -> Result<(), EnvError> {
    if is_valid_env_name(env_name) {
        Ok(())
    } else {
        Err(EnvError::Validation(format!(
            "invalid environment name '{env_name}': must match ^[A-Za-z0-9_-]+$"
        )))
    }
}

/// Resolve the active environment name.
///
/// Precedence: `RUME_ENV`, then `RAILS_ENV`, then `NODE_ENV`, then
/// `"test"` if running in test harness, otherwise `"development"`.
///
/// Values that fail `^[A-Za-z0-9_-]+$` validation are ignored to prevent path
/// traversal when callers construct `.env.<name>` or `app.<name>.toml` paths.
pub fn resolve_env_name() -> String {
    for var in ["RUME_ENV", "RAILS_ENV", "NODE_ENV"] {
        if let Ok(value) = std::env::var(var)
            && is_valid_env_name(&value)
        {
            return value;
        }
    }
    if is_running_in_test() {
        return "test".to_string();
    }
    "development".to_string()
}

/// Candidate files, from lowest to highest priority.
fn dotenv_candidates(dir: &Path, env_name: &str) -> Vec<(PathBuf, String)> {
    let is_test = env_name == "test" || env_name == "testing";

    let mut candidates = vec![
        (dir.join(".env"), ".env".to_string()),
        (
            dir.join(format!(".env.{env_name}")),
            format!(".env.{env_name}"),
        ),
    ];

    // .env.local is not loaded in test mode (to avoid local dev settings
    // interfering with tests). But .env.{env_name}.local IS loaded.
    if !is_test {
        candidates.push((dir.join(".env.local"), ".env.local".to_string()));
    }
    candidates.push((
        dir.join(format!(".env.{env_name}.local")),
        format!(".env.{env_name}.local"),
    ));

    // Lowest to highest priority.
    candidates
}

fn resolve_value(
    value: String,
    dir: &Path,
    allowed_absolute_dir: Option<&Path>,
) -> std::io::Result<(String, bool)> {
    // Escaped literal: "file\:not-a-path" -> "file:not-a-path".
    if let Some(rest) = value.strip_prefix("file\\:") {
        return Ok((format!("file:{rest}"), false));
    }

    if let Some(path) = value.strip_prefix("file:") {
        let absolute = Path::new(path).is_absolute();
        let full = if absolute {
            PathBuf::from(path)
        } else {
            dir.join(path)
        };

        // Resolve canonical path and enforce that it stays within `dir` (or the
        // explicitly allowed absolute secret directory) to prevent path
        // traversal (e.g. `file:../../etc/secrets/app.key`).
        // Why: fail closed on `fs::canonicalize` errors instead of falling back to raw paths,
        // and read `&canonical_full` rather than `&full` so dangling targets or symlink escapes
        // cannot bypass directory containment.
        let root = if absolute {
            allowed_absolute_dir.ok_or_else(|| {
                std::io::Error::new(
                    std::io::ErrorKind::PermissionDenied,
                    format!("file: absolute path is not allowed: {path}"),
                )
            })?
        } else {
            dir
        };
        let canonical_dir = fs::canonicalize(root)?;
        let canonical_full = fs::canonicalize(&full)?;
        if !canonical_full.starts_with(&canonical_dir) {
            return Err(std::io::Error::new(
                std::io::ErrorKind::PermissionDenied,
                format!("file: path escapes directory: {path}"),
            ));
        }

        let contents = fs::read_to_string(&canonical_full)?;
        // Environment values conventionally do not carry a trailing newline;
        // strip any CR/LF mix (e.g. `\r\n\r\n`) in one pass.
        Ok((contents.trim_end_matches(['\r', '\n']).to_string(), true))
    } else {
        Ok((value, false))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::env::interpolation::interpolate_value;

    #[test]
    fn get_exposes_secret_via_expose_secret() {
        // S-M2: get() exposes secret plaintext at consumption point.
        let dir = tempfile::tempdir().unwrap();
        let env_file = dir.path().join(".env");
        std::fs::write(&env_file, "APP_KEY=super-secret-value\n").unwrap();

        let resolved = load_merged_map_in(dir.path()).unwrap();

        assert_eq!(
            resolved.expose_secret("APP_KEY"),
            Some("super-secret-value")
        );
    }

    #[test]
    fn single_quoted_dotenv_values_are_never_interpolated() {
        let dir = tempfile::tempdir().unwrap();
        let env_file = dir.path().join(".env");
        std::fs::write(
            &env_file,
            "OTHER=expanded\nLITERAL='val${OTHER}'\nREF_LITERAL=\"pre-${LITERAL}\"\nDOUBLE=\"val${OTHER}\"\n",
        )
        .unwrap();

        let resolved =
            load_merged_map_for_env_with_vars(dir.path(), "test", std::iter::empty()).unwrap();
        assert_eq!(resolved.get("LITERAL"), Some("val${OTHER}"));
        assert_eq!(resolved.get("REF_LITERAL"), Some("pre-val${OTHER}"));
        assert_eq!(resolved.get("DOUBLE"), Some("valexpanded"));
    }

    #[test]
    fn absolute_secret_dir_is_opt_in() {
        let project = tempfile::tempdir().unwrap();
        let secrets = tempfile::tempdir().unwrap();
        let secret = secrets.path().join("token");
        std::fs::write(&secret, "s3cr3t\r\n\r\n").unwrap();
        let value = format!("file:{}", secret.display());

        // Without the opt-in an absolute path is rejected.
        assert!(resolve_value(value.clone(), project.path(), None).is_err());

        // With it, the file is read and CR/LF endings are stripped in one pass.
        let (resolved, from_file) =
            resolve_value(value, project.path(), Some(secrets.path())).unwrap();
        assert_eq!(resolved, "s3cr3t");
        assert!(from_file);
    }

    #[test]
    fn single_quoted_file_indirection_never_reads_the_disk() {
        // Single quotes are literal by definition: `'file:x'` must stay the
        // string `file:x`, not be resolved (and fail) as a secret file.
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(
            dir.path().join(".env"),
            "LITERAL_PATH='file:does_not_exist.key'\n",
        )
        .unwrap();

        let resolved =
            load_merged_map_for_env_with_vars(dir.path(), "test", std::iter::empty()).unwrap();
        assert_eq!(
            resolved.get("LITERAL_PATH"),
            Some("file:does_not_exist.key")
        );
    }

    #[test]
    fn utf8_bom_on_the_first_line_does_not_corrupt_the_key() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join(".env"), "\u{feff}FIRST=one\nSECOND=two\n").unwrap();

        let resolved =
            load_merged_map_for_env_with_vars(dir.path(), "test", std::iter::empty()).unwrap();
        assert_eq!(resolved.get("FIRST"), Some("one"));
        assert_eq!(resolved.get("SECOND"), Some("two"));
    }

    #[test]
    fn process_override_clears_file_provenance() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join(".env"), "HOST=file-host\nFILE_ONLY=kept\n").unwrap();

        let resolved = load_merged_map_for_env_with_vars(
            dir.path(),
            "test",
            [("HOST".to_string(), "process-host".to_string())],
        )
        .unwrap();

        assert_eq!(resolved.get("HOST"), Some("process-host"));
        assert!(
            !resolved.is_from_file("HOST"),
            "an overridden key is process-sourced, not file-sourced"
        );
        assert!(resolved.is_from_file("FILE_ONLY"));
    }

    #[test]
    fn file_value_traversal_is_rejected() {
        let dir = tempfile::tempdir().unwrap();
        assert!(
            resolve_value(
                "file:../../etc/secrets/app.key".to_string(),
                dir.path(),
                None
            )
            .is_err()
        );
    }

    #[test]
    fn file_value_absolute_path_is_rejected() {
        let dir = tempfile::tempdir().unwrap();
        assert!(resolve_value("file:/etc/passwd".to_string(), dir.path(), None).is_err());
    }

    #[test]
    fn file_value_normal_path_works() {
        let dir = tempfile::tempdir().unwrap();
        let file_path = dir.path().join("rume_env_test_file.txt");
        std::fs::write(&file_path, "test content").unwrap();
        let result = resolve_value("file:rume_env_test_file.txt".to_string(), dir.path(), None);
        assert!(result.is_ok());
        assert_eq!(result.unwrap(), ("test content".to_string(), true));
    }

    #[test]
    fn file_secret_containing_interpolation_syntax_is_preserved_verbatim() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("db.secret"), "p@ss${OTHER_VAR}word\n").unwrap();
        std::fs::write(
            dir.path().join(".env"),
            "OTHER_VAR=expanded\nDB_PASSWORD=file:db.secret\nCONN_STR=postgres://u:${DB_PASSWORD}@h/db\n",
        )
        .unwrap();

        let resolved =
            load_merged_map_for_env_with_vars(dir.path(), "test", std::iter::empty()).unwrap();
        assert_eq!(
            resolved.expose_secret("DB_PASSWORD"),
            Some("p@ss${OTHER_VAR}word")
        );
        assert_eq!(
            resolved.expose_secret("CONN_STR"),
            Some("postgres://u:p@ss${OTHER_VAR}word@h/db")
        );
    }

    #[test]
    fn file_value_nonexistent_and_symlink_escape_fail_closed() {
        let dir = tempfile::tempdir().unwrap();

        let missing_err = resolve_value("file:does_not_exist.key".to_string(), dir.path(), None)
            .expect_err("missing file: target must fail closed");
        assert_eq!(missing_err.kind(), std::io::ErrorKind::NotFound);

        let missing_dir = dir.path().join("nonexistent_subdir");
        let missing_dir_err = resolve_value("file:secret.key".to_string(), &missing_dir, None)
            .expect_err("nonexistent base dir must fail closed");
        assert_eq!(missing_dir_err.kind(), std::io::ErrorKind::NotFound);

        #[cfg(unix)]
        {
            let outside_dir = tempfile::tempdir().unwrap();
            let outside_secret = outside_dir.path().join("outside.key");
            std::fs::write(&outside_secret, "top-secret").unwrap();

            let escape_link = dir.path().join("escape.key");
            std::os::unix::fs::symlink(&outside_secret, &escape_link).unwrap();

            let escape_err = resolve_value("file:escape.key".to_string(), dir.path(), None)
                .expect_err("symlink pointing outside dir must be rejected");
            assert_eq!(escape_err.kind(), std::io::ErrorKind::PermissionDenied);
        }
    }

    // --- Sprint 2: environment resolution precedence tests ---

    #[test]
    fn interpolation_uses_process_overridden_value() {
        // Simulates the final merged map where process env has overridden a
        // file variable. A reference to that key resolves to the process
        // value, not the file value.
        let mut vars = BTreeMap::new();
        vars.insert("HOST".to_string(), "file-host".to_string());
        // Process env overrides HOST:
        vars.insert("HOST".to_string(), "process-host".to_string());

        assert_eq!(
            interpolate_value("https://${HOST}/api", &vars).unwrap(),
            "https://process-host/api"
        );
    }

    #[test]
    fn interpolation_process_refs_file_variable() {
        // A value can reference another variable in the same merged map,
        // simulating a process env variable referencing a file variable.
        let mut vars = BTreeMap::new();
        vars.insert("FILE_HOST".to_string(), "file-host".to_string());
        vars.insert(
            "PROCESS_URL".to_string(),
            "http://${FILE_HOST}:8080".to_string(),
        );

        assert_eq!(
            interpolate_value("${PROCESS_URL}", &vars).unwrap(),
            "http://file-host:8080"
        );
    }

    #[test]
    fn interpolation_file_refs_process_overridden_variable() {
        // A file variable referencing a process-overridden variable resolves
        // to the process value since both are in the same interpolation map.
        let mut vars = BTreeMap::new();
        vars.insert("BASE_HOST".to_string(), "file-host".to_string());
        // Process env override:
        vars.insert("BASE_HOST".to_string(), "process-host".to_string());
        vars.insert("URL".to_string(), "https://${BASE_HOST}/api".to_string());

        assert_eq!(
            interpolate_value("${URL}", &vars).unwrap(),
            "https://process-host/api"
        );
    }

    #[test]
    fn interpolation_file_refs_another_file_variable() {
        // Two file-sourced variables in the same .env file can reference each
        // other.
        let mut vars = BTreeMap::new();
        vars.insert("HOST".to_string(), "localhost".to_string());
        vars.insert("URL".to_string(), "http://${HOST}:3000".to_string());

        assert_eq!(
            interpolate_value("${URL}", &vars).unwrap(),
            "http://localhost:3000"
        );
    }

    fn insert_plain(resolved: &mut ResolvedEnv, key: &str, value: &str) {
        resolved.entries.insert(
            key.to_string(),
            EnvEntry {
                value: EnvValue::Plain(value.to_string()),
                source: "test".to_string(),
                from_file: false,
            },
        );
    }

    fn insert_secret(resolved: &mut ResolvedEnv, key: &str, value: &str) {
        resolved.entries.insert(
            key.to_string(),
            EnvEntry {
                value: EnvValue::Secret(SecretString::from(value.to_string())),
                source: "test".to_string(),
                from_file: false,
            },
        );
    }

    #[test]
    fn load_merged_map_keeps_secretness_with_value() {
        // A secret key written to a .env file must stay behind the explicit
        // secret accessor, never the plain lookup, avoiding plaintext exposure.
        let dir = tempfile::tempdir().unwrap();
        let env_file = dir.path().join(".env");
        std::fs::write(&env_file, "APP_KEY=super-secret-value\nHOST=localhost\n").unwrap();

        let resolved = load_merged_map_in(dir.path()).unwrap();

        assert!(resolved.get("APP_KEY").is_none());
        assert!(resolved.is_secret("APP_KEY"));
        assert_eq!(
            resolved.expose_secret("APP_KEY"),
            Some("super-secret-value")
        );
        assert_eq!(resolved.get("HOST"), Some("localhost"));
        assert!(!resolved.is_secret("HOST"));
    }

    #[test]
    fn raw_values_are_preserved_while_target_types_coerce() {
        // RC-03: raw env strings must reach typed extraction as literal
        // strings so `String`/`SecretString` fields succeed, while figment
        // still coerces to `u16`/`bool` when the target type requests it.
        //
        // Why: `String::parse::<Value>()` uses `FromStr`, which coerces
        // "001234" -> 123 (drops leading zeros), "true" -> Bool, "8080" ->
        // Num. A coerced Num/Bool cannot be deserialized into a String field,
        // so typed extraction would fail. Storing `Value::String` (raw) and
        // letting figment coerce on demand keeps "001234" intact for String
        // fields and still yields u16 8080 / bool true when requested.

        let mut resolved = ResolvedEnv::default();
        insert_plain(&mut resolved, "PIN", "001234");
        insert_plain(&mut resolved, "PORT", "8080");
        insert_plain(&mut resolved, "FLAG", "true");

        #[derive(serde::Deserialize)]
        #[serde(rename_all = "SCREAMING_SNAKE_CASE")]
        struct Typed {
            pin: String,
            port: u16,
            flag: bool,
        }

        let typed: Typed = load_from_resolved(resolved).unwrap();
        assert_eq!(typed.pin, "001234");
        assert_eq!(typed.port, 8080);
        assert!(typed.flag);
    }

    #[test]
    fn typed_collections_load_while_strings_stay_literal() {
        let mut resolved = ResolvedEnv::default();
        insert_plain(&mut resolved, "PORTS", "[8080,8081]");
        insert_plain(&mut resolved, "LABELS", "{env=\"prod\",tier=\"web\"}");
        insert_plain(&mut resolved, "RAW_LIST", "[8080,8081]");
        insert_plain(&mut resolved, "PIN", "001234");

        #[derive(serde::Deserialize)]
        #[serde(rename_all = "SCREAMING_SNAKE_CASE")]
        struct Typed {
            ports: Vec<u16>,
            labels: BTreeMap<String, String>,
            raw_list: String,
            pin: String,
        }

        let typed: Typed = load_from_resolved(resolved).unwrap();
        assert_eq!(typed.ports, vec![8080, 8081]);
        assert_eq!(typed.labels.get("env").map(String::as_str), Some("prod"));
        assert_eq!(typed.labels.get("tier").map(String::as_str), Some("web"));
        assert_eq!(typed.raw_list, "[8080,8081]");
        assert_eq!(typed.pin, "001234");
    }

    #[test]
    fn secret_type_error_redacts_quoted_list_without_leaking() {
        let mut resolved = ResolvedEnv::default();
        insert_secret(
            &mut resolved,
            "API_SECRET",
            "[\"top-secret-alpha\",\"top-secret-beta\"]",
        );

        #[derive(Debug, serde::Deserialize)]
        #[serde(rename_all = "SCREAMING_SNAKE_CASE")]
        struct BadSecret {
            #[allow(dead_code)]
            api_secret: u32,
        }

        let err = load_from_resolved::<BadSecret>(resolved).unwrap_err();
        let msg = err.to_string();
        assert!(
            !msg.contains("top-secret-alpha"),
            "error leaked first secret element"
        );
        assert!(
            !msg.contains("top-secret-beta"),
            "error leaked second secret element"
        );
        assert!(
            msg.contains("[REDACTED]"),
            "error should contain [REDACTED]"
        );

        // Non-secret diagnostic text must be preserved.
        let mut non_secret_resolved = ResolvedEnv::default();
        insert_plain(&mut non_secret_resolved, "PORT", "bad-port");

        #[derive(Debug, serde::Deserialize)]
        #[serde(rename_all = "SCREAMING_SNAKE_CASE")]
        struct BadPort {
            #[allow(dead_code)]
            port: u16,
        }

        let err = load_from_resolved::<BadPort>(non_secret_resolved).unwrap_err();
        let msg = err.to_string();
        assert!(
            msg.contains("bad-port"),
            "non-secret diagnostic value should be preserved"
        );
    }

    #[test]
    fn secret_alias_does_not_overwrite_exact_lowercase_key() {
        let mut resolved = ResolvedEnv::default();
        insert_plain(&mut resolved, "database_url", "postgres://localhost/dev_db");
        insert_secret(
            &mut resolved,
            "DATABASE_URL",
            "postgres://user:pass@prod/db",
        );
        insert_secret(&mut resolved, "API_TOKEN", "tok-123");

        #[derive(serde::Deserialize)]
        struct Typed {
            database_url: String,
            api_token: SecretString,
        }

        let typed: Typed = load_from_resolved(resolved).unwrap();
        assert_eq!(typed.database_url, "postgres://localhost/dev_db");
        assert_eq!(typed.api_token.expose_secret(), "tok-123");
    }

    #[test]
    fn debug_redacts_secret_values() {
        let mut resolved = ResolvedEnv::default();
        insert_secret(&mut resolved, "API_KEY", "super-secret-value");
        insert_plain(&mut resolved, "HOST", "localhost");

        let dbg = format!("{resolved:?}");
        assert!(!dbg.contains("super-secret-value"), "secret leaked: {dbg}");
        assert!(dbg.contains("[REDACTED]"));
        assert!(dbg.contains("localhost"));
    }

    #[test]
    fn invalid_env_name_is_rejected() {
        let temp = tempfile::tempdir().unwrap();
        for bad in ["../evil", "a/b", "a\\b", "", "prod.local", "dev space"] {
            let err = ResolvedEnv::load_for_env_in(temp.path(), bad).unwrap_err();
            assert!(
                matches!(err, EnvError::Validation(_)),
                "expected Validation error for env_name={bad:?}, got {err:?}"
            );
        }
    }

    #[test]
    fn valid_env_names_are_accepted() {
        for good in ["development", "test", "prod-1", "staging_eu_2"] {
            assert!(is_valid_env_name(good));
        }
    }

    #[test]
    fn cross_file_interpolation_resolves_after_layer_merge() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(
            dir.path().join(".env"),
            "HOST=dev.example.com\nURL=https://${HOST}\n",
        )
        .unwrap();
        std::fs::write(
            dir.path().join(".env.production"),
            "HOST=prod.example.com\n",
        )
        .unwrap();

        let resolved = ResolvedEnv::load_for_env_in(dir.path(), "production").unwrap();
        assert_eq!(resolved.get("URL"), Some("https://prod.example.com"));
    }

    #[test]
    fn process_env_value_is_interpolated_literally_without_recursing() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(
            dir.path().join(".env"),
            "URL=postgres://u:${DB_PASS}@h/db\n",
        )
        .unwrap();

        let resolved = ResolvedEnv::load_for_env_with_vars(
            dir.path(),
            "production",
            vec![("DB_PASS".to_string(), "p@ss${LITERAL}".to_string())],
        )
        .unwrap();
        assert_eq!(
            resolved.expose_value("URL"),
            Some("postgres://u:p@ss${LITERAL}@h/db")
        );
    }
}
