//! Integration test: verify that `rume new` generates a portable project,
//! local development path overrides work, all generators produce compilable code,
//! conflict detection prevents overwriting, and CLI inspection commands return
//! valid machine-readable JSON.
//!
//! This is the CI quality gate for Milestone 2: a scaffold or generator that
//! does not compile or produce valid outputs is a defect.

mod common;

use crate::common::framework_path;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;
use tempfile::TempDir;

fn rume_binary() -> String {
    std::env::var("CARGO_BIN_EXE_rume").expect(
        "CARGO_BIN_EXE_rume is not set — the `rume` binary must be built before running this test",
    )
}

fn run_command(cmd: &mut Command) -> bool {
    let status = cmd.status().expect("failed to spawn command");
    status.success()
}

/// Shared build directory for generated projects.
///
/// Each generated project builds the whole framework dependency tree while
/// the project itself lives under `TMPDIR`, which is often a small tmpfs: two
/// tests building in parallel can exhaust it mid-link. Keep the artifacts next
/// to the workspace target directory instead, where parallel projects also
/// reuse each other's compiled dependencies.
fn generated_target_dir() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("../../target/generated-projects")
}

fn cargo_run(dir: &Path, args: &[&str]) -> bool {
    run_command(
        Command::new("cargo")
            .args(args)
            .env("CARGO_TARGET_DIR", generated_target_dir())
            .current_dir(dir),
    )
}

#[test]
fn new_project_defaults_to_portable_dependency() {
    let tmp_dir = TempDir::new().expect("failed to create temp directory");
    let project_name = "portable-project";

    // Run `rume new <name>` without path override
    let status = Command::new(rume_binary())
        .arg("new")
        .arg(project_name)
        .current_dir(tmp_dir.path())
        .status()
        .expect("failed to run `rume new`");
    assert!(status.success(), "`rume new` should succeed");

    let cargo_toml_path = tmp_dir.path().join(project_name).join("Cargo.toml");
    let content = fs::read_to_string(&cargo_toml_path).expect("read generated Cargo.toml");

    // Must depend on published version without local path
    assert!(
        content.contains("version = \"0.1.0\""),
        "Generated Cargo.toml should contain portable version dependency, got:\n{content}"
    );
    assert!(
        !content.contains("path ="),
        "Generated Cargo.toml should not contain path dependency in portable mode"
    );
}

#[test]
fn generated_project_compiles_and_tests_pass_with_all_generators() {
    let project_name = "rume-test-project";
    let tmp_dir = TempDir::new().expect("failed to create temp directory");
    let project_path = tmp_dir.path().join(project_name);

    // 1. Run `rume new <name> --path <framework_path>`
    let status = Command::new(rume_binary())
        .arg("new")
        .arg(project_name)
        .arg("--path")
        .arg(framework_path())
        .current_dir(tmp_dir.path())
        .status()
        .expect("could not run `rume new`");
    assert!(status.success(), "`rume new {project_name}` should succeed");

    // Verify local development path override was injected into Cargo.toml
    let cargo_toml =
        fs::read_to_string(project_path.join("Cargo.toml")).expect("read generated Cargo.toml");
    assert!(
        cargo_toml.contains("path ="),
        "Cargo.toml must contain path override"
    );

    // 2. Run `cargo fmt --check` in the generated project
    let fmt_ok = run_command(
        Command::new("cargo")
            .arg("fmt")
            .arg("--check")
            .current_dir(&project_path),
    );
    assert!(
        fmt_ok,
        "`cargo fmt --check` should pass in generated project"
    );

    // 3. Run `cargo clippy -- -D warnings` and `cargo check`
    let clippy_ok = cargo_run(&project_path, &["clippy", "--", "-D", "warnings"]);
    assert!(
        clippy_ok,
        "`cargo clippy -- -D warnings` should pass in generated project"
    );
    let check_ok = cargo_run(&project_path, &["check"]);
    assert!(check_ok, "`cargo check` should pass in generated project");

    // 4. Run `cargo test` in the generated project
    let test_ok = cargo_run(&project_path, &["test"]);
    assert!(test_ok, "`cargo test` should pass in generated project");

    // 5. Exercise ALL supported generators:
    //    handler, resource, middleware, model, service
    for (kind, name) in [
        ("handler", "comments"),
        ("resource", "articles"),
        ("middleware", "auth"),
        ("model", "user"),
        ("service", "billing"),
        ("module", "payments"),
    ] {
        let gen_ok = run_command(
            Command::new(rume_binary())
                .arg("generate")
                .arg(kind)
                .arg(name)
                .current_dir(&project_path),
        );
        assert!(
            gen_ok,
            "`rume generate {kind} {name}` should succeed in generated project"
        );
    }

    // 6. Verify conflict detection (C4): generating an existing component fails safely
    let duplicate_status = Command::new(rume_binary())
        .arg("generate")
        .arg("model")
        .arg("user")
        .current_dir(&project_path)
        .status()
        .expect("run duplicate generate");
    assert!(
        !duplicate_status.success(),
        "Generating existing model should fail with conflict error"
    );

    // 7. Check that all generated components compile cleanly with no errors
    let check_after_gen = cargo_run(&project_path, &["check"]);
    assert!(
        check_after_gen,
        "`cargo check` should pass after running all generators"
    );

    // 8. Clippy and tests after running all generators
    let clippy_after_gen = cargo_run(&project_path, &["clippy", "--", "-D", "warnings"]);
    assert!(
        clippy_after_gen,
        "`cargo clippy -- -D warnings` should pass after running all generators"
    );
    let test_after_gen = cargo_run(&project_path, &["test"]);
    assert!(
        test_after_gen,
        "`cargo test` should pass after running all generators"
    );

    // 9. Verify CLI Command Contracts & JSON output (C5):
    //    a. `rume list:routes --json`
    let list_routes_output = Command::new(rume_binary())
        .arg("list:routes")
        .arg("--json")
        .current_dir(&project_path)
        .output()
        .expect("execute list:routes --json");
    if !list_routes_output.status.success() {
        panic!(
            "`rume list:routes --json` failed:\nstdout: {}\nstderr: {}",
            String::from_utf8_lossy(&list_routes_output.stdout),
            String::from_utf8_lossy(&list_routes_output.stderr)
        );
    }
    let routes_json = String::from_utf8_lossy(&list_routes_output.stdout);
    let parsed_routes: serde_json::Value =
        serde_json::from_str(&routes_json).expect("list:routes --json must return valid JSON");
    assert!(
        parsed_routes.is_array(),
        "list:routes JSON output must be an array"
    );
    let routes_arr = parsed_routes.as_array().unwrap();
    // Check that generated routes are present in the runtime route registry
    let paths: Vec<&str> = routes_arr
        .iter()
        .filter_map(|r| r.get("path").and_then(|p| p.as_str()))
        .collect();
    assert!(
        paths.contains(&"/comments"),
        "Route registry must contain /comments from handler generator"
    );
    assert!(
        paths.contains(&"/articles"),
        "Route registry must contain /articles from resource generator"
    );

    //    b. `rume doctor --format json`
    let doctor_output = Command::new(rume_binary())
        .arg("doctor")
        .arg("--format")
        .arg("json")
        .current_dir(&project_path)
        .output()
        .expect("execute doctor --format json");
    if !doctor_output.status.success() {
        panic!(
            "`rume doctor --format json` failed:\nstdout: {}\nstderr: {}",
            String::from_utf8_lossy(&doctor_output.stdout),
            String::from_utf8_lossy(&doctor_output.stderr)
        );
    }
    let doctor_json = String::from_utf8_lossy(&doctor_output.stdout);
    let parsed_doctor: serde_json::Value =
        serde_json::from_str(&doctor_json).expect("doctor JSON must be valid");
    assert!(
        parsed_doctor.get("checks").is_some(),
        "doctor JSON must have 'checks' field"
    );

    //    c. `rume env check --format json`
    let env_output = Command::new(rume_binary())
        .arg("env")
        .arg("check")
        .arg("--format")
        .arg("json")
        .current_dir(&project_path)
        .output()
        .expect("execute env check --format json");
    if !env_output.status.success() {
        panic!(
            "`rume env check --format json` failed:\nstdout: {}\nstderr: {}",
            String::from_utf8_lossy(&env_output.stdout),
            String::from_utf8_lossy(&env_output.stderr)
        );
    }
    let env_json = String::from_utf8_lossy(&env_output.stdout);
    let parsed_env: serde_json::Value =
        serde_json::from_str(&env_json).expect("env check JSON must be valid");
    assert!(
        parsed_env.get("resolved").is_some(),
        "env check JSON must have 'resolved' field"
    );

    //    d. `rume config check --format json`
    let config_output = Command::new(rume_binary())
        .arg("config")
        .arg("check")
        .arg("--format")
        .arg("json")
        .current_dir(&project_path)
        .output()
        .expect("execute config check --format json");
    if !config_output.status.success() {
        panic!(
            "`rume config check --format json` failed:\nstdout: {}\nstderr: {}",
            String::from_utf8_lossy(&config_output.stdout),
            String::from_utf8_lossy(&config_output.stderr)
        );
    }
    let config_json = String::from_utf8_lossy(&config_output.stdout);
    let parsed_config: serde_json::Value =
        serde_json::from_str(&config_json).expect("config check JSON must be valid");
    assert!(
        parsed_config.get("config").is_some(),
        "config check JSON must have 'config' field"
    );

    //    e. Standardized --json flag across commands:
    //       - rume doctor --json
    let doctor_json_flag = Command::new(rume_binary())
        .arg("doctor")
        .arg("--json")
        .current_dir(&project_path)
        .output()
        .expect("execute doctor --json");
    assert!(doctor_json_flag.status.success());
    let parsed: serde_json::Value = serde_json::from_slice(&doctor_json_flag.stdout)
        .expect("doctor --json output must be valid JSON");
    assert!(parsed.get("checks").is_some());

    //       - rume env check --json
    let env_json_flag = Command::new(rume_binary())
        .arg("env")
        .arg("check")
        .arg("--json")
        .current_dir(&project_path)
        .output()
        .expect("execute env check --json");
    assert!(env_json_flag.status.success());
    let parsed: serde_json::Value = serde_json::from_slice(&env_json_flag.stdout)
        .expect("env check --json output must be valid JSON");
    assert!(parsed.get("resolved").is_some());

    //       - rume config check --json
    let config_json_flag = Command::new(rume_binary())
        .arg("config")
        .arg("check")
        .arg("--json")
        .current_dir(&project_path)
        .output()
        .expect("execute config check --json");
    assert!(config_json_flag.status.success());
    let parsed: serde_json::Value = serde_json::from_slice(&config_json_flag.stdout)
        .expect("config check --json output must be valid JSON");
    assert!(parsed.get("config").is_some());

    //       - rume config explain app.name --json
    let explain_json = Command::new(rume_binary())
        .arg("config")
        .arg("explain")
        .arg("app.name")
        .arg("--json")
        .current_dir(&project_path)
        .output()
        .expect("execute config explain app.name --json");
    assert!(explain_json.status.success());
    let parsed: serde_json::Value = serde_json::from_slice(&explain_json.stdout)
        .expect("config explain --json output must be valid JSON");
    assert_eq!(parsed.get("key").and_then(|k| k.as_str()), Some("app.name"));

    // 10. `rume codegen --dry-run` succeeds against the generated project
    //     (folded in from the former cli_workflows.rs, which duplicated this
    //     whole scaffold + check sequence just to reach it).
    let codegen_ok = run_command(
        Command::new(rume_binary())
            .arg("codegen")
            .arg("--dry-run")
            .current_dir(&project_path),
    );
    assert!(codegen_ok, "`rume codegen --dry-run` should succeed");

    // 11. Every inspection command boots the generated app and emits its
    //     machine-readable artifact.
    let rume = |args: &[&str]| -> std::process::Output {
        let output = Command::new(rume_binary())
            .args(args)
            .current_dir(&project_path)
            .output()
            .unwrap_or_else(|err| panic!("execute `rume {}`: {err}", args.join(" ")));
        assert!(
            output.status.success(),
            "`rume {}` failed:\nstdout: {}\nstderr: {}",
            args.join(" "),
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        );
        output
    };

    let inspect = rume(&["inspect", "--compact"]);
    let inspect_json: serde_json::Value =
        serde_json::from_slice(&inspect.stdout).expect("`rume inspect` must emit JSON");
    assert!(
        inspect_json.get("project").is_some(),
        "inspect JSON must describe the project: {inspect_json}"
    );

    let mcp = rume(&["mcp", "--json", "--no-openapi"]);
    let mcp_json: serde_json::Value =
        serde_json::from_slice(&mcp.stdout).expect("`rume mcp --json` must emit JSON");
    assert!(
        mcp_json.get("tools").is_some() || mcp_json.is_array(),
        "mcp JSON must list tools/resources: {mcp_json}"
    );

    for command in ["ai:rules", "ai:context"] {
        let output = rume(&[command]);
        assert!(
            !output.stdout.is_empty(),
            "`rume {command}` should print guidance"
        );
    }
    let prompt = rume(&["ai:prompt", "add a users endpoint"]);
    assert!(
        !prompt.stdout.is_empty(),
        "`rume ai:prompt` should print a rendered prompt"
    );

    let openapi = rume(&["openapi", "export"]);
    let openapi_json: serde_json::Value =
        serde_json::from_slice(&openapi.stdout).expect("`rume openapi export` must emit JSON");
    assert!(
        openapi_json.get("paths").is_some(),
        "OpenAPI export must include paths: {openapi_json}"
    );

    rume(&["sql:check", "--production", "--strict"]);

    let completions = rume(&["completions", "bash"]);
    assert!(
        String::from_utf8_lossy(&completions.stdout).contains("rume"),
        "`rume completions bash` must emit a rume completion script"
    );
}

#[test]
fn make_migration_and_db_commands_workflow() {
    let tmp_dir = TempDir::new().expect("failed to create temp directory");
    let project_name = "test-migrations-app";

    // 1. Scaffold a project
    let status = Command::new(rume_binary())
        .arg("new")
        .arg(project_name)
        .arg("--path")
        .arg(framework_path())
        .current_dir(tmp_dir.path())
        .status()
        .expect("scaffold project");
    assert!(status.success());

    let project_dir = tmp_dir.path().join(project_name);

    // 2. Run `rume make:migration create_users_table`
    let make_res = Command::new(rume_binary())
        .arg("make:migration")
        .arg("create_users_table")
        .current_dir(&project_dir)
        .output()
        .expect("run make:migration");
    assert!(
        make_res.status.success(),
        "make:migration should exit with code 0"
    );

    let stdout = String::from_utf8_lossy(&make_res.stdout);
    assert!(stdout.contains("Created migrations/"));
    assert!(stdout.contains("create_users_table.up.sql"));
    assert!(stdout.contains("create_users_table.down.sql"));

    let migrations_dir = project_dir.join("migrations");
    assert!(migrations_dir.is_dir());

    let entries: Vec<_> = fs::read_dir(&migrations_dir)
        .unwrap()
        .filter_map(Result::ok)
        .map(|e| e.file_name().to_string_lossy().to_string())
        .collect();
    assert_eq!(entries.len(), 4);
    let up_file = entries
        .iter()
        .find(|n| n.contains("create_users_table") && n.ends_with(".up.sql"))
        .unwrap();
    let down_file = entries
        .iter()
        .find(|n| n.contains("create_users_table") && n.ends_with(".down.sql"))
        .unwrap();

    // 3. Run `rume db status` (offline / without DB URL)
    let status_offline = Command::new(rume_binary())
        .arg("db")
        .arg("status")
        .current_dir(&project_dir)
        .output()
        .expect("run db status");
    assert!(status_offline.status.success());
    let status_stdout = String::from_utf8_lossy(&status_offline.stdout);
    assert!(status_stdout.contains("create_users_table"));

    // 4. Configure local SQLite database
    let db_path = project_dir.join("test.db");
    let db_url = format!("sqlite://{}", db_path.display());

    // Write real migration DDL
    fs::write(
        migrations_dir.join(up_file),
        "CREATE TABLE test_users (id TEXT PRIMARY KEY, name TEXT NOT NULL);\n",
    )
    .unwrap();
    fs::write(migrations_dir.join(down_file), "DROP TABLE test_users;\n").unwrap();

    // 5. Run `rume db:migrate` with DATABASE_URL
    let migrate_res = Command::new(rume_binary())
        .arg("db:migrate")
        .env("DATABASE_URL", &db_url)
        .current_dir(&project_dir)
        .output()
        .expect("run db:migrate");
    assert!(migrate_res.status.success(), "db:migrate should succeed");
    let migrate_stdout = String::from_utf8_lossy(&migrate_res.stdout);
    assert!(migrate_stdout.contains("Successfully applied"));

    // 6. Run `rume db:status` and verify it is Applied
    let status_applied = Command::new(rume_binary())
        .arg("db:status")
        .env("DATABASE_URL", &db_url)
        .current_dir(&project_dir)
        .output()
        .expect("run db:status");
    assert!(status_applied.status.success());
    let status_applied_out = String::from_utf8_lossy(&status_applied.stdout);
    assert!(status_applied_out.contains("Applied"));

    // 7. Run `rume db:rollback` and verify rollback
    let rollback_res = Command::new(rume_binary())
        .arg("db:rollback")
        .env("DATABASE_URL", &db_url)
        .current_dir(&project_dir)
        .output()
        .expect("run db:rollback");
    assert!(rollback_res.status.success(), "db:rollback should succeed");
    let rollback_out = String::from_utf8_lossy(&rollback_res.stdout);
    assert!(rollback_out.contains("Rolled back"));
}

#[test]
fn new_project_passes_rume_sql_check_across_dialects() {
    let tmp_dir = TempDir::new().expect("failed to create temp directory");

    // 0. Invalid --dialect must fail closed at CLI argument parsing.
    let invalid_out = Command::new(rume_binary())
        .args(["new", "bad-dialect-app", "--dialect", "oracle"])
        .current_dir(tmp_dir.path())
        .output()
        .expect("execute rume new with invalid dialect");
    assert!(
        !invalid_out.status.success(),
        "invalid --dialect must fail closed"
    );

    // 1. Default scaffold uses SQLite-compatible `?` placeholders.
    let sqlite_name = "sqlite-sql-check-app";
    let sqlite_dir = tmp_dir.path().join(sqlite_name);
    let sqlite_new = Command::new(rume_binary())
        .arg("new")
        .arg(sqlite_name)
        .arg("--path")
        .arg(framework_path())
        .current_dir(tmp_dir.path())
        .output()
        .expect("scaffold default sqlite project");
    assert!(
        sqlite_new.status.success(),
        "default `rume new` failed: {}",
        String::from_utf8_lossy(&sqlite_new.stderr)
    );

    let default_sql_check = Command::new(rume_binary())
        .arg("sql:check")
        .current_dir(&sqlite_dir)
        .output()
        .expect("run rume sql:check on default project");
    assert!(
        default_sql_check.status.success(),
        "`rume sql:check` failed on default project:\nstdout: {}\nstderr: {}",
        String::from_utf8_lossy(&default_sql_check.stdout),
        String::from_utf8_lossy(&default_sql_check.stderr)
    );

    let sqlite_sql_check = Command::new(rume_binary())
        .args(["sql:check", "--dialect", "sqlite"])
        .current_dir(&sqlite_dir)
        .output()
        .expect("run rume sql:check --dialect sqlite");
    assert!(
        sqlite_sql_check.status.success(),
        "`rume sql:check --dialect sqlite` failed on default project:\nstdout: {}\nstderr: {}",
        String::from_utf8_lossy(&sqlite_sql_check.stdout),
        String::from_utf8_lossy(&sqlite_sql_check.stderr)
    );

    let sqlite_test_ok = cargo_run(&sqlite_dir, &["test"]);
    assert!(sqlite_test_ok, "`cargo test` must pass on default project");

    // 2. `--dialect postgres` scaffold uses `$1, $2, $3` placeholders and passes both sql:check and smoke tests.
    let pg_name = "postgres-sql-check-app";
    let pg_dir = tmp_dir.path().join(pg_name);
    let pg_new = Command::new(rume_binary())
        .arg("new")
        .arg(pg_name)
        .arg("--path")
        .arg(framework_path())
        .args(["--dialect", "postgres"])
        .current_dir(tmp_dir.path())
        .output()
        .expect("scaffold postgres project");
    assert!(
        pg_new.status.success(),
        "`rume new --dialect postgres` failed: {}",
        String::from_utf8_lossy(&pg_new.stderr)
    );

    let pg_sql_check = Command::new(rume_binary())
        .args(["sql:check", "--dialect", "postgres"])
        .current_dir(&pg_dir)
        .output()
        .expect("run rume sql:check --dialect postgres");
    assert!(
        pg_sql_check.status.success(),
        "`rume sql:check --dialect postgres` failed:\nstdout: {}\nstderr: {}",
        String::from_utf8_lossy(&pg_sql_check.stdout),
        String::from_utf8_lossy(&pg_sql_check.stderr)
    );

    let pg_rejected_as_sqlite = Command::new(rume_binary())
        .args(["sql:check", "--dialect", "sqlite"])
        .current_dir(&pg_dir)
        .output()
        .expect("run rume sql:check --dialect sqlite on postgres project");
    assert!(
        !pg_rejected_as_sqlite.status.success(),
        "postgres `$N` templates must be rejected when checked with `--dialect sqlite`"
    );

    let pg_test_ok = cargo_run(&pg_dir, &["test"]);
    assert!(
        pg_test_ok,
        "`cargo test` must pass on `--dialect postgres` project"
    );

    // 3. `--dialect mysql` scaffold uses `?` placeholders and passes `rume sql:check --dialect mysql`.
    let mysql_name = "mysql-sql-check-app";
    let mysql_dir = tmp_dir.path().join(mysql_name);
    let mysql_new = Command::new(rume_binary())
        .arg("new")
        .arg(mysql_name)
        .arg("--path")
        .arg(framework_path())
        .args(["--dialect", "mysql"])
        .current_dir(tmp_dir.path())
        .output()
        .expect("scaffold mysql project");
    assert!(
        mysql_new.status.success(),
        "`rume new --dialect mysql` failed: {}",
        String::from_utf8_lossy(&mysql_new.stderr)
    );

    let mysql_sql_check = Command::new(rume_binary())
        .args(["sql:check", "--dialect", "mysql"])
        .current_dir(&mysql_dir)
        .output()
        .expect("run rume sql:check --dialect mysql");
    assert!(
        mysql_sql_check.status.success(),
        "`rume sql:check --dialect mysql` failed:\nstdout: {}\nstderr: {}",
        String::from_utf8_lossy(&mysql_sql_check.stdout),
        String::from_utf8_lossy(&mysql_sql_check.stderr)
    );

    let mysql_check_ok = cargo_run(&mysql_dir, &["check"]);
    assert!(
        mysql_check_ok,
        "`cargo check` must pass on `--dialect mysql` project"
    );
    let mysql_test_ok = cargo_run(&mysql_dir, &["test"]);
    assert!(
        mysql_test_ok,
        "`cargo test` must pass on `--dialect mysql` project"
    );
}

/// Extracts the bound address from the server's `listening on http://HOST:PORT` line.
fn parse_listen_addr(line: &str) -> Option<std::net::SocketAddr> {
    let rest = line.split("listening on http://").nth(1)?;
    let host_port = rest.split_whitespace().next()?;
    let (host, port) = host_port.rsplit_once(':')?;
    let host: std::net::IpAddr = host.parse().ok()?;
    let port: u16 = port
        .chars()
        .take_while(char::is_ascii_digit)
        .collect::<String>()
        .parse()
        .ok()?;
    Some(std::net::SocketAddr::new(host, port))
}

/// Sends a minimal HTTP/1.1 GET and returns `(status, body)`.
fn http_get(
    addr: std::net::SocketAddr,
    path: &str,
    token: Option<&str>,
) -> std::io::Result<(u16, String)> {
    use std::io::{Read, Write};

    let mut stream =
        std::net::TcpStream::connect_timeout(&addr, std::time::Duration::from_millis(500))?;
    stream.set_read_timeout(Some(std::time::Duration::from_secs(5)))?;
    let auth = token
        .map(|token| format!("Authorization: Bearer {token}\r\n"))
        .unwrap_or_default();
    write!(
        stream,
        "GET {path} HTTP/1.1\r\nHost: {addr}\r\n{auth}Connection: close\r\n\r\n"
    )?;
    let mut response = String::new();
    stream.read_to_string(&mut response)?;
    let status = response
        .split_whitespace()
        .nth(1)
        .and_then(|code| code.parse().ok())
        .unwrap_or(0);
    let body = response
        .split_once("\r\n\r\n")
        .map(|(_, body)| body.to_string())
        .unwrap_or_default();
    Ok((status, body))
}

/// Why this is an end-to-end test and not a router test: it proves the
/// scaffold actually boots as a binary, serves `/health` over TCP, exposes the
/// dev surface when `rume dev`'s token is present, and drains on SIGTERM.
#[test]
fn generated_server_boots_serves_health_and_exits_cleanly_on_sigterm() {
    let tmp_dir = TempDir::new().expect("temp dir");
    let project_name = "rume-live-server";
    let status = Command::new(rume_binary())
        .arg("new")
        .arg(project_name)
        .arg("--path")
        .arg(framework_path())
        .current_dir(tmp_dir.path())
        .status()
        .expect("run rume new");
    assert!(status.success(), "`rume new` should succeed");
    let project_path = tmp_dir.path().join(project_name);

    assert!(
        cargo_run(&project_path, &["build"]),
        "`cargo build` should succeed"
    );
    let binary = generated_target_dir().join("debug").join(project_name);

    // Why port 0: the server binds the ephemeral port itself and reports it,
    // so the test never races another process for a probed port.
    let mut child = Command::new(&binary)
        .env("HOST", "127.0.0.1")
        .env("PORT", "0")
        .env("RUME_ENV", "development")
        .env("RUME_DEV_TOKEN", "generated-project-token")
        .current_dir(&project_path)
        .stdout(std::process::Stdio::piped())
        .spawn()
        .expect("spawn generated server");

    let stdout = child.stdout.take().expect("piped stdout");
    let (addr_tx, addr_rx) = std::sync::mpsc::channel();
    std::thread::spawn(move || {
        use std::io::BufRead as _;
        let mut reported = false;
        // Keep draining stdout even after the address is found: an unread pipe
        // would eventually block the server on its next log write.
        for line in std::io::BufReader::new(stdout)
            .lines()
            .map_while(Result::ok)
        {
            if reported {
                continue;
            }
            if let Some(addr) = parse_listen_addr(&line) {
                let _ = addr_tx.send(addr);
                reported = true;
            }
        }
    });
    let addr = addr_rx
        .recv_timeout(std::time::Duration::from_secs(60))
        .expect("the server must report its listening address");

    // Poll until the server accepts connections (bounded, no fixed sleep).
    let started = std::time::Instant::now();
    let health = loop {
        match http_get(addr, "/health", None) {
            Ok((200, body)) => break Ok(body),
            Ok((status, _)) => break Err(format!("unexpected health status {status}")),
            Err(err) if started.elapsed() < std::time::Duration::from_secs(30) => {
                let _ = err;
                std::thread::sleep(std::time::Duration::from_millis(50));
            }
            Err(err) => break Err(format!("server did not start: {err}")),
        }
    };

    let health_body = match health {
        Ok(body) => body,
        Err(err) => {
            let _ = child.kill();
            let _ = child.wait();
            panic!("{err}");
        }
    };
    assert!(
        health_body.contains("\"status\":\"ok\""),
        "health body: {health_body}"
    );

    // The dev surface is only mounted with the token `rume dev` exports.
    let (dev_status, _) = http_get(addr, "/_rume/dev/health", Some("generated-project-token"))
        .expect("dev health request");
    assert_eq!(
        dev_status, 200,
        "dev surface should require and accept the token"
    );
    let (unauthorized, _) =
        http_get(addr, "/_rume/dev/health", None).expect("unauthenticated dev request");
    assert_eq!(unauthorized, 401, "dev surface must reject a missing token");

    // SIGTERM must trigger the graceful shutdown path and a clean exit.
    // Windows has no SIGTERM signal to deliver, so the graceful-exit assertion
    // is Unix-only; elsewhere the test just stops the process it started.
    #[cfg(unix)]
    {
        let pid = child.id();
        let term = Command::new("kill")
            .arg("-TERM")
            .arg(pid.to_string())
            .status()
            .expect("send SIGTERM");
        assert!(term.success(), "kill -TERM should succeed");
        let exit = child.wait().expect("wait for generated server");
        assert!(
            exit.success(),
            "server should exit cleanly after SIGTERM, got {exit:?}"
        );
    }
    #[cfg(not(unix))]
    {
        child.kill().expect("stop generated server");
        let _ = child.wait();
    }
}

#[test]
fn listen_addr_is_parsed_from_the_server_line() {
    assert_eq!(
        parse_listen_addr(
            "2026-12-12T00:00:00Z  INFO rume_app::builder::run: listening on http://127.0.0.1:43219"
        ),
        Some("127.0.0.1:43219".parse().unwrap())
    );
    // A trailing ANSI reset must not corrupt the port.
    assert_eq!(
        parse_listen_addr("listening on http://127.0.0.1:8080\u{1b}[0m"),
        Some("127.0.0.1:8080".parse().unwrap())
    );
    assert_eq!(parse_listen_addr("no address here"), None);
}
