//! Live-reload development server for `rume dev`.
//!
//! Uses a pure-Rust debounced polling watcher (`std::fs::metadata`) instead of
//! OS-specific notification crates for deterministic behavior across Linux,
//! WSL, containers, and network filesystems with zero extra dependencies.

use std::collections::{BTreeMap, BTreeSet};
use std::net::SocketAddr;
use std::path::{Component, Path, PathBuf};
use std::process::Stdio;
use std::time::{Duration, Instant, SystemTime};

use console::style;
use tokio::sync::mpsc;

use crate::commands::dev_dashboard::{DashboardConfig, DashboardHandle, start as start_dashboard};
use crate::commands::dev_infra::{
    DEFAULT_STALE_AFTER, DevInfra, DockerRuntime, GcReport, InfraMode, InfraOutcome, InfraPlan,
    PlannedInfra, STATE_DIR, detect_branch, gc_stale_namespaces, namespace_for, should_gc,
};
use crate::commands::dev_logs::LogBuffer;
use crate::commands::dev_supervisor::{
    DevRole, ProcessSpawner, Supervisor, SupervisorCommand, SupervisorConfig, SupervisorReport,
};

/// Default application address for `rume dev` when nothing is configured.
pub const DEFAULT_APP_ADDR: &str = "127.0.0.1:3333";

/// Resolves the application address: an explicit `--app-addr` wins, then
/// `HOST`/`PORT` from the project's `.env`, then [`DEFAULT_APP_ADDR`].
fn resolve_app_addr(explicit: Option<SocketAddr>, root: &Path) -> SocketAddr {
    if let Some(addr) = explicit {
        return addr;
    }
    let mut host = "127.0.0.1".to_string();
    let mut port: u16 = 3333;
    if let Ok(contents) = std::fs::read_to_string(root.join(".env")) {
        for line in contents.lines() {
            let line = line.trim();
            if line.is_empty() || line.starts_with('#') {
                continue;
            }
            let Some((key, value)) = line.split_once('=') else {
                continue;
            };
            let value = value.trim().trim_matches(['"', '\'']);
            match key.trim() {
                "HOST" => host = value.to_string(),
                "PORT" => {
                    if let Ok(parsed) = value.parse() {
                        port = parsed;
                    }
                }
                _ => {}
            }
        }
    }
    format!("{host}:{port}")
        .parse()
        .unwrap_or_else(|_| DEFAULT_APP_ADDR.parse().expect("valid default app address"))
}

const DEFAULT_WATCH_PATHS: &[&str] = &["src", "config", "migrations", "sql", "Cargo.toml"];
const IGNORED_DIRS: &[&str] = &["target", ".git", ".hg", ".svn"];

#[allow(clippy::too_many_arguments)]
pub async fn run(
    bin: Option<String>,
    watch: Vec<PathBuf>,
    no_migrate: bool,
    debounce_ms: u64,
    roles: Vec<String>,
    infra_mode: InfraMode,
    keep: bool,
    fresh: bool,
    stale_after: Option<Duration>,
    no_ui: bool,
    ui_addr: SocketAddr,
    app_addr: Option<SocketAddr>,
) {
    let stale_after = stale_after.unwrap_or(DEFAULT_STALE_AFTER);
    let project_root = std::env::current_dir().unwrap_or_else(|_| PathBuf::from("."));
    let app_addr = resolve_app_addr(app_addr, &project_root);
    let roles = match parse_roles(&roles) {
        Ok(roles) => roles,
        Err(err) => {
            eprintln!("{}", style(format!("error: {err}")).red());
            std::process::exit(2);
        }
    };

    if roles.iter().any(|role| *role != DevRole::Server) {
        println!(
            "{}",
            style(
                "note: non-server roles run without binding HTTP; --role controls the supervised stack."
            )
            .yellow()
        );
    }

    let explicit_watch = !watch.is_empty();
    let mut watch_paths = resolve_watch_paths(watch);
    if watch_paths.is_empty() {
        if explicit_watch {
            eprintln!(
                "{}",
                style("error: none of the specified --watch paths exist").red()
            );
            std::process::exit(1);
        }
        watch_paths.push(PathBuf::from("."));
    }

    // Provision infrastructure before migrations: the migrator must target the
    // same database the supervised children will use.
    let branch = detect_branch(&project_root);
    let namespace = namespace_for(&project_root, branch.as_deref());
    let plan = match rume::env::ResolvedEnv::load() {
        Ok(env) => {
            // `DATABASE_URL` may also come from `[database] url` in config/app*.toml;
            // reuse the migrator's resolution so the plan matches what migrations see.
            let config_database_url = crate::commands::db::resolve_db_url().ok().flatten();
            InfraPlan::from_lookup(|key| {
                let value = env.expose_value(key).map(str::to_string);
                if key == "DATABASE_URL" {
                    value.or_else(|| config_database_url.clone())
                } else {
                    value
                }
            })
        }
        Err(err) => {
            eprintln!(
                "{}",
                style(format!(
                    "warning: failed to resolve environment for infrastructure planning: {err}"
                ))
                .yellow()
            );
            InfraPlan::from_lookup(|_| None)
        }
    };
    println!(
        "{}",
        style(format!(
            "Provisioning local infrastructure (namespace {namespace}, mode {}).",
            infra_mode.as_str()
        ))
        .cyan()
    );
    if should_gc(infra_mode, keep) {
        // Why: `--keep` and `--infra none` both promise not to touch
        // infrastructure, so the stale sweep only runs on managed runs. It
        // never touches the active namespace.
        let report = gc_stale_namespaces(
            &project_root.join(STATE_DIR),
            &namespace,
            stale_after,
            DockerRuntime::new(),
            rume::now(),
        )
        .await;
        print_gc_report(&report);
    }
    let mut infra =
        PlannedInfra::docker(plan, infra_mode, &project_root, namespace, keep).with_fresh(fresh);
    let infra_outcome = match infra.provision().await {
        Ok(outcome) => outcome,
        Err(err) => {
            eprintln!("{}", style(format!("error: {err}")).red());
            if let Err(err) = infra.shutdown().await {
                eprintln!("{}", style(format!("error: {err}")).red().bold());
            }
            std::process::exit(1);
        }
    };
    print_infra_outcome(&infra_outcome);

    if !no_migrate && Path::new("migrations").is_dir() {
        println!("{}", style("Running pending database migrations...").cyan());
        if let Err(err) = crate::commands::db::migrate_checked(
            infra_outcome.env.get("DATABASE_URL").map(String::as_str),
        )
        .await
        {
            eprintln!("{}", style(err).red());
            if let Err(err) = infra.shutdown().await {
                eprintln!("{}", style(format!("error: {err}")).red().bold());
            }
            std::process::exit(1);
        }
    }

    let log_buffer = LogBuffer::new(2000);
    let dev_token = uuid::Uuid::new_v4().to_string();
    let mut dashboard = if no_ui {
        None
    } else {
        match start_dashboard(
            ui_addr,
            DashboardConfig {
                app_addr,
                token: dev_token.clone().into(),
                logs: log_buffer.clone(),
            },
        )
        .await
        {
            Ok(handle) => {
                println!(
                    "{}",
                    style(format!("Dev dashboard: http://{}/", handle.addr))
                        .cyan()
                        .bold()
                );
                Some(handle)
            }
            Err(err) => {
                eprintln!(
                    "{}",
                    style(format!("warning: {err}; continuing without dashboard")).yellow()
                );
                None
            }
        }
    };

    let mut prev_snapshot = snapshot_tree(&watch_paths);
    let mut debouncer = Debouncer::new(Duration::from_millis(debounce_ms));
    let poll_ms = (debounce_ms / 3).clamp(50, 200);
    let mut tick = tokio::time::interval(Duration::from_millis(poll_ms));
    tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);

    let mut pending_spec: Option<CommandSpec> = None;

    'run: loop {
        let spec = match pending_spec.take() {
            Some(spec) => spec,
            None => match build_command_spec(bin.as_deref()).await {
                Ok(spec) => spec,
                Err(err) => {
                    eprintln!("{}", style(format!("error: {err}")).red());
                    if matches!(
                        wait_for_change(
                            &watch_paths,
                            &mut prev_snapshot,
                            &mut debouncer,
                            &mut tick
                        )
                        .await,
                        WaitOutcome::Interrupted
                    ) {
                        break 'run;
                    }
                    continue;
                }
            },
        };

        println!(
            "{}",
            style(format!(
                "Starting dev supervisor for role(s): {}.",
                roles
                    .iter()
                    .map(|role| role.as_str())
                    .collect::<Vec<_>>()
                    .join(", ")
            ))
            .green()
            .bold()
        );

        let spawner = ProcessSpawner::new(spec.program, spec.args)
            .with_log_buffer(log_buffer.clone())
            .with_dev_token(dev_token.clone())
            .with_env(infra_outcome.env.clone());
        let supervisor = Supervisor::new(
            spawner,
            SupervisorConfig {
                roles: roles.clone(),
                ..SupervisorConfig::default()
            },
        );
        let (commands_tx, mut commands_rx) = mpsc::channel(4);
        let mut supervisor_task =
            tokio::spawn(async move { supervisor.run(&mut commands_rx).await });

        loop {
            tokio::select! {
                _ = tokio::signal::ctrl_c() => {
                    println!("\n{}", style("Shutting down dev server...").yellow());
                    let _ = commands_tx.send(SupervisorCommand::Shutdown).await;
                    let report = supervisor_task.await.unwrap_or_default();
                    print_supervisor_report(&report);
                    break 'run;
                }
                result = &mut supervisor_task => {
                    let report = result.unwrap_or_default();
                    print_supervisor_report(&report);
                    break 'run;
                }
                _ = tick.tick() => {
                    let now = Instant::now();
                    let next_snapshot = snapshot_tree(&watch_paths);
                    let changed = diff_snapshots(&prev_snapshot, &next_snapshot);
                    if !changed.is_empty() {
                        prev_snapshot = next_snapshot;
                        debouncer.record_event(now);
                    }
                    if debouncer.should_fire(now) {
                        println!(
                            "{}",
                            style("Change detected, rebuilding...").cyan().bold()
                        );
                        match build_command_spec(bin.as_deref()).await {
                            Ok(new_spec) => {
                                let _ = commands_tx.send(SupervisorCommand::Shutdown).await;
                                let report = supervisor_task.await.unwrap_or_default();
                                print_supervisor_report(&report);
                                pending_spec = Some(new_spec);
                                break;
                            }
                            Err(err) => {
                                eprintln!("{}", style(format!("error: {err}")).red());
                                println!(
                                    "{}",
                                    style("Keeping the running dev server; waiting for the next change...").yellow()
                                );
                            }
                        }
                    }
                }
            }
        }
    }

    stop_dashboard(&mut dashboard).await;
    // Why: the supervisor has already drained every child; infrastructure is
    // the last thing to go so no server is ever left pointing at a dead service.
    if let Err(err) = infra.shutdown().await {
        eprintln!("{}", style(format!("error: {err}")).red().bold());
        std::process::exit(1);
    }
}

/// A resolved command that launches the application binary (or `cargo run` fallback).
#[derive(Debug, Clone)]
struct CommandSpec {
    program: std::ffi::OsString,
    args: Vec<String>,
}

fn parse_roles(raw: &[String]) -> Result<Vec<DevRole>, String> {
    if raw.is_empty() {
        return Ok(vec![DevRole::Server]);
    }

    let mut roles = BTreeSet::new();
    for value in raw {
        for part in value.split(',') {
            let part = part.trim();
            if part.is_empty() {
                continue;
            }
            let role = DevRole::parse(part).ok_or_else(|| {
                format!("unknown dev role '{part}' (expected server, worker, scheduler, or relay)")
            })?;
            roles.insert(role);
        }
    }

    if roles.is_empty() {
        Ok(vec![DevRole::Server])
    } else {
        Ok(roles.into_iter().collect())
    }
}

enum WaitOutcome {
    Changed,
    Interrupted,
}

async fn wait_for_change(
    watch_paths: &[PathBuf],
    prev_snapshot: &mut BTreeMap<PathBuf, (u64, SystemTime)>,
    debouncer: &mut Debouncer,
    tick: &mut tokio::time::Interval,
) -> WaitOutcome {
    loop {
        tokio::select! {
            _ = tokio::signal::ctrl_c() => return WaitOutcome::Interrupted,
            _ = tick.tick() => {
                let now = Instant::now();
                let next_snapshot = snapshot_tree(watch_paths);
                if !diff_snapshots(prev_snapshot, &next_snapshot).is_empty() {
                    *prev_snapshot = next_snapshot;
                    debouncer.record_event(now);
                }
                if debouncer.should_fire(now) {
                    return WaitOutcome::Changed;
                }
            }
        }
    }
}

async fn stop_dashboard(dashboard: &mut Option<DashboardHandle>) {
    if let Some(handle) = dashboard.take() {
        handle.shutdown().await;
    }
}

fn print_infra_outcome(outcome: &InfraOutcome) {
    for warning in &outcome.warnings {
        eprintln!("{}", style(format!("warning: {warning}")).yellow().bold());
    }
    for service in &outcome.services {
        println!(
            "  {:<10} {:<9} {}",
            service.kind.as_str(),
            service.source.as_str(),
            service.endpoint.as_deref().unwrap_or("-")
        );
    }
}

fn print_gc_report(report: &GcReport) {
    for warning in &report.warnings {
        eprintln!("{}", style(format!("warning: {warning}")).yellow());
    }
    for namespace in &report.removed {
        println!(
            "{}",
            style(format!("Swept stale dev namespace {namespace}.")).cyan()
        );
    }
}

fn print_supervisor_report(report: &SupervisorReport) {
    if let Some(role) = report.crash_loop {
        eprintln!(
            "{}",
            style(format!(
                "error: {} crashed repeatedly; dev server stopped",
                role.as_str()
            ))
            .red()
            .bold()
        );
    }
    for drained in &report.drained {
        if !drained.drained {
            eprintln!(
                "{}",
                style(format!(
                    "warning: {} did not drain within the timeout",
                    drained.role.as_str()
                ))
                .yellow()
            );
        }
    }
    for err in &report.errors {
        eprintln!("{}", style(format!("error: {err}")).red());
    }
}

fn resolve_watch_paths(watch: Vec<PathBuf>) -> Vec<PathBuf> {
    if watch.is_empty() {
        DEFAULT_WATCH_PATHS
            .iter()
            .map(PathBuf::from)
            .filter(|p| p.exists())
            .collect()
    } else {
        watch.into_iter().filter(|p| p.exists()).collect()
    }
}

/// Builds the argument list for `cargo build --message-format=json-render-diagnostics`.
pub fn build_cargo_build_args(bin: Option<&str>) -> Vec<String> {
    let mut args = vec![
        "build".to_string(),
        "--message-format=json-render-diagnostics".to_string(),
    ];
    if let Some(name) = bin {
        args.push("--bin".to_string());
        args.push(name.to_string());
    }
    args
}

/// Parses `cargo build --message-format=json-render-diagnostics` stdout to locate the compiled
/// binary executable.
fn parse_cargo_executable_from_json(stdout: &str, bin: Option<&str>) -> Option<PathBuf> {
    let mut fallback: Option<PathBuf> = None;
    for line in stdout.lines() {
        let Ok(msg) = serde_json::from_str::<serde_json::Value>(line) else {
            continue;
        };
        if msg.get("reason").and_then(serde_json::Value::as_str) != Some("compiler-artifact") {
            continue;
        }
        let is_bin = msg
            .get("target")
            .and_then(|t| t.get("kind"))
            .and_then(serde_json::Value::as_array)
            .is_some_and(|kinds| kinds.iter().any(|k| k.as_str() == Some("bin")));
        if !is_bin {
            continue;
        }
        let Some(executable) = msg.get("executable").and_then(serde_json::Value::as_str) else {
            continue;
        };
        let target_name = msg
            .get("target")
            .and_then(|t| t.get("name"))
            .and_then(serde_json::Value::as_str);
        if let Some(wanted) = bin {
            if target_name == Some(wanted) {
                return Some(PathBuf::from(executable));
            }
        } else {
            fallback = Some(PathBuf::from(executable));
        }
    }
    fallback
}

/// Builds the application once and resolves what the supervisor should launch.
///
/// Prefers the compiled executable from `cargo build --message-format=json` so
/// terminating a role kills the real server, not a `cargo run` wrapper. Falls
/// back to `cargo run` only when Cargo emits no binary artifact.
async fn build_command_spec(bin: Option<&str>) -> Result<CommandSpec, String> {
    let build_args = build_cargo_build_args(bin);
    let output = tokio::process::Command::new("cargo")
        .args(&build_args)
        .stdout(Stdio::piped())
        .stderr(Stdio::inherit())
        .output()
        .await
        .map_err(|err| format!("failed to run cargo build: {err}"))?;

    if !output.status.success() {
        return Err(format!("cargo build failed ({})", output.status));
    }

    let stdout = String::from_utf8_lossy(&output.stdout);
    if let Some(executable) = parse_cargo_executable_from_json(&stdout, bin) {
        return Ok(CommandSpec {
            program: executable.into_os_string(),
            args: Vec::new(),
        });
    }

    Ok(CommandSpec {
        program: "cargo".into(),
        args: build_cargo_run_args(bin)
            .into_iter()
            .chain(std::iter::once("--".to_string()))
            .collect(),
    })
}

/// Returns `true` for VCS/build directories and editor swap/backup files.
pub fn should_ignore_path(path: &Path) -> bool {
    for comp in path.components() {
        if let Component::Normal(part) = comp
            && let Some(s) = part.to_str()
            && IGNORED_DIRS.contains(&s)
        {
            return true;
        }
    }

    if let Some(name) = path.file_name().and_then(|n| n.to_str())
        && (name.ends_with(".swp")
            || name.ends_with(".swo")
            || name.ends_with('~')
            || name.starts_with(".#"))
    {
        return true;
    }

    false
}

/// Walks `roots` recursively and records `(len, modified)` for every non-ignored file.
pub fn snapshot_tree(roots: &[PathBuf]) -> BTreeMap<PathBuf, (u64, SystemTime)> {
    let mut snapshot = BTreeMap::new();
    for root in roots {
        collect_snapshot(root, &mut snapshot);
    }
    snapshot
}

fn collect_snapshot(path: &Path, out: &mut BTreeMap<PathBuf, (u64, SystemTime)>) {
    // Why: `walkdir::WalkDir` with `follow_links(false)` prevents directory symlink
    // cycles from causing unbounded recursion while `filter_entry` prunes ignored
    // directories (e.g. `target/`, `.git/`) before descending into them.
    for entry in walkdir::WalkDir::new(path)
        .follow_links(false)
        .into_iter()
        .filter_entry(|e| !should_ignore_path(e.path()))
        .flatten()
    {
        if entry.file_type().is_file()
            && let Ok(meta) = entry.metadata()
        {
            let modified = meta.modified().unwrap_or(SystemTime::UNIX_EPOCH);
            out.insert(entry.into_path(), (meta.len(), modified));
        }
    }
}

/// Returns a deterministic list of created, modified, or deleted paths between two snapshots.
pub fn diff_snapshots(
    prev: &BTreeMap<PathBuf, (u64, SystemTime)>,
    next: &BTreeMap<PathBuf, (u64, SystemTime)>,
) -> Vec<PathBuf> {
    let mut changed = BTreeSet::new();

    for (path, meta) in next {
        if prev.get(path) != Some(meta) {
            changed.insert(path.clone());
        }
    }

    for path in prev.keys() {
        if !next.contains_key(path) {
            changed.insert(path.clone());
        }
    }

    changed.into_iter().collect()
}

/// Coalesces rapid change events into a single trigger after `window` of quiet time.
pub struct Debouncer {
    window: Duration,
    last_event: Option<Instant>,
}

impl Debouncer {
    pub fn new(window: Duration) -> Self {
        Self {
            window,
            last_event: None,
        }
    }

    pub fn record_event(&mut self, at: Instant) {
        self.last_event = Some(at);
    }

    pub fn should_fire(&mut self, now: Instant) -> bool {
        match self.last_event {
            Some(last) if now.saturating_duration_since(last) >= self.window => {
                self.last_event = None;
                true
            }
            _ => false,
        }
    }
}

/// Builds the argument list for `cargo` (`["run"]` or `["run", "--bin", <name>]`).
pub fn build_cargo_run_args(bin: Option<&str>) -> Vec<String> {
    let mut args = vec!["run".to_string()];
    if let Some(name) = bin {
        args.push("--bin".to_string());
        args.push(name.to_string());
    }
    args
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;
    use tempfile::TempDir;

    #[test]
    fn ignore_filter_skips_target_git_and_swap_files() {
        assert!(should_ignore_path(Path::new("target/debug/app")));
        assert!(should_ignore_path(Path::new(".git/HEAD")));
        assert!(should_ignore_path(Path::new("src/.main.rs.swp")));
        assert!(should_ignore_path(Path::new("src/main.rs~")));
        assert!(should_ignore_path(Path::new(".hg/store")));
        assert!(should_ignore_path(Path::new(".svn/entries")));

        assert!(!should_ignore_path(Path::new("src/main.rs")));
        assert!(!should_ignore_path(Path::new("config/app.toml")));
        assert!(!should_ignore_path(Path::new("migrations/001.up.sql")));
    }

    #[test]
    fn snapshot_diff_detects_create_modify_and_delete() {
        let dir = TempDir::new().expect("create temp dir");
        let root = dir.path().to_path_buf();

        let src_dir = root.join("src");
        let target_dir = root.join("target");
        fs::create_dir_all(&src_dir).expect("create src dir");
        fs::create_dir_all(&target_dir).expect("create target dir");

        let main_rs = src_dir.join("main.rs");
        let lib_rs = src_dir.join("lib.rs");
        let ignored_bin = target_dir.join("app");

        fs::write(&main_rs, "fn main() {}").expect("write main.rs");
        fs::write(&lib_rs, "pub fn a() {}").expect("write lib.rs");
        fs::write(&ignored_bin, "binary").expect("write target/app");

        let snap0 = snapshot_tree(std::slice::from_ref(&root));
        assert!(snap0.contains_key(&main_rs));
        assert!(snap0.contains_key(&lib_rs));
        assert!(!snap0.contains_key(&ignored_bin));

        // Create a new file, modify an existing file (different length), delete another.
        let extra_rs = src_dir.join("extra.rs");
        fs::write(&extra_rs, "pub fn extra() {}").expect("create extra.rs");
        fs::write(&main_rs, "fn main() { println!(\"hi\"); }").expect("modify main.rs");
        fs::remove_file(&lib_rs).expect("delete lib.rs");
        fs::write(&ignored_bin, "updated binary").expect("modify ignored target/app");

        let snap1 = snapshot_tree(std::slice::from_ref(&root));
        let diff = diff_snapshots(&snap0, &snap1);

        assert!(diff.contains(&extra_rs), "expected created file in diff");
        assert!(diff.contains(&main_rs), "expected modified file in diff");
        assert!(diff.contains(&lib_rs), "expected deleted file in diff");
        assert!(
            !diff.contains(&ignored_bin),
            "target/ file must remain ignored"
        );
    }

    #[test]
    fn debouncer_coalesces_events_within_window() {
        let mut debouncer = Debouncer::new(Duration::from_millis(300));
        let t0 = Instant::now();

        debouncer.record_event(t0);
        assert!(!debouncer.should_fire(t0 + Duration::from_millis(100)));

        debouncer.record_event(t0 + Duration::from_millis(150));
        assert!(!debouncer.should_fire(t0 + Duration::from_millis(350)));

        assert!(debouncer.should_fire(t0 + Duration::from_millis(450)));
        assert!(!debouncer.should_fire(t0 + Duration::from_millis(600)));
    }

    #[test]
    fn build_cargo_run_args_handles_default_and_named_bin() {
        assert_eq!(build_cargo_run_args(None), vec!["run".to_string()]);
        assert_eq!(
            build_cargo_run_args(Some("api")),
            vec!["run".to_string(), "--bin".to_string(), "api".to_string()]
        );
    }

    #[cfg(unix)]
    #[test]
    fn snapshot_tree_handles_directory_symlink_cycle_without_overflow() {
        let dir = TempDir::new().expect("create temp dir");
        let root = dir.path().to_path_buf();
        let src_dir = root.join("src");
        fs::create_dir_all(&src_dir).expect("create src dir");
        let main_rs = src_dir.join("main.rs");
        fs::write(&main_rs, "fn main() {}").expect("write main.rs");

        // Create a directory symlink loop: src/loop -> root
        std::os::unix::fs::symlink(&root, src_dir.join("loop")).expect("create symlink loop");

        let snap = snapshot_tree(std::slice::from_ref(&root));
        assert!(snap.contains_key(&main_rs));
    }

    #[test]
    fn build_cargo_build_args_uses_json_render_diagnostics() {
        assert_eq!(
            build_cargo_build_args(None),
            vec![
                "build".to_string(),
                "--message-format=json-render-diagnostics".to_string()
            ]
        );
        assert_eq!(
            build_cargo_build_args(Some("api")),
            vec![
                "build".to_string(),
                "--message-format=json-render-diagnostics".to_string(),
                "--bin".to_string(),
                "api".to_string()
            ]
        );
    }

    #[test]
    fn parse_cargo_executable_from_json_selects_matching_bin() {
        let stdout = concat!(
            r#"{"reason":"compiler-artifact","target":{"name":"build-script-build","kind":["custom-build"]},"executable":"/tmp/target/debug/build/foo/build-script-build"}"#,
            "\n",
            r#"{"reason":"compiler-artifact","target":{"name":"helper","kind":["bin"]},"executable":"/tmp/target/debug/helper"}"#,
            "\n",
            r#"{"reason":"compiler-artifact","target":{"name":"api","kind":["bin"]},"executable":"/tmp/target/debug/api"}"#,
            "\n",
            r#"{"reason":"compiler-artifact","target":{"name":"post-build","kind":["custom-build"]},"executable":"/tmp/target/debug/build/bar/build-script-build"}"#,
            "\n"
        );
        assert_eq!(
            parse_cargo_executable_from_json(stdout, Some("helper")),
            Some(PathBuf::from("/tmp/target/debug/helper"))
        );
        assert_eq!(
            parse_cargo_executable_from_json(stdout, None),
            Some(PathBuf::from("/tmp/target/debug/api"))
        );
        assert_eq!(
            parse_cargo_executable_from_json(stdout, Some("missing")),
            None
        );
        assert_eq!(
            parse_cargo_executable_from_json(stdout, Some("build-script-build")),
            None
        );
    }

    #[test]
    fn app_addr_prefers_explicit_then_dotenv_then_default() {
        let dir = TempDir::new().expect("temp dir");
        let explicit: SocketAddr = "127.0.0.1:4000".parse().expect("addr");
        assert_eq!(resolve_app_addr(Some(explicit), dir.path()), explicit);
        assert_eq!(
            resolve_app_addr(None, dir.path()),
            DEFAULT_APP_ADDR.parse::<SocketAddr>().expect("default")
        );

        fs::write(
            dir.path().join(".env"),
            "HOST=0.0.0.0\nPORT=8080\n# PORT=1\n",
        )
        .expect("write .env");
        assert_eq!(
            resolve_app_addr(None, dir.path()),
            "0.0.0.0:8080".parse::<SocketAddr>().expect("from .env")
        );
    }

    #[test]
    fn role_parsing_defaults_to_server_and_rejects_unknown_roles() {
        assert_eq!(parse_roles(&[]).expect("default"), vec![DevRole::Server]);
        assert_eq!(
            parse_roles(&["server,worker".to_string(), "relay".to_string()]).expect("known roles"),
            vec![DevRole::Server, DevRole::Worker, DevRole::Relay]
        );
        assert!(parse_roles(&["nope".to_string()]).is_err());
    }
}
