//! Local project MCP server for `rume mcp`.
//!
//! Loads the project manifest through the same inspect machinery as
//! `rume inspect`, optionally attaches the OpenAPI spec and redacted
//! configuration, then speaks newline-delimited JSON-RPC 2.0 over stdio.
//!
//! stdout carries protocol messages only; every diagnostic goes to stderr so it
//! can never corrupt the MCP stream.

use std::path::Path;

use rume_ai::{Catalog, HostFuture, HostTools, McpServer, ProjectSnapshot, SqlCheckArgs};
use serde_json::json;

use crate::commands::sql_lint::{LintDialect, LintSeverity};

use super::{config, doctor, inspect, openapi, sql_check};

/// Runs the MCP server, or prints its catalog when `json_output` is set.
pub async fn run(json_output: bool, bin: Option<&str>, load_openapi: bool) {
    if json_output {
        match serde_json::to_string_pretty(&Catalog::new(load_openapi, true)) {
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

    let server = McpServer::with_host(snapshot, Box::new(CliHostTools));
    serve_stdio(&server).await;
}

/// Reads newline-delimited JSON-RPC from stdin and writes responses to stdout.
async fn serve_stdio(server: &McpServer) {
    use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};

    let mut lines = BufReader::new(tokio::io::stdin()).lines();
    let mut stdout = tokio::io::stdout();

    loop {
        match lines.next_line().await {
            Ok(Some(line)) => {
                if line.trim().is_empty() {
                    continue;
                }
                let Some(response) = server.handle_line(&line).await else {
                    continue;
                };
                if stdout.write_all(response.as_bytes()).await.is_err()
                    || stdout.write_all(b"\n").await.is_err()
                    || stdout.flush().await.is_err()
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
struct CliHostTools;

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
