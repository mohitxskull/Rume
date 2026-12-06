use crate::util::{is_tool_available, run};

/// The Docker Compose qualification needs a release binary and a full stack;
/// the dedicated CI job owns it, so the generic sweep skips it.
const COMPOSE_TEST: &str = "test_compose_multi_instance_system_qualification";

/// Run workspace unit, integration, and (optionally) container tests.
///
/// Prefers `cargo nextest` when it is installed (process-per-test isolation and
/// better failure output), falling back to `cargo test` otherwise.
pub fn run_test(containers: bool) -> Result<(), Box<dyn std::error::Error>> {
    let nextest = is_tool_available("cargo-nextest");

    // Why --all-features --all-targets: default features silently skip every
    // feature-gated test, and --lib skips the tests/ integration targets.
    // Why exclude rume: its Docker-backed `containers` target must not run
    // unless requested, so the facade's targets are selected explicitly below.
    // Why skip only the Compose test: every other workbench test is a fast,
    // real check; the Compose qualification needs a release binary and stack.
    if nextest {
        let expression = format!("not test({COMPOSE_TEST})");
        run_suite(
            true,
            &[
                "--workspace",
                "--exclude",
                "rume",
                "--all-features",
                "--all-targets",
                "-E",
                &expression,
            ],
        )?;
    } else {
        run_suite(
            false,
            &[
                "--workspace",
                "--exclude",
                "rume",
                "--all-features",
                "--all-targets",
                "--skip",
                COMPOSE_TEST,
            ],
        )?;
    }
    run_suite(
        nextest,
        &[
            "-p",
            "rume",
            "--all-features",
            "--lib",
            "--bins",
            "--examples",
        ],
    )?;
    run_suite(
        nextest,
        &["-p", "rume", "--test", "integration", "--all-features"],
    )?;
    if containers {
        let mut args = vec!["-p", "rume", "--test", "containers", "--all-features"];
        // The containers suite reuses process-wide `OnceCell` containers, which
        // nextest's process-per-test model cannot share; its profile serializes.
        if nextest {
            args.extend(["--profile", "containers"]);
        }
        run_suite(nextest, &args)?;
    }
    Ok(())
}

fn run_suite(nextest: bool, args: &[&str]) -> Result<(), Box<dyn std::error::Error>> {
    let mut full = if nextest {
        vec!["nextest", "run"]
    } else {
        vec!["test"]
    };
    full.extend_from_slice(args);
    run("cargo", &full)
}
