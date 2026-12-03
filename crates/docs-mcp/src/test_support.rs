//! Shared test fixtures for the docs/source index.

use std::fs;
use std::path::Path;

use tempfile::TempDir;

use crate::index::DocsIndex;

pub fn write(root: &Path, path: &str, contents: &str) {
    let full = root.join(path);
    if let Some(parent) = full.parent() {
        fs::create_dir_all(parent).expect("create fixture directory");
    }
    fs::write(full, contents).expect("write fixture file");
}

pub fn fixture() -> (TempDir, DocsIndex) {
    let dir = tempfile::tempdir().expect("temp dir");
    let root = dir.path();

    write(
        root,
        "Cargo.toml",
        r#"[workspace]
members = ["crates/alpha"]

[workspace.package]
version = "0.1.0"
"#,
    );
    write(
        root,
        "crates/alpha/Cargo.toml",
        r#"[package]
name = "rume-alpha"
version = "0.1.0"
description = "Alpha crate for docs tests."

[dependencies]
serde = "1"
"#,
    );
    write(
        root,
        "crates/alpha/src/lib.rs",
        "//! Alpha crate.\n\npub fn alpha_handler() -> &'static str {\n    \"alpha\"\n}\n",
    );
    write(
        root,
        "docs/index.md",
        "---\ntitle: Home\ndescription: Landing page.\ntags: [overview]\nversion: 0.1\nsummary: Home page summary.\n---\n\n# Home\n\nWelcome to the docs.\n",
    );
    write(
        root,
        "docs/guides/routing.md",
        "---\ntitle: Routing\ndescription: Routes and handlers.\ntags: [routing, handlers]\ncrate: rume-http\ncapability: routing\nversion: 0.1\nsummary: How routing works in Rume.\n---\n\n# Routing\n\nIntro to routing.\n\n## Direct handlers\n\nUse `get` and `post` for direct handlers.\n\n### Nested details\n\nNested handler details.\n\n## RouteSpec\n\nRouteSpec records metadata for OpenAPI.\n",
    );

    // Files that must never be indexed or readable.
    write(
        root,
        "AGENTS.md",
        "# Local agent notes\nSECRET_AGENT_TOKEN\n",
    );
    write(root, "crates/alpha/AGENTS.md", "# Crate agent notes\n");
    write(root, ".env", "API_KEY=super-secret\n");
    write(root, "crates/alpha/.env", "ALPHA_SECRET=1\n");
    write(
        root,
        "target/secret.rs",
        "pub const SECRET: &str = \"target\";\n",
    );
    write(root, "plans/secret.md", "# Secret plan\n");
    write(root, "prompts/secret.md", "# Secret prompt\n");
    write(root, ".agents/skill.md", "# Secret skill\n");

    let index = DocsIndex::build(root, "0.1.0", "test-sha").expect("fixture index");
    (dir, index)
}
