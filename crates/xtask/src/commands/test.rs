use crate::util::run;

/// Run workspace unit, integration, and (optionally) container tests.
pub fn run_test(containers: bool) -> Result<(), Box<dyn std::error::Error>> {
    // Why --all-features --all-targets: default features silently skip every
    // feature-gated test, and --lib skips the tests/ integration targets.
    // Why exclude rume: its Docker-backed `containers` target must not run
    // unless requested, so the facade's targets are selected explicitly below.
    // Why exclude workbench: its Compose system test needs a release binary and
    // a full stack; that qualification is owned by the dedicated CI job.
    run(
        "cargo",
        &[
            "test",
            "--workspace",
            "--exclude",
            "rume",
            "--exclude",
            "workbench",
            "--all-features",
            "--all-targets",
        ],
    )?;
    run(
        "cargo",
        &[
            "test",
            "-p",
            "rume",
            "--all-features",
            "--lib",
            "--bins",
            "--examples",
        ],
    )?;
    run(
        "cargo",
        &[
            "test",
            "-p",
            "rume",
            "--test",
            "integration",
            "--all-features",
        ],
    )?;
    if containers {
        run(
            "cargo",
            &[
                "test",
                "-p",
                "rume",
                "--test",
                "containers",
                "--all-features",
            ],
        )?;
    }
    Ok(())
}
