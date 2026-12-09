//! Workflow administration commands for `rume workflow`.
//!
//! Connects directly to the configured database through the shared
//! [`crate::commands::db`] helpers and administers the durable workflow store.
//! Runtime payloads (input, output, step outputs) are never printed: the
//! human and JSON views expose metadata and byte counts only.

use std::sync::Arc;

use chrono::{DateTime, Utc};
use comfy_table::Color;
use console::style;
use serde::Serialize;

use rume::persistence::DatabaseBackend;
use rume::workflow::{
    Entry, RunFilter, RunId, RunRecord, RunStatus, SqlWorkflowStore, StepStatus, Store,
};

use crate::cli::WorkflowCommands;
use crate::commands::db::{BackendHandle, connect_backend, resolve_db_url};
use crate::ui::table::TableBuilder;

/// Runs one `rume workflow` subcommand.
pub async fn run(command: WorkflowCommands) {
    match command {
        WorkflowCommands::List {
            status,
            name,
            limit,
            json,
        } => {
            let filter = RunFilter {
                status: status.as_deref().map(parse_status),
                name,
                limit: Some(limit),
            };
            let store = open_store().await;
            match store.list(filter).await {
                Ok(runs) => render_list(&runs, json),
                Err(err) => fail(&format!("failed to list workflow runs: {err}")),
            }
        }
        WorkflowCommands::Show { id, json } => {
            let store = open_store().await;
            match store.load(&RunId::from(id.as_str())).await {
                Ok(Some(record)) => render_show(&record, json),
                Ok(None) => fail(&format!("workflow run '{id}' not found")),
                Err(err) => fail(&format!("failed to load workflow run '{id}': {err}")),
            }
        }
        WorkflowCommands::Cancel { id, reason } => {
            let store = open_store().await;
            match store.cancel(&RunId::from(id.as_str()), reason).await {
                Ok(true) => println!(
                    "{}",
                    style(format!("Cancelled workflow run {id}."))
                        .green()
                        .bold()
                ),
                Ok(false) => fail(&format!(
                    "workflow run '{id}' was not found or is already finished"
                )),
                Err(err) => fail(&format!("failed to cancel workflow run '{id}': {err}")),
            }
        }
        WorkflowCommands::Retry { id } => {
            let store = open_store().await;
            match store.retry(&RunId::from(id.as_str())).await {
                Ok(true) => println!(
                    "{}",
                    style(format!(
                        "Retried workflow run {id} (status reset to pending)."
                    ))
                    .green()
                    .bold()
                ),
                Ok(false) => fail(&format!(
                    "workflow run '{id}' was not found or is not failed"
                )),
                Err(err) => fail(&format!("failed to retry workflow run '{id}': {err}")),
            }
        }
        WorkflowCommands::Prune { hours } => {
            let cutoff =
                rume::now() - chrono::Duration::hours(i64::try_from(hours).unwrap_or(i64::MAX));
            let store = open_store().await;
            match store.prune(cutoff).await {
                Ok(count) => println!(
                    "Pruned {count} workflow run(s) last updated before {}.",
                    format_time(cutoff)
                ),
                Err(err) => fail(&format!("failed to prune workflow runs: {err}")),
            }
        }
        WorkflowCommands::Recover { json } => {
            let store = open_store().await;
            match store.overdue(rume::now()).await {
                Ok(runs) => {
                    render_list(&runs, json);
                    if !json && !runs.is_empty() {
                        println!(
                            "{}",
                            style(
                                "Overdue runs are listed only; requeueing arrives with the workflow worker runtime."
                            )
                            .dim()
                        );
                    }
                }
                Err(err) => fail(&format!("failed to load overdue workflow runs: {err}")),
            }
        }
    }
}

async fn open_store() -> Box<dyn Store> {
    let db_url = match resolve_db_url() {
        Ok(Some(url)) => url,
        Ok(None) => {
            fail("DATABASE_URL is not set and database.url was not found in config/app.toml")
        }
        Err(err) => fail(&err),
    };
    let (handle, _dialect) = match connect_backend(&db_url).await {
        Ok(res) => res,
        Err(err) => fail(&err),
    };

    match handle {
        #[cfg(feature = "postgres")]
        BackendHandle::Postgres(backend) => open(Arc::new(backend)).await,
        #[cfg(feature = "sqlite")]
        BackendHandle::Sqlite(backend) => open(Arc::new(backend)).await,
        #[cfg(feature = "mysql")]
        BackendHandle::Mysql(backend) => open(Arc::new(backend)).await,
    }
}

async fn open<B: DatabaseBackend>(backend: Arc<B>) -> Box<dyn Store> {
    match SqlWorkflowStore::from_migrated(backend).await {
        Ok(store) => Box::new(store),
        Err(err) => fail(&format!("failed to prepare the workflow schema: {err}")),
    }
}

fn fail(message: &str) -> ! {
    eprintln!("{}", style(format!("error: {message}")).red());
    std::process::exit(1);
}

fn parse_status(raw: &str) -> RunStatus {
    RunStatus::parse(raw).unwrap_or_else(|| {
        fail(&format!(
            "unknown workflow status '{raw}' (expected pending, running, sleeping, waiting, completed, failed, or cancelled)"
        ))
    })
}

fn format_time(at: DateTime<Utc>) -> String {
    at.format("%Y-%m-%d %H:%M:%S UTC").to_string()
}

fn format_optional_time(at: Option<DateTime<Utc>>) -> String {
    at.map(format_time).unwrap_or_else(|| "-".to_string())
}

fn status_color(status: &str) -> Option<Color> {
    match status {
        "completed" => Some(Color::Green),
        "failed" => Some(Color::Red),
        "cancelled" => Some(Color::Yellow),
        "running" => Some(Color::Blue),
        "sleeping" => Some(Color::Cyan),
        "waiting" => Some(Color::Magenta),
        _ => None,
    }
}

/// Redacted metadata for one run.
#[derive(Debug, Serialize)]
struct RunSummary {
    id: String,
    name: String,
    status: &'static str,
    wake_at: Option<DateTime<Utc>>,
    created_at: DateTime<Utc>,
    updated_at: DateTime<Utc>,
    input_bytes: usize,
    output_bytes: Option<usize>,
    entries: usize,
    #[serde(skip_serializing_if = "Option::is_none")]
    error: Option<String>,
}

impl RunSummary {
    fn from_record(record: &RunRecord) -> Self {
        Self {
            id: record.id.to_string(),
            name: record.name.clone(),
            status: record.status.as_str(),
            wake_at: record.wake_at,
            created_at: record.created_at,
            updated_at: record.updated_at,
            input_bytes: record.input.len(),
            output_bytes: record.output.as_ref().map(Vec::len),
            entries: record.entries.len(),
            error: record.error.clone(),
        }
    }
}

/// Redacted metadata for one journal entry.
#[derive(Debug, Serialize)]
struct EntrySummary {
    key: String,
    kind: &'static str,
    #[serde(skip_serializing_if = "Option::is_none")]
    status: Option<&'static str>,
    #[serde(skip_serializing_if = "Option::is_none")]
    wake_at: Option<DateTime<Utc>>,
    output_bytes: usize,
    has_error: bool,
}

impl EntrySummary {
    fn from_entry(entry: &Entry) -> Self {
        match entry {
            Entry::Step {
                name,
                status,
                output,
                error,
            } => Self {
                key: format!("step:{name}"),
                kind: "step",
                status: Some(match status {
                    StepStatus::Completed => "completed",
                    StepStatus::Failed => "failed",
                }),
                wake_at: None,
                output_bytes: output.as_ref().map_or(0, Vec::len),
                has_error: error.is_some(),
            },
            Entry::Sleep { index, wake_at } => Self {
                key: format!("sleep:{index}"),
                kind: "sleep",
                status: None,
                wake_at: Some(*wake_at),
                output_bytes: 0,
                has_error: false,
            },
            Entry::Now { .. } => Self {
                key: entry.key(),
                kind: "now",
                status: None,
                wake_at: None,
                output_bytes: 0,
                has_error: false,
            },
            Entry::Uuid { .. } => Self {
                key: entry.key(),
                kind: "uuid",
                status: None,
                wake_at: None,
                output_bytes: 0,
                has_error: false,
            },
        }
    }
}

/// Redacted detail view for `rume workflow show`.
#[derive(Debug, Serialize)]
struct RunDetail {
    #[serde(flatten)]
    summary: RunSummary,
    journal: Vec<EntrySummary>,
}

fn render_list(runs: &[RunRecord], json: bool) {
    let views: Vec<RunSummary> = runs.iter().map(RunSummary::from_record).collect();

    if json {
        println!(
            "{}",
            serde_json::to_string_pretty(&views).unwrap_or_else(|_| "[]".to_string())
        );
        return;
    }

    if views.is_empty() {
        println!("No workflow runs found.");
        return;
    }

    let mut table = TableBuilder::new();
    table.head(&["ID", "NAME", "STATUS", "WAKE AT", "UPDATED"]);
    for view in &views {
        let wake = format_optional_time(view.wake_at);
        let updated = format_time(view.updated_at);
        table.row_colored(&[
            (view.id.as_str(), None),
            (view.name.as_str(), None),
            (view.status, status_color(view.status)),
            (wake.as_str(), None),
            (updated.as_str(), None),
        ]);
    }
    table.render();
}

fn render_show(record: &RunRecord, json: bool) {
    let detail = RunDetail {
        summary: RunSummary::from_record(record),
        journal: record
            .entries
            .iter()
            .map(EntrySummary::from_entry)
            .collect(),
    };

    if json {
        println!(
            "{}",
            serde_json::to_string_pretty(&detail).unwrap_or_else(|_| "{}".to_string())
        );
        return;
    }

    println!("ID:        {}", detail.summary.id);
    println!("Name:      {}", detail.summary.name);
    println!("Status:    {}", detail.summary.status);
    println!("Created:   {}", format_time(detail.summary.created_at));
    println!("Updated:   {}", format_time(detail.summary.updated_at));
    println!(
        "Wake at:   {}",
        format_optional_time(detail.summary.wake_at)
    );
    println!("Input:     {} byte(s)", detail.summary.input_bytes);
    println!(
        "Output:    {}",
        detail
            .summary
            .output_bytes
            .map(|bytes| format!("{bytes} byte(s)"))
            .unwrap_or_else(|| "-".to_string())
    );
    if let Some(error) = &detail.summary.error {
        println!("Error:     {error}");
    }

    if detail.journal.is_empty() {
        println!("Journal:   (empty)");
        return;
    }

    println!("Journal:");
    let mut table = TableBuilder::new();
    table.head(&["KEY", "KIND", "STATUS", "DETAILS"]);
    for entry in &detail.journal {
        let status = entry.status.unwrap_or("-");
        let details = if let Some(wake_at) = entry.wake_at {
            format!("wake at {}", format_time(wake_at))
        } else if entry.has_error {
            format!(
                "failed (error recorded), {} output byte(s)",
                entry.output_bytes
            )
        } else {
            format!("{} output byte(s)", entry.output_bytes)
        };
        table.row(&[entry.key.as_str(), entry.kind, status, details.as_str()]);
    }
    table.render();
}

#[cfg(test)]
mod tests {
    use chrono::TimeZone;

    use super::*;
    use crate::cli::{Cli, Commands, WorkflowCommands};
    use clap::Parser;

    fn at(seconds: i64) -> DateTime<Utc> {
        Utc.timestamp_opt(seconds, 0).single().expect("instant")
    }

    fn record() -> RunRecord {
        RunRecord {
            id: RunId::from("run-1"),
            tenant_id: None,
            name: "users.onboard".to_string(),
            input: b"secret-input".to_vec(),
            status: RunStatus::Failed,
            entries: vec![
                Entry::completed_step("charge card", br#"{"secret":"card"}"#.to_vec()),
                Entry::failed_step("send email", "provider said secret-token"),
                Entry::sleep(1, at(2_000)),
            ],
            output: Some(b"secret-output".to_vec()),
            error: Some("step failed".to_string()),
            wake_at: None,
            lease_token: None,
            leased_until: None,
            created_at: at(1_000),
            updated_at: at(1_100),
        }
    }

    #[test]
    fn summary_redacts_payloads() {
        let record = record();
        let summary = RunSummary::from_record(&record);

        assert_eq!(summary.input_bytes, record.input.len());
        assert_eq!(
            summary.output_bytes,
            Some(record.output.as_ref().expect("output").len())
        );
        assert_eq!(summary.entries, 3);

        let json = serde_json::to_string(&summary).expect("json");
        assert!(!json.contains("secret-input"));
        assert!(!json.contains("secret-output"));
        assert!(json.contains("\"input_bytes\""));
    }

    #[test]
    fn detail_redacts_entry_payloads() {
        let record = record();
        let detail = RunDetail {
            summary: RunSummary::from_record(&record),
            journal: record
                .entries
                .iter()
                .map(EntrySummary::from_entry)
                .collect(),
        };

        assert_eq!(detail.journal[0].key, "step:charge card");
        assert_eq!(detail.journal[0].status, Some("completed"));
        assert!(detail.journal[0].output_bytes > 0);
        assert_eq!(detail.journal[1].status, Some("failed"));
        assert!(detail.journal[1].has_error);
        assert_eq!(detail.journal[2].kind, "sleep");
        assert_eq!(detail.journal[2].wake_at, Some(at(2_000)));

        let json = serde_json::to_string(&detail).expect("json");
        assert!(!json.contains("secret"));
        assert!(!json.contains("provider said"));
        assert!(json.contains("has_error"));
    }

    #[test]
    fn parses_status_names() {
        for (raw, expected) in [
            ("pending", RunStatus::Pending),
            ("running", RunStatus::Running),
            ("sleeping", RunStatus::Sleeping),
            ("waiting", RunStatus::Waiting),
            ("completed", RunStatus::Completed),
            ("failed", RunStatus::Failed),
            ("cancelled", RunStatus::Cancelled),
        ] {
            assert_eq!(parse_status(raw), expected);
        }
    }

    #[test]
    fn formats_times_in_utc() {
        assert_eq!(format_time(at(0)), "1970-01-01 00:00:00 UTC");
        assert_eq!(format_optional_time(None), "-");
        assert_eq!(format_optional_time(Some(at(0))), "1970-01-01 00:00:00 UTC");
    }

    #[test]
    fn cli_parses_workflow_commands() {
        let parsed = Cli::try_parse_from([
            "rume",
            "workflow",
            "list",
            "--status",
            "failed",
            "--name",
            "users.onboard",
            "--limit",
            "5",
            "--json",
        ])
        .expect("workflow list");
        match parsed.command {
            Some(Commands::Workflow {
                command:
                    WorkflowCommands::List {
                        status,
                        name,
                        limit,
                        json,
                    },
            }) => {
                assert_eq!(status.as_deref(), Some("failed"));
                assert_eq!(name.as_deref(), Some("users.onboard"));
                assert_eq!(limit, 5);
                assert!(json);
            }
            _ => panic!("expected workflow list"),
        }

        let show = Cli::try_parse_from(["rume", "workflow", "show", "run-1", "--json"])
            .expect("workflow show");
        match show.command {
            Some(Commands::Workflow {
                command: WorkflowCommands::Show { id, json },
            }) => {
                assert_eq!(id, "run-1");
                assert!(json);
            }
            _ => panic!("expected workflow show"),
        }

        let cancel = Cli::try_parse_from([
            "rume",
            "workflow",
            "cancel",
            "run-1",
            "--reason",
            "tenant closed",
        ])
        .expect("workflow cancel");
        match cancel.command {
            Some(Commands::Workflow {
                command: WorkflowCommands::Cancel { id, reason },
            }) => {
                assert_eq!(id, "run-1");
                assert_eq!(reason.as_deref(), Some("tenant closed"));
            }
            _ => panic!("expected workflow cancel"),
        }

        let retry =
            Cli::try_parse_from(["rume", "workflow", "retry", "run-1"]).expect("workflow retry");
        match retry.command {
            Some(Commands::Workflow {
                command: WorkflowCommands::Retry { id },
            }) => assert_eq!(id, "run-1"),
            _ => panic!("expected workflow retry"),
        }

        let prune = Cli::try_parse_from(["rume", "workflow", "prune"]).expect("workflow prune");
        match prune.command {
            Some(Commands::Workflow {
                command: WorkflowCommands::Prune { hours },
            }) => assert_eq!(hours, 24),
            _ => panic!("expected workflow prune"),
        }

        let prune = Cli::try_parse_from(["rume", "workflow", "prune", "--hours", "72"])
            .expect("workflow prune");
        match prune.command {
            Some(Commands::Workflow {
                command: WorkflowCommands::Prune { hours },
            }) => assert_eq!(hours, 72),
            _ => panic!("expected workflow prune"),
        }

        let recover = Cli::try_parse_from(["rume", "workflow", "recover", "--json"])
            .expect("workflow recover");
        match recover.command {
            Some(Commands::Workflow {
                command: WorkflowCommands::Recover { json },
            }) => assert!(json),
            _ => panic!("expected workflow recover"),
        }
    }
}
