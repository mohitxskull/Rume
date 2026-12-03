mod ai;
mod codegen;
mod config;
mod db;
mod dev;
mod dev_dashboard;
pub(crate) mod dev_infra;
mod dev_logs;
mod dev_supervisor;
mod docs_mcp;
mod doctor;
mod env;
mod generate;
mod inspect;
mod list_routes;
mod mcp;
mod new;
mod openapi;
mod package;
mod sql_check;
mod sql_lint;
mod task;
mod workflow;

use crate::cli::{Cli, Commands};
pub fn require_rume_project() {
    if !std::path::Path::new("config/app.toml").is_file() {
        eprintln!("error: not a Rume project (config/app.toml not found)");
        eprintln!("hint: run `rume new <name>` to create one, or cd into a Rume project");
        std::process::exit(1);
    }
}

pub async fn run(cli: Cli) {
    if cli.no_color {
        console::set_colors_enabled(false);
    }

    match cli.command {
        Some(Commands::New {
            name,
            path,
            version,
            dialect,
        }) => {
            let name = match name {
                Some(n) => n,
                None => crate::prompts::ask("project name"),
            };
            if name.is_empty() {
                eprintln!("error: project name is required");
                std::process::exit(1);
            }
            new::run(&name, path.as_deref(), version.as_deref(), dialect);
        }
        Some(Commands::Package { command }) => match command {
            crate::cli::PackageCommands::New {
                name,
                path,
                rume_version,
            } => {
                let name = match name {
                    Some(n) => n,
                    None => crate::prompts::ask("package name"),
                };
                if name.is_empty() {
                    eprintln!("error: package name is required");
                    std::process::exit(1);
                }
                package::run(&name, path.as_deref(), rume_version.as_deref());
            }
            crate::cli::PackageCommands::Test { path, bin, no_run } => {
                package::run_test(path.as_deref(), bin.as_deref(), no_run);
            }
        },
        Some(Commands::Env { command }) => {
            require_rume_project();
            env::run(command);
        }
        Some(Commands::Config { command }) => {
            require_rume_project();
            config::run(command);
        }
        Some(Commands::Doctor { format, json }) => {
            require_rume_project();
            let fmt = if json { "json" } else { &format };
            doctor::run(fmt).await;
        }
        Some(Commands::ListRoutes { bin, format, json }) => {
            require_rume_project();
            let is_json = json || format == "json";
            list_routes::run(bin.as_deref(), is_json);
        }
        Some(Commands::Inspect {
            section,
            bin,
            compact,
        }) => {
            require_rume_project();
            inspect::run(bin.as_deref(), section.as_deref(), compact);
        }
        Some(Commands::DocsMcp {
            source,
            version,
            sha,
        }) => {
            docs_mcp::run(source, version, sha).await;
        }
        Some(Commands::Mcp {
            json,
            bin,
            no_openapi,
            read_only,
            allow,
            http,
            token,
            allow_remote,
            no_auth,
        }) => {
            require_rume_project();
            mcp::run(
                json,
                bin.as_deref(),
                !no_openapi,
                read_only,
                &allow,
                http,
                token,
                allow_remote,
                no_auth,
            )
            .await;
        }
        Some(Commands::AiRules { format, out }) => {
            require_rume_project();
            ai::run_rules(format, out);
        }
        Some(Commands::AiContext { json }) => {
            require_rume_project();
            ai::run_context(json);
        }
        Some(Commands::AiPrompt {
            request,
            format,
            include,
        }) => {
            require_rume_project();
            ai::run_prompt(&request, format, &include);
        }
        Some(Commands::Codegen { dry_run }) => {
            require_rume_project();
            codegen::run(dry_run);
        }
        Some(Commands::Generate { kind, name }) => {
            require_rume_project();
            generate::run(kind.as_deref(), name.as_deref());
        }
        Some(Commands::MakeMigration { name }) => {
            require_rume_project();
            db::make_migration(name);
        }
        Some(Commands::Db { command }) => {
            require_rume_project();
            db::run(command).await;
        }
        Some(Commands::DbStatus) => {
            require_rume_project();
            db::run(crate::cli::DbCommands::Status).await;
        }
        Some(Commands::DbMigrate) => {
            require_rume_project();
            db::run(crate::cli::DbCommands::Migrate).await;
        }
        Some(Commands::DbRollback) => {
            require_rume_project();
            db::run(crate::cli::DbCommands::Rollback).await;
        }
        Some(Commands::DbSeed { path, only }) => {
            require_rume_project();
            db::run(crate::cli::DbCommands::Seed { path, only }).await;
        }
        Some(Commands::SqlCheck {
            path,
            migrations,
            dialect,
            db,
            production,
            strict,
            format,
            json,
        }) => {
            require_rume_project();
            let path = path.unwrap_or_else(|| {
                if migrations {
                    "migrations".to_string()
                } else {
                    "sql".to_string()
                }
            });
            sql_check::run(
                &path,
                &format,
                json,
                dialect.as_deref(),
                db,
                production,
                strict,
            )
            .await;
        }
        Some(Commands::Task { command }) => {
            require_rume_project();
            task::run(command);
        }
        Some(Commands::Workflow { command }) => {
            require_rume_project();
            workflow::run(command).await;
        }
        Some(Commands::Openapi { command }) => {
            openapi::run(command);
        }
        Some(Commands::Dev {
            bin,
            watch,
            no_migrate,
            debounce_ms,
            role,
            infra,
            keep,
            fresh,
            stale_after,
            no_ui,
            ui_addr,
            app_addr,
        }) => {
            require_rume_project();
            dev::run(
                bin,
                watch,
                no_migrate,
                debounce_ms,
                role,
                infra,
                keep,
                fresh,
                stale_after,
                no_ui,
                ui_addr,
                app_addr,
            )
            .await;
        }
        Some(Commands::Completions { shell }) => {
            use clap::CommandFactory;
            use clap_complete::generate;
            let mut cmd = Cli::command();
            generate(shell, &mut cmd, "rume", &mut std::io::stdout());
        }
        None => {
            println!("Rume CLI. Run `rume --help` for usage.");
        }
    }
}
