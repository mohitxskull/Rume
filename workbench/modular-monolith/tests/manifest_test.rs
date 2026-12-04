//! Golden manifest for the modular-monolith workbench.
//!
//! The manifest is the contract consumed by the dev dashboard, MCP servers, and
//! code generators. This test pins its structure so an accidental route, module,
//! or capability change is reviewed deliberately.
//!
//! Regenerate with:
//!
//! ```sh
//! UPDATE_GOLDEN=1 cargo test -j 2 -p workbench-modular-monolith --test manifest_test
//! ```

use std::path::PathBuf;
use std::sync::Arc;

use rume::events::EventBus;
use tokio::sync::RwLock;
use workbench_modular_monolith::build_modular_monolith_instrumented;

#[test]
fn manifest_matches_golden() {
    let builder = build_modular_monolith_instrumented(
        Arc::new(EventBus::new()),
        Arc::new(RwLock::new(Vec::new())),
        None,
    );

    let mut manifest = builder.build_manifest().expect("manifest builds");

    // Why: the golden describes application structure, not the directory the
    // test binary happened to run from. Normalize invocation-dependent fields.
    manifest.project.name = "modular-monolith".to_string();
    manifest.project.root = ".".to_string();
    // Why: dialect and env-sourced config entries depend on the runner's
    // environment (CI exports DATABASE_URL/REDIS_URL). The golden pins
    // application structure, not the environment.
    manifest.project.dialect = None;
    manifest.config.clear();

    let actual = manifest.to_json_pretty().expect("manifest serializes");
    let golden = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("tests")
        .join("fixtures")
        .join("manifest.golden.json");

    if std::env::var_os("UPDATE_GOLDEN").is_some() {
        std::fs::create_dir_all(golden.parent().expect("fixtures dir"))
            .expect("create fixtures directory");
        std::fs::write(&golden, &actual).expect("write golden manifest");
    }

    let expected = std::fs::read_to_string(&golden).unwrap_or_else(|err| {
        panic!(
            "failed to read {}: {err}\nrun with UPDATE_GOLDEN=1 to create it",
            golden.display()
        )
    });

    assert_eq!(
        actual, expected,
        "manifest changed; review the diff and rerun with UPDATE_GOLDEN=1"
    );
}
