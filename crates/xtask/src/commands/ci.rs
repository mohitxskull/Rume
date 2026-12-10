use crate::commands::{
    audit::run_audit, doc::run_doc, features::run_features, lint::run_lint, quick::run_quick,
    test::run_test,
};
use crate::util::run;

/// Run the full pre-commit / CI verification pipeline for Rume.
pub fn run_ci(strict: bool, containers: bool) -> Result<(), Box<dyn std::error::Error>> {
    run_quick()?;
    run_doc()?;
    run_audit(strict)?;
    run_lint()?;
    run_features()?;
    // The excluded sub-workspaces have their own lockfiles and are not covered
    // by the workspace-wide check.
    run("cargo", &["check", "--manifest-path", "fuzz/Cargo.toml"])?;
    run(
        "cargo",
        &["check", "--manifest-path", "benchmarks/load/Cargo.toml"],
    )?;
    run_test(containers)?;
    println!("\x1b[32m✓ All Rume CI checks passed\x1b[0m");
    Ok(())
}
