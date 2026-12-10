use clap::{Parser, Subcommand, ValueEnum};

/// Supported database SQL dialects for newly scaffolded projects.
///
/// This is a `clap::ValueEnum` adapter over [`rume::persistence::SqlDialect`]:
/// the canonical dialect type lives in `rume-foundation`, but `clap` cannot
/// implement its foreign `ValueEnum` trait for it here.
#[derive(ValueEnum, Clone, Copy, Debug, PartialEq, Eq)]
pub enum NewProjectDialect {
    Sqlite,
    Postgres,
    Mysql,
}

impl From<NewProjectDialect> for rume::persistence::SqlDialect {
    fn from(dialect: NewProjectDialect) -> Self {
        match dialect {
            NewProjectDialect::Sqlite => Self::Sqlite,
            NewProjectDialect::Postgres => Self::Postgres,
            NewProjectDialect::Mysql => Self::MySql,
        }
    }
}

/// Mutating MCP tools that can be opted into with `rume mcp --allow`.
#[derive(ValueEnum, Clone, Copy, Debug, PartialEq, Eq)]
pub enum AllowTool {
    /// Execute a registered application task.
    #[value(name = "run-task", alias = "run_task")]
    RunTask,
}

/// Rule formats for `rume ai:rules` and `rume ai:prompt`.
#[derive(ValueEnum, Clone, Copy, Debug, PartialEq, Eq)]
pub enum AiFormat {
    /// `AGENTS.md`, the agent-agnostic repository instruction file.
    Agents,
    /// `CLAUDE.md`, Claude Code's project memory file.
    Claude,
    /// A Cursor rule (`.mdc`) with YAML frontmatter.
    Cursor,
    /// GitHub Copilot repository instructions.
    Copilot,
    /// Every format (only valid for `ai:rules`).
    All,
}

/// Rewrites the documented hidden `db:*` shortcuts into `db <command>`.
///
/// Why: `rume db:migrate` predates the nested `db` subcommand and is still
/// documented and scripted against; normalizing argv keeps one implementation
/// of each command instead of duplicating dispatch.
pub fn normalize_db_shortcuts(args: impl IntoIterator<Item = String>) -> Vec<String> {
    let mut args = args.into_iter();
    let mut normalized = Vec::new();
    // argv[0] is the program name and is never rewritten.
    if let Some(program) = args.next() {
        normalized.push(program);
    }
    // Why: only the subcommand position is rewritten. Positional values such as
    // `rume task run db:seed` (or prompts and paths containing `db:*`) must
    // pass through verbatim.
    if let Some(subcommand) = args.next() {
        match subcommand.as_str() {
            "db:status" => normalized.extend(["db".to_string(), "status".to_string()]),
            "db:migrate" => normalized.extend(["db".to_string(), "migrate".to_string()]),
            "db:rollback" => normalized.extend(["db".to_string(), "rollback".to_string()]),
            "db:seed" => normalized.extend(["db".to_string(), "seed".to_string()]),
            _ => normalized.push(subcommand),
        }
    }
    normalized.extend(args);
    normalized
}

#[derive(Parser)]
#[command(name = "rume", version, about = "Rume framework CLI")]
pub struct Cli {
    /// Disable colored output.
    #[arg(long, global = true)]
    pub no_color: bool,
    #[command(subcommand)]
    pub command: Option<Commands>,
}

#[derive(Subcommand)]
pub enum Commands {
    /// Scaffold a new Rume project.
    New {
        /// Project name.
        name: Option<String>,
        /// Path to local Rume framework crate (for local development or testing).
        #[arg(long)]
        path: Option<String>,
        /// Rume version to depend on (defaults to CLI version).
        #[arg(long)]
        version: Option<String>,
        /// Target SQL dialect for scaffolded query placeholders (sqlite, postgres, mysql).
        #[arg(long, value_enum, default_value_t = NewProjectDialect::Sqlite)]
        dialect: NewProjectDialect,
    },
    /// Scaffold and test Rume packages.
    Package {
        #[command(subcommand)]
        command: PackageCommands,
    },
    /// Inspect and validate environment/configuration.
    Env {
        #[command(subcommand)]
        command: EnvCommands,
    },
    /// Inspect and validate configuration.
    Config {
        #[command(subcommand)]
        command: ConfigCommands,
    },
    /// Validate the project setup.
    Doctor {
        /// Output format: human (default) or json.
        #[arg(long, default_value = "human")]
        format: String,
        /// Output as JSON.
        #[arg(long)]
        json: bool,
    },
    /// List registered routes.
    #[command(name = "list:routes", alias = "list-routes")]
    ListRoutes {
        /// Name of the binary to run if the project has multiple binaries.
        #[arg(long)]
        bin: Option<String>,
        /// Output format: human (default) or json.
        #[arg(long, default_value = "human")]
        format: String,
        /// Output routes as JSON.
        #[arg(long)]
        json: bool,
    },
    /// Inspect the application manifest or one of its sections.
    Inspect {
        /// Manifest section to print (project, modules, packages, routes, config, tasks, ...).
        #[arg(long)]
        section: Option<String>,
        /// Name of the binary to run if the project has multiple binaries.
        #[arg(long)]
        bin: Option<String>,
        /// Print compact JSON instead of pretty JSON.
        #[arg(long)]
        compact: bool,
    },
    /// Run a local MCP server for the current project (stdio by default, optional HTTP).
    Mcp {
        /// Print the MCP tool/resource catalog as JSON and exit.
        #[arg(long)]
        json: bool,
        /// Name of the binary to run if the project has multiple binaries.
        #[arg(long)]
        bin: Option<String>,
        /// Skip loading the OpenAPI spec (avoids a second application boot).
        #[arg(long)]
        no_openapi: bool,
        /// Explicitly stay read-only (the default).
        #[arg(long, conflicts_with = "allow")]
        read_only: bool,
        /// Opt into a mutating MCP tool (repeatable): run-task.
        #[arg(long, value_enum, value_name = "TOOL")]
        allow: Vec<AllowTool>,
        /// Serve the stateless Streamable HTTP transport on this address instead of stdio.
        #[arg(long, value_name = "ADDR", num_args = 0..=1, default_missing_value = "127.0.0.1:9401")]
        http: Option<std::net::SocketAddr>,
        /// Bearer token for HTTP (defaults to RUME_MCP_TOKEN).
        #[arg(long, value_name = "TOKEN", requires = "http")]
        token: Option<String>,
        /// Allow binding HTTP to a non-loopback address (requires a token).
        #[arg(long, requires = "http")]
        allow_remote: bool,
        /// Disable bearer auth; only allowed for a loopback HTTP bind.
        #[arg(long, requires = "http", conflicts_with = "token")]
        no_auth: bool,
    },
    /// Generate editor/agent rule files from the project manifest.
    #[command(name = "ai:rules", alias = "ai-rules")]
    AiRules {
        /// Rule format to render: agents, claude, cursor, copilot, or all.
        #[arg(long, value_enum, default_value_t = AiFormat::Agents)]
        format: AiFormat,
        /// Write one file per format under this directory instead of printing.
        #[arg(long)]
        out: Option<std::path::PathBuf>,
        /// Name of the binary to run if the project has multiple binaries.
        #[arg(long)]
        bin: Option<String>,
    },
    /// Print compact project context for an AI prompt.
    #[command(name = "ai:context", alias = "ai-context")]
    AiContext {
        /// Emit the raw manifest slice as JSON.
        #[arg(long)]
        json: bool,
        /// Name of the binary to run if the project has multiple binaries.
        #[arg(long)]
        bin: Option<String>,
    },
    /// Assemble a prompt from a request, project context, conventions, and docs.
    #[command(name = "ai:prompt", alias = "ai-prompt")]
    AiPrompt {
        /// What the agent should do.
        request: String,
        /// Rule format whose conventions are embedded.
        #[arg(long, value_enum, default_value_t = AiFormat::Agents)]
        format: AiFormat,
        /// Documentation page to include (repeatable, must stay under docs/).
        #[arg(long = "include", value_name = "DOC")]
        include: Vec<std::path::PathBuf>,
        /// Name of the binary to run if the project has multiple binaries.
        #[arg(long)]
        bin: Option<String>,
    },
    /// Generate shell completions.
    Completions {
        #[arg(value_enum)]
        shell: clap_complete::Shell,
    },
    /// Install agent/IDE integration files.
    Skill {
        #[command(subcommand)]
        command: SkillCommands,
    },
    /// Regenerate barrel and registration files.
    Codegen {
        /// Show planned file modifications without writing to disk.
        #[arg(long)]
        dry_run: bool,
    },
    /// Generate a component.
    Generate {
        kind: Option<String>,
        name: Option<String>,
    },
    /// Create a new versioned database migration pair (.up.sql and .down.sql).
    #[command(name = "make:migration", alias = "make-migration")]
    MakeMigration {
        /// Migration name (e.g. create_users_table).
        name: Option<String>,
    },
    /// Database migration management.
    Db {
        #[command(subcommand)]
        command: DbCommands,
    },
    /// Validate SQL files in the project for syntax and non-empty queries.
    #[command(name = "sql:check", alias = "sql-check")]
    SqlCheck {
        /// Path to directory containing SQL files (defaults to `sql`).
        #[arg(long)]
        path: Option<String>,
        /// Shorthand for `--path migrations`.
        #[arg(long, conflicts_with = "path")]
        migrations: bool,
        /// Target dialect to validate against (postgres, sqlite, mysql).
        #[arg(long)]
        dialect: Option<String>,
        /// Verify SQL statements against the live database via EXPLAIN.
        #[arg(long)]
        db: bool,
        /// Enable production-safety lint rules for locking or rewriting DDL.
        #[arg(long)]
        production: bool,
        /// Exit non-zero on lint warnings as well as errors.
        #[arg(long)]
        strict: bool,
        /// Output format: human (default) or json.
        #[arg(long, default_value = "human")]
        format: String,
        /// Output as JSON.
        #[arg(long)]
        json: bool,
    },
    /// List or run registered application tasks.
    Task {
        #[command(subcommand)]
        command: TaskCommands,
    },
    /// Inspect and administer durable workflow runs.
    Workflow {
        #[command(subcommand)]
        command: WorkflowCommands,
    },
    /// Export OpenAPI v3.1 JSON or generate a typed TypeScript SDK client.
    Openapi {
        #[command(subcommand)]
        command: OpenapiCommands,
    },
    /// Run the application in live-reload development mode.
    Dev {
        /// Name of the binary to run if the project has multiple binaries.
        #[arg(long)]
        bin: Option<String>,
        /// Paths to watch for changes (repeatable; defaults to src, config, migrations, sql, Cargo.toml).
        #[arg(long)]
        watch: Vec<std::path::PathBuf>,
        /// Skip running `db migrate` before initial server boot.
        #[arg(long)]
        no_migrate: bool,
        /// Debounce window in milliseconds before restarting on changes.
        #[arg(long, default_value_t = 300)]
        debounce_ms: u64,
        /// Roles to supervise (repeatable or comma-separated): server, worker, scheduler, relay.
        #[arg(long, value_delimiter = ',')]
        role: Vec<String>,
        /// Local infrastructure policy: auto (reuse, then Docker, then local fallback), docker, or none.
        #[arg(long, value_enum, default_value = "auto")]
        infra: crate::commands::dev_infra::InfraMode,
        /// Leave provisioned containers running on exit.
        #[arg(long)]
        keep: bool,
        /// Discard this namespace's containers and state, then provision from scratch.
        #[arg(long)]
        fresh: bool,
        /// Sweep inactive dev namespaces older than this (7d, 24h, 90m, or seconds; default 7d).
        #[arg(long, value_parser = crate::commands::dev_infra::parse_duration)]
        stale_after: Option<std::time::Duration>,
        /// Do not start the dashboard UI.
        #[arg(long)]
        no_ui: bool,
        /// Dashboard bind address.
        #[arg(long, default_value = "127.0.0.1:9400")]
        ui_addr: std::net::SocketAddr,
        /// Address of the running application HTTP server for the dashboard.
        /// Defaults to `HOST`/`PORT` from `.env`, else `127.0.0.1:3333`.
        #[arg(long)]
        app_addr: Option<std::net::SocketAddr>,
    },
}

#[derive(Subcommand, Debug, Clone)]
pub enum OpenapiCommands {
    /// Export the application's OpenAPI v3.1 JSON specification.
    Export {
        /// Name of the binary to run if the project has multiple binaries.
        #[arg(long)]
        bin: Option<String>,
        /// Write output to a file instead of stdout.
        #[arg(long)]
        out: Option<std::path::PathBuf>,
    },
    /// Generate typed TypeScript interfaces and a fetch client from OpenAPI JSON.
    Ts {
        /// Name of the binary to run if the project has multiple binaries.
        #[arg(long)]
        bin: Option<String>,
        /// Read OpenAPI JSON from a file instead of inspecting the project binary.
        #[arg(long)]
        input: Option<std::path::PathBuf>,
        /// Write generated TypeScript to a file instead of stdout.
        #[arg(long)]
        out: Option<std::path::PathBuf>,
    },
}

#[derive(Subcommand, Debug, Clone)]
pub enum PackageCommands {
    /// Scaffold a new Rume package library crate.
    New {
        /// Package name.
        name: Option<String>,
        /// Path to local Rume framework crate (for local development or testing).
        #[arg(long)]
        path: Option<String>,
        /// Rume version to depend on (defaults to CLI version).
        #[arg(long)]
        rume_version: Option<String>,
    },
    /// Run a package's test suite and validate its Rume dependency.
    Test {
        /// Package crate root (defaults to the current directory).
        #[arg(long)]
        path: Option<String>,
        /// Test only the named binary target.
        #[arg(long)]
        bin: Option<String>,
        /// Build the tests without running them.
        #[arg(long)]
        no_run: bool,
    },
}

#[derive(Subcommand, Debug, Clone)]
pub enum TaskCommands {
    /// List registered application tasks.
    List {
        /// Name of the binary to run if the project has multiple binaries.
        #[arg(long)]
        bin: Option<String>,
        /// Output format: human (default) or json.
        #[arg(long, default_value = "human")]
        format: String,
        /// Output tasks as JSON.
        #[arg(long)]
        json: bool,
    },
    /// Run a registered application task.
    Run {
        /// Name of the task to execute.
        name: String,
        /// Name of the binary to run if the project has multiple binaries.
        #[arg(long)]
        bin: Option<String>,
    },
}

#[derive(Subcommand, Debug, Clone, PartialEq, Eq)]
pub enum WorkflowCommands {
    /// List workflow runs, newest first.
    List {
        /// Only show runs with this status (pending, running, sleeping, waiting, completed, failed, cancelled).
        #[arg(long)]
        status: Option<String>,
        /// Only show runs of this workflow name.
        #[arg(long)]
        name: Option<String>,
        /// Maximum number of runs to show.
        #[arg(long, default_value_t = 50)]
        limit: usize,
        /// Output runs as JSON.
        #[arg(long)]
        json: bool,
    },
    /// Show one workflow run and its journal.
    Show {
        /// Run ID.
        id: String,
        /// Output the run as JSON.
        #[arg(long)]
        json: bool,
    },
    /// Cancel a workflow run.
    Cancel {
        /// Run ID.
        id: String,
        /// Reason recorded with the cancellation.
        #[arg(long)]
        reason: Option<String>,
    },
    /// Retry a failed workflow run.
    Retry {
        /// Run ID.
        id: String,
    },
    /// Delete terminal runs older than a cutoff.
    Prune {
        /// Only delete runs last updated more than this many hours ago.
        #[arg(long, default_value_t = 24)]
        hours: u64,
    },
    /// List overdue sleeping runs that need recovery.
    Recover {
        /// Output runs as JSON.
        #[arg(long)]
        json: bool,
    },
}

#[derive(Subcommand, Debug, Clone)]
pub enum DbCommands {
    /// Inspect migration ledger and pending migrations.
    Status,
    /// Execute pending migrations against the configured database.
    Migrate,
    /// Rollback the most recently applied migration.
    Rollback,
    /// Execute database seed scripts.
    Seed {
        /// Directory containing `.sql` seed files (defaults to `seeds`).
        #[arg(long)]
        path: Option<String>,
        /// Comma-separated list of seed names to run.
        #[arg(long, value_delimiter = ',')]
        only: Option<Vec<String>>,
    },
}

#[derive(Subcommand)]
pub enum EnvCommands {
    /// Inspect resolved environment and configuration.
    Check {
        /// Include variables inherited from the process environment.
        #[arg(long)]
        all: bool,
        /// Show secret values in plaintext (default: redacted).
        #[arg(long)]
        unredacted: bool,
        /// Output format: human (default) or json.
        #[arg(long, default_value = "human")]
        format: String,
        /// Output as JSON.
        #[arg(long)]
        json: bool,
    },
    /// Explain how a single environment variable was resolved (secret values are always redacted).
    Explain {
        /// Environment variable name to explain.
        key: String,
        /// Output as JSON.
        #[arg(long)]
        json: bool,
    },
}

#[derive(Subcommand)]
pub enum ConfigCommands {
    /// Print the merged configuration.
    Check {
        /// Show secret values in plaintext (default: redacted).
        #[arg(long)]
        unredacted: bool,
        /// Output format: human (default) or json.
        #[arg(long, default_value = "human")]
        format: String,
        /// Output as JSON.
        #[arg(long)]
        json: bool,
    },
    /// Explain how a configuration key was resolved and its source provenance.
    Explain {
        /// Config key to explain (e.g. app.name or database.url).
        key: String,
        /// Show secret values in plaintext without redaction.
        #[arg(long)]
        unredacted: bool,
        /// Output as JSON.
        #[arg(long)]
        json: bool,
    },
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn db_shortcuts_normalize_to_the_nested_subcommand() {
        let args = normalize_db_shortcuts(["rume", "db:migrate", "--no-color"].map(String::from));
        assert_eq!(args, ["rume", "db", "migrate", "--no-color"]);

        let args = normalize_db_shortcuts(["rume", "db:status"].map(String::from));
        assert_eq!(args, ["rume", "db", "status"]);

        // Unrelated commands are untouched.
        let args = normalize_db_shortcuts(["rume", "make:migration", "users"].map(String::from));
        assert_eq!(args, ["rume", "make:migration", "users"]);
    }

    #[test]
    fn db_shortcut_normalization_never_splits_other_arguments() {
        let args = normalize_db_shortcuts(
            [
                "/usr/local/bin/rume app",
                "ai:prompt",
                "add users endpoint",
                "--path",
                "/My Dir/app",
                "db:seed",
            ]
            .map(String::from),
        );
        assert_eq!(
            args,
            [
                "/usr/local/bin/rume app",
                "ai:prompt",
                "add users endpoint",
                "--path",
                "/My Dir/app",
                "db:seed",
            ]
        );

        // A `db:*` value in a positional slot is data, not a subcommand.
        let args = normalize_db_shortcuts(["rume", "task", "run", "db:seed"].map(String::from));
        assert_eq!(args, ["rume", "task", "run", "db:seed"]);
    }

    #[test]
    fn parses_mcp_command_flags() {
        let cli = Cli::try_parse_from(["rume", "mcp", "--json", "--bin", "api", "--no-openapi"])
            .expect("mcp command parses");
        match cli.command {
            Some(Commands::Mcp {
                json,
                bin,
                no_openapi,
                read_only,
                allow,
                ..
            }) => {
                assert!(json);
                assert_eq!(bin.as_deref(), Some("api"));
                assert!(no_openapi);
                assert!(!read_only);
                assert!(allow.is_empty());
            }
            _ => panic!("expected the mcp command"),
        }
    }

    #[test]
    fn parses_package_new_flags() {
        let cli = Cli::try_parse_from([
            "rume",
            "package",
            "new",
            "rume-billing",
            "--path",
            "../crates/core",
            "--rume-version",
            "0.1.0",
        ])
        .expect("package new command parses");
        match cli.command {
            Some(Commands::Package {
                command:
                    PackageCommands::New {
                        name,
                        path,
                        rume_version,
                    },
            }) => {
                assert_eq!(name.as_deref(), Some("rume-billing"));
                assert_eq!(path.as_deref(), Some("../crates/core"));
                assert_eq!(rume_version.as_deref(), Some("0.1.0"));
            }
            _ => panic!("expected the package new command"),
        }
    }

    #[test]
    fn package_new_defaults_are_optional() {
        let cli =
            Cli::try_parse_from(["rume", "package", "new"]).expect("package new command parses");
        match cli.command {
            Some(Commands::Package {
                command:
                    PackageCommands::New {
                        name,
                        path,
                        rume_version,
                    },
            }) => {
                assert!(name.is_none());
                assert!(path.is_none());
                assert!(rume_version.is_none());
            }
            _ => panic!("expected the package new command"),
        }
    }

    #[test]
    fn parses_package_test_flags() {
        let cli = Cli::try_parse_from([
            "rume",
            "package",
            "test",
            "--path",
            "rume-billing",
            "--bin",
            "rume-billing",
            "--no-run",
        ])
        .expect("package test command parses");
        match cli.command {
            Some(Commands::Package {
                command: PackageCommands::Test { path, bin, no_run },
            }) => {
                assert_eq!(path.as_deref(), Some("rume-billing"));
                assert_eq!(bin.as_deref(), Some("rume-billing"));
                assert!(no_run);
            }
            _ => panic!("expected the package test command"),
        }
    }

    #[test]
    fn package_test_defaults_to_current_directory_and_run() {
        let cli =
            Cli::try_parse_from(["rume", "package", "test"]).expect("package test command parses");
        match cli.command {
            Some(Commands::Package {
                command: PackageCommands::Test { path, bin, no_run },
            }) => {
                assert!(path.is_none());
                assert!(bin.is_none());
                assert!(!no_run);
            }
            _ => panic!("expected the package test command"),
        }
    }

    #[test]
    fn mcp_defaults_to_stdio_with_openapi() {
        let cli = Cli::try_parse_from(["rume", "mcp"]).expect("mcp command parses");
        match cli.command {
            Some(Commands::Mcp {
                json,
                bin,
                no_openapi,
                read_only,
                allow,
                ..
            }) => {
                assert!(!json);
                assert!(bin.is_none());
                assert!(!no_openapi);
                assert!(!read_only);
                assert!(allow.is_empty());
            }
            _ => panic!("expected the mcp command"),
        }
    }

    #[test]
    fn mcp_allow_is_repeatable_and_accepts_both_separators() {
        let cli =
            Cli::try_parse_from(["rume", "mcp", "--allow", "run-task", "--allow", "run_task"])
                .expect("mcp --allow parses");
        match cli.command {
            Some(Commands::Mcp { allow, .. }) => {
                assert_eq!(allow, vec![AllowTool::RunTask, AllowTool::RunTask]);
            }
            _ => panic!("expected the mcp command"),
        }

        assert!(
            Cli::try_parse_from(["rume", "mcp", "--allow", "nope"]).is_err(),
            "unknown tools must be rejected by clap"
        );
        assert!(
            Cli::try_parse_from(["rume", "mcp", "--read-only", "--allow", "run-task"]).is_err(),
            "--read-only conflicts with --allow"
        );
    }

    #[test]
    fn mcp_http_is_off_by_default() {
        let cli = Cli::try_parse_from(["rume", "mcp"]).expect("mcp command parses");
        match cli.command {
            Some(Commands::Mcp {
                http,
                token,
                allow_remote,
                no_auth,
                ..
            }) => {
                assert!(http.is_none());
                assert!(token.is_none());
                assert!(!allow_remote);
                assert!(!no_auth);
            }
            _ => panic!("expected the mcp command"),
        }
    }

    #[test]
    fn mcp_http_parses_address_token_and_remote_flags() {
        let cli = Cli::try_parse_from([
            "rume",
            "mcp",
            "--http",
            "127.0.0.1:9401",
            "--token",
            "s3cret",
            "--allow-remote",
        ])
        .expect("mcp --http parses");
        match cli.command {
            Some(Commands::Mcp {
                http,
                token,
                allow_remote,
                no_auth,
                ..
            }) => {
                assert_eq!(http, Some("127.0.0.1:9401".parse().expect("address")));
                assert_eq!(token.as_deref(), Some("s3cret"));
                assert!(allow_remote);
                assert!(!no_auth);
            }
            _ => panic!("expected the mcp command"),
        }
    }

    #[test]
    fn mcp_http_without_an_address_defaults_to_loopback() {
        let cli = Cli::try_parse_from(["rume", "mcp", "--http"]).expect("mcp --http parses");
        match cli.command {
            Some(Commands::Mcp { http, .. }) => {
                assert_eq!(http, Some("127.0.0.1:9401".parse().expect("address")));
            }
            _ => panic!("expected the mcp command"),
        }
    }

    #[test]
    fn mcp_http_no_auth_conflicts_with_a_token() {
        assert!(
            Cli::try_parse_from([
                "rume",
                "mcp",
                "--http",
                "127.0.0.1:9401",
                "--token",
                "s3cret",
                "--no-auth",
            ])
            .is_err(),
            "--no-auth and --token are mutually exclusive"
        );
    }

    #[test]
    fn mcp_http_transport_flags_require_http() {
        assert!(Cli::try_parse_from(["rume", "mcp", "--token", "s3cret"]).is_err());
        assert!(Cli::try_parse_from(["rume", "mcp", "--allow-remote"]).is_err());
        assert!(Cli::try_parse_from(["rume", "mcp", "--no-auth"]).is_err());
    }

    #[test]
    fn parses_ai_rules_flags() {
        let cli = Cli::try_parse_from([
            "rume",
            "ai:rules",
            "--format",
            "cursor",
            "--out",
            "agent-rules",
        ])
        .expect("ai:rules parses");
        match cli.command {
            Some(Commands::AiRules { format, out, .. }) => {
                assert_eq!(format, AiFormat::Cursor);
                assert_eq!(out, Some(std::path::PathBuf::from("agent-rules")));
            }
            _ => panic!("expected the ai:rules command"),
        }
    }

    #[test]
    fn ai_rules_defaults_to_agents_on_stdout() {
        let cli = Cli::try_parse_from(["rume", "ai:rules"]).expect("ai:rules parses");
        match cli.command {
            Some(Commands::AiRules { format, out, .. }) => {
                assert_eq!(format, AiFormat::Agents);
                assert!(out.is_none());
            }
            _ => panic!("expected the ai:rules command"),
        }

        let cli = Cli::try_parse_from(["rume", "ai:rules", "--format", "all"]).expect("all parses");
        match cli.command {
            Some(Commands::AiRules { format, .. }) => assert_eq!(format, AiFormat::All),
            _ => panic!("expected the ai:rules command"),
        }

        assert!(Cli::try_parse_from(["rume", "ai:rules", "--format", "nope"]).is_err());
    }

    #[test]
    fn parses_ai_context_json() {
        let cli = Cli::try_parse_from(["rume", "ai:context", "--json"]).expect("ai:context parses");
        match cli.command {
            Some(Commands::AiContext { json, .. }) => assert!(json),
            _ => panic!("expected the ai:context command"),
        }

        let cli = Cli::try_parse_from(["rume", "ai:context"]).expect("ai:context parses");
        match cli.command {
            Some(Commands::AiContext { json, .. }) => assert!(!json),
            _ => panic!("expected the ai:context command"),
        }
    }

    #[test]
    fn parses_ai_prompt_format_and_includes() {
        let cli = Cli::try_parse_from([
            "rume",
            "ai:prompt",
            "add an endpoint",
            "--format",
            "claude",
            "--include",
            "docs/guides/mcp.md",
            "--include",
            "guides/routing.md",
        ])
        .expect("ai:prompt parses");
        match cli.command {
            Some(Commands::AiPrompt {
                request,
                format,
                include,
                ..
            }) => {
                assert_eq!(request, "add an endpoint");
                assert_eq!(format, AiFormat::Claude);
                assert_eq!(
                    include,
                    vec![
                        std::path::PathBuf::from("docs/guides/mcp.md"),
                        std::path::PathBuf::from("guides/routing.md")
                    ]
                );
            }
            _ => panic!("expected the ai:prompt command"),
        }
    }

    #[test]
    fn ai_prompt_requires_a_request() {
        assert!(Cli::try_parse_from(["rume", "ai:prompt"]).is_err());
        let cli = Cli::try_parse_from(["rume", "ai:prompt", "ship it"]).expect("ai:prompt parses");
        match cli.command {
            Some(Commands::AiPrompt {
                format, include, ..
            }) => {
                assert_eq!(format, AiFormat::Agents);
                assert!(include.is_empty());
            }
            _ => panic!("expected the ai:prompt command"),
        }
    }

    #[test]
    fn dev_parses_fresh_and_stale_after() {
        let cli = Cli::try_parse_from([
            "rume",
            "dev",
            "--fresh",
            "--stale-after",
            "24h",
            "--keep",
            "--infra",
            "docker",
        ])
        .expect("dev command parses");
        match cli.command {
            Some(Commands::Dev {
                fresh,
                stale_after,
                keep,
                infra,
                ..
            }) => {
                assert!(fresh);
                assert_eq!(stale_after, Some(std::time::Duration::from_secs(86_400)));
                assert!(keep);
                assert_eq!(infra, crate::commands::dev_infra::InfraMode::Docker);
            }
            _ => panic!("expected the dev command"),
        }
    }

    #[test]
    fn dev_stale_after_is_optional() {
        let cli = Cli::try_parse_from(["rume", "dev"]).expect("dev command parses");
        match cli.command {
            Some(Commands::Dev {
                fresh, stale_after, ..
            }) => {
                assert!(!fresh);
                assert!(stale_after.is_none());
            }
            _ => panic!("expected the dev command"),
        }
    }

    #[test]
    fn dev_rejects_invalid_stale_after() {
        assert!(Cli::try_parse_from(["rume", "dev", "--stale-after", "7w"]).is_err());
        assert!(Cli::try_parse_from(["rume", "dev", "--stale-after", "soon"]).is_err());
    }
}

/// `rume skill` subcommands.
#[derive(Subcommand)]
pub enum SkillCommands {
    /// Write MCP client configuration snippets for common IDEs and agents.
    Install {
        /// Target IDE/agent (defaults to all).
        #[arg(long, value_enum, default_value_t = SkillTarget::All)]
        target: SkillTarget,
        /// Overwrite existing configuration files.
        #[arg(long)]
        force: bool,
    },
}

/// MCP client configurations written by `rume skill install`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, clap::ValueEnum)]
pub enum SkillTarget {
    /// Claude Code / Cursor (`.mcp.json`).
    Claude,
    /// VS Code (`.vscode/mcp.json`).
    Vscode,
    /// Codex/OpenAI-style agents (`~/.codex/config.toml` snippet).
    Codex,
    /// Every supported target.
    All,
}
