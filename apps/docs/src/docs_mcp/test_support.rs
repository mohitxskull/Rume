//! Shared test fixtures for the docs/source index.

use std::fs;
use std::path::Path;

use tempfile::TempDir;

use crate::docs_mcp::index::{DocsIndex, VersionSource};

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

/// Two version directories with distinct docs, source files, and crate maps.
pub fn version_fixture() -> (TempDir, DocsIndex) {
    let dir = tempfile::tempdir().expect("temp dir");
    let root = dir.path();
    let old = root.join("0.1");
    let new = root.join("0.2");

    write(
        &old,
        "Cargo.toml",
        "[workspace]\nmembers = [\"crates/alpha\"]\n",
    );
    write(
        &old,
        "crates/alpha/Cargo.toml",
        "[package]\nname = \"rume-alpha\"\nversion = \"0.1.0\"\ndescription = \"Alpha crate for docs tests.\"\n",
    );
    write(
        &old,
        "crates/alpha/src/lib.rs",
        "//! Alpha crate.\n\npub fn alpha_handler() -> &'static str {\n    \"alpha\"\n}\n",
    );
    write(
        &old,
        "docs/guides/routing.md",
        "---\ntitle: Routing\ndescription: Routes and handlers.\ntags: [routing]\nversion: 0.1\nsummary: Routing in 0.1.\n---\n\n# Routing\n\nIntro to routing in 0.1.\n\n## RouteSpec\n\nRouteSpec records metadata in 0.1.\n",
    );
    write(&old, "AGENTS.md", "old agent notes\n");
    write(&old, ".env", "OLD_SECRET=1\n");
    write(&old, "plans/secret.md", "# Old plan\n");

    write(
        &new,
        "Cargo.toml",
        "[workspace]\nmembers = [\"crates/beta\"]\n",
    );
    write(
        &new,
        "crates/beta/Cargo.toml",
        "[package]\nname = \"rume-beta\"\nversion = \"0.2.0\"\ndescription = \"Beta crate for docs tests.\"\n",
    );
    write(
        &new,
        "crates/beta/src/lib.rs",
        "//! Beta crate.\n\npub fn beta_handler() -> &'static str {\n    \"beta\"\n}\n",
    );
    write(
        &new,
        "docs/guides/routing.md",
        "---\ntitle: Routing\ndescription: Routes and handlers.\ntags: [routing]\nversion: 0.2\nsummary: Routing in 0.2.\n---\n\n# Routing\n\nIntro to routing in 0.2.\n\n## RouteSpec\n\nRouteSpec records metadata in 0.2.\n",
    );
    write(&new, "AGENTS.md", "new agent notes\n");
    write(&new, ".env", "NEW_SECRET=1\n");
    write(
        &new,
        "target/secret.rs",
        "pub const SECRET: &str = \"target\";\n",
    );

    let mut index = DocsIndex::from_versions(
        vec![
            VersionSource::new("0.1", old),
            VersionSource::new("0.2", new),
        ],
        "0.2",
    )
    .expect("version fixture index");
    index.set_sha("test-sha");
    (dir, index)
}
