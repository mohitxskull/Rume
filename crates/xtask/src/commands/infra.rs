//! `cargo xtask infra` - manage the container-backed test stack.

use std::process::Command;

use clap::ValueEnum;

/// Compose file for the local test services, relative to the workspace root.
pub const COMPOSE_FILE: &str = "docker/compose.test.yml";

/// The `TEST_*` variables the stack provides for local runs.
pub const SERVICE_ENV: &[(&str, &str)] = &[
    (
        "TEST_POSTGRES_URL",
        "postgres://postgres:postgres@localhost:5432/workbench",
    ),
    ("TEST_MYSQL_URL", "mysql://root@localhost:3306/workbench"),
    ("TEST_REDIS_URL", "redis://localhost:6379"),
    ("TEST_NATS_URL", "nats://localhost:4222"),
    ("TEST_RABBITMQ_URL", "amqp://guest:guest@localhost:5672"),
    ("TEST_S3_ENDPOINT", "http://localhost:9000"),
    ("TEST_S3_ACCESS_KEY", "minioadmin"),
    ("TEST_S3_SECRET_KEY", "minioadmin"),
    ("TEST_S3_BUCKET", "rume-test"),
    ("TEST_SMTP_ADDR", "localhost:1025"),
    ("TEST_MAILPIT_API_URL", "http://localhost:8025"),
    ("TEST_MARIADB_URL", "mysql://root@localhost:3307/workbench"),
    (
        "TEST_REDIS_CLUSTER_URLS",
        "redis://localhost:7000,redis://localhost:7001,redis://localhost:7002",
    ),
];

/// Shell syntax used by `cargo xtask infra env`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, ValueEnum)]
pub enum Shell {
    /// PowerShell (`$env:NAME="value"`).
    #[value(name = "powershell")]
    PowerShell,
    /// POSIX shell (`export NAME="value"`).
    #[value(name = "bash")]
    Bash,
}

/// Action requested on the test stack.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum InfraAction {
    /// Start the stack and wait for health checks.
    Up,
    /// Stop the stack and remove its volumes.
    Down,
    /// Report service status; fails when a service is not running/healthy.
    Status,
    /// Print the `TEST_*` environment variables.
    Env(Shell),
}

fn compose(args: &[&str]) -> Result<(), Box<dyn std::error::Error>> {
    let status = Command::new("docker")
        .arg("compose")
        .arg("-f")
        .arg(COMPOSE_FILE)
        .args(args)
        .status()?;
    if !status.success() {
        return Err(format!("`docker compose {} ` failed ({status})", args.join(" ")).into());
    }
    Ok(())
}

/// Runs one `infra` action against the compose stack.
pub fn run_infra(action: InfraAction) -> Result<(), Box<dyn std::error::Error>> {
    match action {
        InfraAction::Up => compose(&["up", "-d", "--wait"]),
        InfraAction::Down => compose(&["down", "--volumes", "--remove-orphans"]),
        InfraAction::Status => {
            let output = Command::new("docker")
                .args(["compose", "-f", COMPOSE_FILE, "ps", "--format", "json"])
                .output()?;
            if !output.status.success() {
                return Err("`docker compose ps` failed (is Docker running?)".into());
            }
            let raw = String::from_utf8_lossy(&output.stdout);
            let problems = unhealthy_services(&raw);
            if problems.is_empty() {
                println!("\x1b[32m✓ infra: every service is running and healthy\x1b[0m");
                Ok(())
            } else {
                for problem in &problems {
                    eprintln!("\x1b[31m✗ {problem}\x1b[0m");
                }
                Err(format!("{} unhealthy service(s)", problems.len()).into())
            }
        }
        InfraAction::Env(shell) => {
            print!("{}", render_env(shell));
            Ok(())
        }
    }
}

/// Renders the `TEST_*` variables for `shell`.
pub fn render_env(shell: Shell) -> String {
    let mut out = String::new();
    for (name, value) in SERVICE_ENV {
        match shell {
            Shell::PowerShell => out.push_str(&format!("$env:{name}=\"{value}\"\n")),
            Shell::Bash => out.push_str(&format!("export {name}=\"{value}\"\n")),
        }
    }
    out
}

/// Parses `docker compose ps --format json` (an array or one object per line)
/// and returns a description of every service that is not running and healthy.
pub fn unhealthy_services(raw: &str) -> Vec<String> {
    let entries: Vec<serde_json::Value> =
        match serde_json::from_str::<serde_json::Value>(raw.trim()) {
            Ok(serde_json::Value::Array(items)) => items,
            _ => raw
                .lines()
                .filter(|line| !line.trim().is_empty())
                .filter_map(|line| serde_json::from_str(line).ok())
                .collect(),
        };

    let mut problems = Vec::new();
    for entry in entries {
        let name = entry
            .get("Service")
            .and_then(serde_json::Value::as_str)
            .unwrap_or("<unknown>");
        let state = entry
            .get("State")
            .and_then(serde_json::Value::as_str)
            .unwrap_or("");
        let health = entry
            .get("Health")
            .and_then(serde_json::Value::as_str)
            .unwrap_or("");
        if state != "running" || (!health.is_empty() && health != "healthy") {
            problems.push(format!("{name}: state={state:?} health={health:?}"));
        }
    }
    problems
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn env_renders_for_each_shell() {
        let powershell = render_env(Shell::PowerShell);
        assert!(powershell.contains("$env:TEST_POSTGRES_URL="));
        assert!(powershell.contains("postgres://postgres:postgres@localhost:5432/workbench"));

        let bash = render_env(Shell::Bash);
        assert!(bash.contains("export TEST_POSTGRES_URL="));
        assert_eq!(
            bash.lines().count(),
            SERVICE_ENV.len(),
            "every service variable is rendered once"
        );
    }

    #[test]
    fn status_parses_array_and_ndjson_and_flags_unhealthy() {
        let array = r#"[{"Service":"postgres","State":"running","Health":"healthy"},{"Service":"mysql","State":"exited","Health":""}]"#;
        assert_eq!(
            unhealthy_services(array),
            vec!["mysql: state=\"exited\" health=\"\"".to_string()]
        );

        // Older compose versions emit one JSON object per line.
        let ndjson = "{\"Service\":\"redis\",\"State\":\"running\",\"Health\":\"starting\"}\n{\"Service\":\"s3\",\"State\":\"running\",\"Health\":\"\"}";
        assert_eq!(
            unhealthy_services(ndjson),
            vec!["redis: state=\"running\" health=\"starting\"".to_string()]
        );
    }
}
