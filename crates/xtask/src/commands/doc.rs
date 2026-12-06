use crate::util::{run, run_with_env};

/// Run workspace doc-tests and build rustdoc documentation.
///
/// `RUSTDOCFLAGS` is set for the doc build only, so a rustdoc warning fails the
/// task instead of being buried in the log.
pub fn run_doc() -> Result<(), Box<dyn std::error::Error>> {
    run("cargo", &["test", "--workspace", "--doc", "--all-features"])?;
    run_with_env(
        "cargo",
        &["doc", "--workspace", "--no-deps", "--all-features"],
        &[("RUSTDOCFLAGS", "-D warnings")],
    )?;
    Ok(())
}
