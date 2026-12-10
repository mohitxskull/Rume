//! Local project MCP server for `rume mcp`.
//!
//! Loads the project manifest through the same inspect machinery as
//! `rume inspect`, optionally attaches the OpenAPI spec and redacted
//! configuration, then speaks JSON-RPC 2.0 over stdio (the default) or the
//! stateless Streamable HTTP transport.
//!
//! stdout carries protocol messages only; every diagnostic (including the
//! audit line for each mutating tool call) goes to stderr so it can never
//! corrupt the MCP stream.

use std::net::SocketAddr;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use rume_ai::{
    Catalog, HostFuture, HostTools, HttpTransportConfig, MAX_REQUEST_BYTES, McpServer, Mutation,
    MutationPolicy, ProjectSnapshot, RunTaskArgs, SqlCheckArgs,
};
use serde_json::{Value, json};

use crate::cli::AllowTool;
use crate::commands::sql_lint::{LintSeverity, lint_dialect_from_name, lint_dialect_label};

use super::{config, doctor, inspect, sql_check, task};

/// Maximum bytes of task stdout/stderr echoed back through the MCP tool result.
const MAX_CAPTURED_OUTPUT: usize = 32 * 1024;

/// Runs the MCP server, or prints its catalog when `json_output` is set.
///
/// stdio is the default transport; `http` opts into the stateless Streamable
/// HTTP transport instead.
#[allow(clippy::too_many_arguments)]
pub async fn run(
    json_output: bool,
    bin: Option<&str>,
    load_openapi: bool,
    read_only: bool,
    allow: &[AllowTool],
    http: Option<SocketAddr>,
    token: Option<String>,
    allow_remote: bool,
    no_auth: bool,
) {
    let mutations = mutation_policy(read_only, allow);

    if json_output {
        match serde_json::to_string_pretty(&Catalog::with_mutations(
            load_openapi,
            true,
            true,
            &mutations,
        )) {
            Ok(rendered) => println!("{rendered}"),
            Err(err) => eprintln!("error: failed to render MCP catalog: {err}"),
        }
        return;
    }

    let http = match http_config(http, token, allow_remote, no_auth) {
        Ok(http) => http,
        Err(err) => {
            eprintln!("error: {err}");
            std::process::exit(1);
        }
    };

    // Why one boot: the manifest and the OpenAPI spec come from the same
    // application process, so `rume mcp` starts the user binary once.
    let mut snapshot = if load_openapi {
        match inspect::try_load_bundle(bin) {
            Ok(bundle) => {
                let mut snapshot = ProjectSnapshot::new(bundle.manifest);
                match bundle.openapi {
                    Some(spec) => snapshot = snapshot.with_openapi(spec),
                    None => eprintln!(
                        "warning: OpenAPI spec unavailable; rume://openapi and openapi_export are disabled"
                    ),
                }
                snapshot
            }
            Err(err) => {
                eprintln!("error: {err}");
                std::process::exit(1);
            }
        }
    } else {
        ProjectSnapshot::new(inspect::load_manifest(bin))
    };

    match config::redacted_config_json() {
        Ok(config) => snapshot = snapshot.with_config(config),
        Err(err) => eprintln!(
            "warning: configuration could not be loaded ({err}); rume://config shows manifest entries only"
        ),
    }

    let server = McpServer::with_host(
        snapshot,
        Box::new(CliHostTools {
            bin: bin.map(str::to_string),
            load_openapi,
            project_root: std::env::current_dir().unwrap_or_else(|_| PathBuf::from(".")),
        }),
    )
    .with_mutations(mutations);

    if let Some(config) = http {
        if let Err(err) = config.serve(Arc::new(server)).await {
            eprintln!("error: MCP HTTP server failed: {err}");
            std::process::exit(1);
        }
        return;
    }

    let mut stdout = tokio::io::stdout();
    serve(&server, tokio::io::stdin(), &mut stdout).await;
}

/// Resolves and validates the HTTP transport configuration.
///
/// The token comes from `--token` first, then `RUME_MCP_TOKEN`. Returning
/// `Ok(None)` keeps the stdio transport.
fn http_config(
    http: Option<SocketAddr>,
    token: Option<String>,
    allow_remote: bool,
    no_auth: bool,
) -> Result<Option<HttpTransportConfig>, String> {
    let Some(addr) = http else {
        return Ok(None);
    };
    let token = token.or_else(|| {
        std::env::var("RUME_MCP_TOKEN")
            .ok()
            .filter(|token| !token.is_empty())
    });
    HttpTransportConfig::new(addr, token, allow_remote, no_auth).map(Some)
}

/// Builds the mutation policy from the CLI flags. The default is read-only.
fn mutation_policy(read_only: bool, allow: &[AllowTool]) -> MutationPolicy {
    if read_only {
        return MutationPolicy::read_only();
    }
    allow
        .iter()
        .fold(MutationPolicy::read_only(), |policy, tool| {
            policy.allow(match tool {
                AllowTool::RunTask => Mutation::RunTask,
            })
        })
}

/// Reads one newline-terminated request, refusing to buffer more than
/// [`MAX_REQUEST_BYTES`]. Returns `None` at end of input.
async fn read_bounded_line<R: tokio::io::AsyncRead + Unpin>(
    reader: &mut tokio::io::BufReader<R>,
) -> std::io::Result<Option<Vec<u8>>> {
    use tokio::io::AsyncBufReadExt;

    let mut line = Vec::new();
    loop {
        let available = reader.fill_buf().await?;
        if available.is_empty() {
            return Ok(if line.is_empty() { None } else { Some(line) });
        }
        let (done, used) = match available.iter().position(|byte| *byte == b'\n') {
            Some(position) => (true, position + 1),
            None => (false, available.len()),
        };
        if line.len() + used > MAX_REQUEST_BYTES {
            return Err(std::io::Error::new(
                std::io::ErrorKind::InvalidData,
                format!("MCP request exceeds {MAX_REQUEST_BYTES} bytes"),
            ));
        }
        line.extend_from_slice(&available[..used]);
        reader.consume(used);
        if done {
            return Ok(Some(line));
        }
    }
}

/// Reads newline-delimited JSON-RPC from `reader` and writes responses to `writer`.
async fn serve<R, W>(server: &McpServer, reader: R, writer: &mut W)
where
    R: tokio::io::AsyncRead + Unpin,
    W: tokio::io::AsyncWrite + Unpin,
{
    use tokio::io::{AsyncWriteExt, BufReader};

    let mut reader = BufReader::new(reader);

    loop {
        match read_bounded_line(&mut reader).await {
            Ok(Some(line)) => {
                let line = String::from_utf8_lossy(&line);
                if line.trim().is_empty() {
                    continue;
                }
                let Some(response) = server.handle_line(&line).await else {
                    continue;
                };
                if writer.write_all(response.as_bytes()).await.is_err()
                    || writer.write_all(b"\n").await.is_err()
                    || writer.flush().await.is_err()
                {
                    eprintln!("error: failed to write MCP response to stdout");
                    break;
                }
            }
            Ok(None) => break,
            Err(err) => {
                eprintln!("error: failed to read MCP request from stdin: {err}");
                break;
            }
        }
    }
}

/// Host tools backed by the same code paths as the CLI commands.
struct CliHostTools {
    bin: Option<String>,
    load_openapi: bool,
    project_root: PathBuf,
}

impl HostTools for CliHostTools {
    fn sql_check<'a>(&'a self, args: &'a SqlCheckArgs) -> HostFuture<'a> {
        Box::pin(async move {
            let path = sql_path(args.path.as_deref());
            let dialect = lint_dialect_from_name(args.dialect.as_deref());
            let production = args.production.unwrap_or(false);

            // Why: the MCP host must not read arbitrary files on the machine.
            // Resolve symlinks and confine the target to the project root.
            let root = self
                .project_root
                .canonicalize()
                .map_err(|err| format!("cannot resolve project root: {err}"))?;
            // Why: relative paths come from the client, not the shell, so they
            // must be anchored to the project root instead of the process CWD.
            let requested = Path::new(&path);
            let requested = if requested.is_absolute() {
                requested.to_path_buf()
            } else {
                self.project_root.join(requested)
            };
            let resolved = requested.canonicalize().map_err(|err| {
                format!("cannot resolve SQL path '{}': {err}", requested.display())
            })?;
            if !resolved.starts_with(&root) {
                return Err("SQL path escapes the project root".to_string());
            }
            if resolved.is_file()
                && resolved.extension().and_then(|ext| ext.to_str()) != Some("sql")
            {
                return Err("only .sql files can be checked".to_string());
            }

            match sql_check::lint_path(&resolved, dialect) {
                Ok(findings) => {
                    let mut findings_out = Vec::new();
                    let mut has_error = false;
                    for (file, lint) in findings {
                        if lint.severity == LintSeverity::Error {
                            has_error = true;
                        }
                        if !production && lint.severity != LintSeverity::Error {
                            continue;
                        }
                        findings_out.push(json!({
                            "path": file.display().to_string(),
                            "rule": lint.rule,
                            "severity": lint.severity,
                            "line": lint.line,
                            "message": lint.message,
                            "help": lint.help,
                        }));
                    }
                    Ok(json!({
                        // Why: callers branch on `ok`, so it must reflect
                        // errors even when warnings are filtered out.
                        "ok": !has_error,
                        "path": path,
                        "dialect": lint_dialect_label(dialect),
                        "production": production,
                        "findings": findings_out,
                    }))
                }
                Err(err) => Err(err),
            }
        })
    }

    fn doctor(&self) -> HostFuture<'_> {
        Box::pin(async move {
            let report = doctor::collect_checks().await;
            serde_json::to_value(report).map_err(|err| err.to_string())
        })
    }

    fn run_task<'a>(&'a self, args: &'a RunTaskArgs) -> HostFuture<'a> {
        let name = args.name.clone();
        let bin = self.bin.clone();
        Box::pin(async move {
            let arguments = json!({ "name": name });
            let joined = tokio::task::spawn_blocking({
                let name = name.clone();
                let bin = bin.clone();
                move || task::execute(&name, bin.as_deref(), true)
            })
            .await;

            let result = match joined {
                Ok(result) => result,
                Err(err) => {
                    eprintln!("{}", audit_line("run_task", &arguments, "error"));
                    return Err(format!("task execution failed to join: {err}"));
                }
            };

            match result {
                Ok(run) => {
                    let outcome = if run.success { "success" } else { "failure" };
                    eprintln!("{}", audit_line("run_task", &arguments, outcome));
                    Ok(json!({
                        "task": name,
                        "success": run.success,
                        "exit_code": run.code,
                        "stdout": redact_output(&run.stdout),
                        "stderr": redact_output(&run.stderr),
                    }))
                }
                Err(err) => {
                    eprintln!("{}", audit_line("run_task", &arguments, "error"));
                    Err(err)
                }
            }
        })
    }
    fn supports_refresh_snapshot(&self) -> bool {
        true
    }

    fn refresh_snapshot(
        &self,
    ) -> std::pin::Pin<
        Box<dyn std::future::Future<Output = Result<ProjectSnapshot, String>> + Send + '_>,
    > {
        let bin = self.bin.clone();
        let load_openapi = self.load_openapi;
        Box::pin(async move {
            let mut snapshot = if load_openapi {
                let bundle = inspect::try_load_bundle(bin.as_deref())?;
                let mut snapshot = ProjectSnapshot::new(bundle.manifest);
                if let Some(spec) = bundle.openapi {
                    snapshot = snapshot.with_openapi(spec);
                }
                snapshot
            } else {
                ProjectSnapshot::new(inspect::load_manifest(bin.as_deref()))
            };
            if let Ok(config) = config::redacted_config_json() {
                snapshot = snapshot.with_config(config);
            }
            Ok(snapshot)
        })
    }
}

/// Formats one mutation audit line. Arguments are redacted first so a secret
/// can never reach stderr.
fn audit_line(tool: &str, arguments: &Value, outcome: &str) -> String {
    let redacted = rume_ai::redact_secrets(arguments.clone());
    format!("[rume mcp audit] tool={tool} arguments={redacted} outcome={outcome}")
}

/// Redacts credential URLs and secret-looking lines, then caps the output.
fn redact_output(output: &str) -> String {
    let redacted = rume::env::secrets::redact_credential_urls_in_text(output);
    truncate_output(&redacted)
}

/// Caps captured task output so a chatty task cannot balloon the MCP response.
fn truncate_output(output: &str) -> String {
    if output.len() <= MAX_CAPTURED_OUTPUT {
        return output.to_string();
    }
    let mut end = MAX_CAPTURED_OUTPUT;
    while !output.is_char_boundary(end) {
        end -= 1;
    }
    format!(
        "{}\n[truncated {} bytes]",
        &output[..end],
        output.len() - end
    )
}

/// Resolves the SQL target: explicit path, then `sql/`, then `migrations/`.
fn sql_path(explicit: Option<&str>) -> String {
    if let Some(path) = explicit {
        return path.to_string();
    }
    for candidate in ["sql", "migrations"] {
        if Path::new(candidate).is_dir() {
            return candidate.to_string();
        }
    }
    "sql".to_string()
}

#[cfg(test)]
mod tests {
    use std::sync::{Arc, Mutex};

    use rume::manifest::{ManifestBuilder, ProjectInfo};
    use rume_ai::{
        HostFuture, HostTools, McpServer, Mutation, MutationPolicy, ProjectSnapshot, RunTaskArgs,
        SqlCheckArgs,
    };
    use serde_json::{Value, json};

    use super::*;

    #[derive(Default)]
    struct RecordingHost {
        calls: Arc<Mutex<Vec<RunTaskArgs>>>,
    }

    impl HostTools for RecordingHost {
        fn sql_check<'a>(&'a self, _args: &'a SqlCheckArgs) -> HostFuture<'a> {
            Box::pin(async { Ok(json!({ "ok": true })) })
        }

        fn doctor(&self) -> HostFuture<'_> {
            Box::pin(async { Ok(json!({ "all_passed": true })) })
        }

        fn run_task<'a>(&'a self, args: &'a RunTaskArgs) -> HostFuture<'a> {
            Box::pin(async move {
                self.calls.lock().expect("calls lock").push(args.clone());
                Ok(json!({ "task": args.name, "success": true }))
            })
        }
    }

    fn snapshot() -> ProjectSnapshot {
        ProjectSnapshot::new(
            ManifestBuilder::new(ProjectInfo::new("demo"))
                .build()
                .expect("valid manifest"),
        )
    }

    #[tokio::test]
    async fn stdio_loop_writes_protocol_lines_only_and_records_run_task() {
        let host = RecordingHost::default();
        let calls = host.calls.clone();
        let server = McpServer::with_host(snapshot(), Box::new(host))
            .with_mutations(MutationPolicy::read_only().allow(Mutation::RunTask));

        let input = concat!(
            "{\"jsonrpc\":\"2.0\",\"id\":1,\"method\":\"prompts/list\"}\n",
            "{\"jsonrpc\":\"2.0\",\"id\":2,\"method\":\"tools/call\",\"params\":{\"name\":\"run_task\",\"arguments\":{\"name\":\"cleanup\"}}}\n",
        );
        let mut output = Vec::new();
        serve(&server, input.as_bytes(), &mut output).await;

        let text = String::from_utf8(output).expect("utf-8 protocol output");
        let lines: Vec<&str> = text.lines().collect();
        assert_eq!(lines.len(), 2);
        for line in lines {
            let value: Value = serde_json::from_str(line).expect("protocol line is JSON");
            assert_eq!(value["jsonrpc"], "2.0");
        }
        assert_eq!(
            calls.lock().expect("calls lock").as_slice(),
            &[RunTaskArgs {
                name: "cleanup".to_string()
            }]
        );
    }

    #[tokio::test]
    async fn mutating_tool_is_denied_without_allow() {
        let host = RecordingHost::default();
        let calls = host.calls.clone();
        let server = McpServer::with_host(snapshot(), Box::new(host));

        let list = server
            .handle_value(json!({ "jsonrpc": "2.0", "id": 1, "method": "tools/list" }))
            .await
            .expect("tools/list response");
        assert!(
            !list["result"]["tools"]
                .as_array()
                .expect("tools array")
                .iter()
                .any(|tool| tool["name"] == "run_task")
        );

        let denied = server
            .handle_value(json!({
                "jsonrpc": "2.0",
                "id": 2,
                "method": "tools/call",
                "params": { "name": "run_task", "arguments": { "name": "cleanup" } }
            }))
            .await
            .expect("tools/call response");
        assert_eq!(denied["error"]["code"], -32602);
        assert!(calls.lock().expect("calls lock").is_empty());
    }

    #[test]
    fn mutation_policy_honors_allow_and_read_only() {
        let allowed = mutation_policy(false, &[AllowTool::RunTask]);
        assert!(allowed.allows(Mutation::RunTask));

        let read_only = mutation_policy(true, &[]);
        assert!(!read_only.allows(Mutation::RunTask));
    }

    #[test]
    fn http_config_resolves_transport_flags() {
        let addr: SocketAddr = "127.0.0.1:9401".parse().expect("address");
        let remote: SocketAddr = "0.0.0.0:9401".parse().expect("address");

        assert!(
            http_config(None, None, false, false)
                .expect("stdio")
                .is_none()
        );
        let loopback = http_config(Some(addr), Some("s3cret".into()), false, false)
            .expect("loopback token")
            .expect("http config");
        assert!(loopback.requires_auth());
        assert_eq!(loopback.addr(), addr);

        assert!(http_config(Some(remote), Some("s3cret".into()), false, false).is_err());
        assert!(http_config(Some(remote), Some("s3cret".into()), true, false).is_ok());
        assert!(http_config(Some(addr), Some("s3cret".into()), false, true).is_err());
        assert!(http_config(Some(addr), None, false, true).is_ok());
    }

    #[test]
    fn audit_line_redacts_arguments_and_records_outcome() {
        let line = audit_line(
            "run_task",
            &json!({ "name": "deploy", "api_key": "sk_live_secret" }),
            "success",
        );
        assert!(line.contains("tool=run_task"));
        assert!(line.contains("outcome=success"));
        assert!(line.contains("[REDACTED]"));
        assert!(line.contains("deploy"));
        assert!(!line.contains("sk_live_secret"));
    }

    #[test]
    fn truncate_output_caps_large_output_on_a_char_boundary() {
        assert_eq!(truncate_output("ok"), "ok");

        let large = format!("{}€", "a".repeat(MAX_CAPTURED_OUTPUT - 1));
        let truncated = truncate_output(&large);
        assert!(truncated.contains("[truncated 3 bytes]"));
        assert!(truncated.starts_with('a'));
        assert!(!truncated.contains('€'));
    }

    #[tokio::test]
    async fn sql_check_host_tool_confines_paths_to_the_project_root() {
        let root = tempfile::tempdir().expect("tempdir");
        let outside = tempfile::tempdir().expect("tempdir");
        let canary = outside.path().join("canary.sql");
        std::fs::write(&canary, "SELECT 1;").expect("canary");
        std::fs::create_dir_all(root.path().join("sql")).expect("sql dir");
        let tools = CliHostTools {
            bin: None,
            load_openapi: false,
            project_root: root.path().to_path_buf(),
        };

        let escaped = tools
            .sql_check(&SqlCheckArgs {
                path: Some(canary.display().to_string()),
                dialect: None,
                production: None,
            })
            .await
            .expect_err("a path outside the project root must be rejected");
        assert!(escaped.contains("escapes the project root"), "{escaped}");
        assert!(
            !escaped.contains("SELECT 1"),
            "canary content must not leak"
        );

        #[cfg(unix)]
        {
            std::os::unix::fs::symlink(&canary, root.path().join("linked.sql")).expect("symlink");
            let via_link = tools
                .sql_check(&SqlCheckArgs {
                    path: Some(root.path().join("linked.sql").display().to_string()),
                    dialect: None,
                    production: None,
                })
                .await
                .expect_err("a symlink escaping the project root must be rejected");
            assert!(via_link.contains("escapes the project root"), "{via_link}");
        }

        let not_sql = root.path().join("notes.txt");
        std::fs::write(&not_sql, "not sql").expect("notes");
        let err = tools
            .sql_check(&SqlCheckArgs {
                path: Some(not_sql.display().to_string()),
                dialect: None,
                production: None,
            })
            .await
            .expect_err("non-SQL files must be rejected");
        assert!(err.contains("only .sql"), "{err}");

        tools
            .sql_check(&SqlCheckArgs {
                path: Some(root.path().join("sql").display().to_string()),
                dialect: None,
                production: None,
            })
            .await
            .expect("a directory inside the project root is allowed");

        // Relative paths must resolve against the project root, not the
        // process CWD (which is the workspace directory here).
        std::fs::write(root.path().join("sql/relative.sql"), "SELECT 1;").expect("relative sql");
        tools
            .sql_check(&SqlCheckArgs {
                path: Some("sql/relative.sql".to_string()),
                dialect: None,
                production: None,
            })
            .await
            .expect("relative paths are anchored to the project root");
    }
}
