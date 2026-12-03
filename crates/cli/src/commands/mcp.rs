//! Local project MCP server for `rume mcp`.
//!
//! Loads the project manifest through the same inspect machinery as
//! `rume inspect`, optionally attaches the OpenAPI spec and redacted
//! configuration, then speaks newline-delimited JSON-RPC 2.0 over stdio.
//!
//! stdout carries protocol messages only; every diagnostic (including the
//! audit line for each mutating tool call) goes to stderr so it can never
//! corrupt the MCP stream.

use std::path::Path;

use rume_ai::{
    Catalog, HostFuture, HostTools, McpServer, Mutation, MutationPolicy, ProjectSnapshot,
    RunTaskArgs, SqlCheckArgs,
};
use serde_json::{Value, json};

use crate::cli::AllowTool;
use crate::commands::sql_lint::{LintDialect, LintSeverity};

use super::{config, doctor, inspect, openapi, sql_check, task};

/// Maximum bytes of task stdout/stderr echoed back through the MCP tool result.
const MAX_CAPTURED_OUTPUT: usize = 32 * 1024;

/// Runs the MCP server, or prints its catalog when `json_output` is set.
pub async fn run(
    json_output: bool,
    bin: Option<&str>,
    load_openapi: bool,
    read_only: bool,
    allow: &[AllowTool],
) {
    let mutations = mutation_policy(read_only, allow);

    if json_output {
        match serde_json::to_string_pretty(&Catalog::with_mutations(load_openapi, true, &mutations))
        {
            Ok(rendered) => println!("{rendered}"),
            Err(err) => eprintln!("error: failed to render MCP catalog: {err}"),
        }
        return;
    }

    let manifest = inspect::load_manifest(bin);
    let mut snapshot = ProjectSnapshot::new(manifest);

    if load_openapi {
        match openapi::try_fetch_openapi_from_binary(bin) {
            Some(spec) => snapshot = snapshot.with_openapi(spec),
            None => eprintln!(
                "warning: OpenAPI spec unavailable; rume://openapi and openapi_export are disabled"
            ),
        }
    }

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
        }),
    )
    .with_mutations(mutations);

    let mut stdout = tokio::io::stdout();
    serve(&server, tokio::io::stdin(), &mut stdout).await;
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

/// Reads newline-delimited JSON-RPC from `reader` and writes responses to `writer`.
async fn serve<R, W>(server: &McpServer, reader: R, writer: &mut W)
where
    R: tokio::io::AsyncRead + Unpin,
    W: tokio::io::AsyncWrite + Unpin,
{
    use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};

    let mut lines = BufReader::new(reader).lines();

    loop {
        match lines.next_line().await {
            Ok(Some(line)) => {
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
}

impl HostTools for CliHostTools {
    fn sql_check<'a>(&'a self, args: &'a SqlCheckArgs) -> HostFuture<'a> {
        Box::pin(async move {
            let path = sql_path(args.path.as_deref());
            let dialect = LintDialect::from_name(args.dialect.as_deref());
            let production = args.production.unwrap_or(false);

            match sql_check::lint_path(Path::new(&path), dialect) {
                Ok(findings) => {
                    let mut findings_out = Vec::new();
                    for (file, lint) in findings {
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
                        "ok": true,
                        "path": path,
                        "dialect": dialect.as_str(),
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
                        "stdout": truncate_output(&run.stdout),
                        "stderr": truncate_output(&run.stderr),
                    }))
                }
                Err(err) => {
                    eprintln!("{}", audit_line("run_task", &arguments, "error"));
                    Err(err)
                }
            }
        })
    }
}

/// Formats one mutation audit line. Arguments are redacted first so a secret
/// can never reach stderr.
fn audit_line(tool: &str, arguments: &Value, outcome: &str) -> String {
    let redacted = rume_ai::redact_secrets(arguments.clone());
    format!("[rume mcp audit] tool={tool} arguments={redacted} outcome={outcome}")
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
    use std::cell::RefCell;
    use std::rc::Rc;

    use rume::manifest::{ManifestBuilder, ProjectInfo};
    use rume_ai::{
        HostFuture, HostTools, McpServer, Mutation, MutationPolicy, ProjectSnapshot, RunTaskArgs,
        SqlCheckArgs,
    };
    use serde_json::{Value, json};

    use super::*;

    #[derive(Default)]
    struct RecordingHost {
        calls: Rc<RefCell<Vec<RunTaskArgs>>>,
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
                self.calls.borrow_mut().push(args.clone());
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
            calls.borrow().as_slice(),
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
        assert!(calls.borrow().is_empty());
    }

    #[test]
    fn mutation_policy_honors_allow_and_read_only() {
        let allowed = mutation_policy(false, &[AllowTool::RunTask]);
        assert!(allowed.allows(Mutation::RunTask));

        let read_only = mutation_policy(true, &[]);
        assert!(!read_only.allows(Mutation::RunTask));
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
        assert!(line.contains("[redacted]"));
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
}
