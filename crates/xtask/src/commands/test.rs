use crate::util::run;

/// Run workspace unit, integration, and (optionally) container tests.
pub fn run_test(containers: bool) -> Result<(), Box<dyn std::error::Error>> {
    // Why --all-features --all-targets: default features silently skip every
    // feature-gated test, and --lib skips the tests/ integration targets.
    run(
        "cargo",
        &["test", "--workspace", "--all-features", "--all-targets"],
    )?;
    run("cargo", &["test", "-p", "rume-cli"])?;
    run("cargo", &["test", "-p", "rume-macros"])?;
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
