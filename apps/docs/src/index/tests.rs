use super::*;
use crate::test_support::{fixture, version_fixture};

#[test]
fn sections_split_on_headings() {
    let (_dir, index) = fixture();
    let page = index
        .docs
        .iter()
        .find(|page| page.slug == "guides/routing")
        .expect("routing page");
    let headings: Vec<&str> = page
        .sections
        .iter()
        .map(|section| section.heading.as_str())
        .collect();
    assert_eq!(
        headings,
        ["Routing", "Direct handlers", "Nested details", "RouteSpec"]
    );
    assert_eq!(page.sections[1].anchor, "direct-handlers");
    assert_eq!(page.sections[1].level, 2);
    assert!(page.sections[1].start_line < page.sections[2].start_line);
    assert_eq!(page.sections[1].end_line + 1, page.sections[2].start_line);
}

#[test]
fn docs_only_index_skips_sources_but_keeps_search() {
    let (dir, _) = fixture();
    let index = DocsIndex::build_docs_only(dir.path(), "0.1.0", "sha").expect("docs index");
    assert!(!index.docs.is_empty());
    assert!(index.sources.is_empty());
    assert!(index.crates.is_empty());
    assert!(!index.search_docs("RouteSpec", 10).is_empty());
}

#[test]
fn index_config_customizes_the_source_allowlist() {
    let (dir, _) = fixture();
    let config = IndexConfig::default().source_allowlist(["crates"]);
    let index = DocsIndex::build_with_config(dir.path(), "0.1.0", "sha", &config).expect("index");
    assert!(!index.docs.is_empty());
    assert!(!index.sources.is_empty());
    assert!(
        index
            .sources
            .iter()
            .all(|source| source.path.starts_with("crates/")),
        "only the configured allowlist is read: {:?}",
        index
            .sources
            .iter()
            .map(|source| &source.path)
            .collect::<Vec<_>>()
    );
}

#[test]
fn frontmatter_is_indexed_leniently() {
    let (_dir, index) = fixture();
    let page = index
        .docs
        .iter()
        .find(|page| page.slug == "guides/routing")
        .expect("routing page");
    assert_eq!(page.frontmatter.tags, ["routing", "handlers"]);
    assert_eq!(page.frontmatter.crate_name.as_deref(), Some("rume-http"));
    assert_eq!(page.title, "Routing");
}

#[test]
fn search_ranks_heading_matches_first() {
    let (_dir, index) = fixture();
    let hits = index.search_docs("RouteSpec", 10);
    assert!(!hits.is_empty());
    assert_eq!(hits[0]["heading"], "RouteSpec");
    assert_eq!(hits[0]["path"], "docs/guides/routing.md");
    assert_eq!(hits[0]["location"], "docs/guides/routing.md#routespec");
    let scores: Vec<i64> = hits
        .iter()
        .map(|hit| hit["score"].as_i64().expect("score"))
        .collect();
    assert!(scores.windows(2).all(|pair| pair[0] >= pair[1]));

    // Deterministic: the same query yields the same order.
    let again = index.search_docs("RouteSpec", 10);
    assert_eq!(hits, again);
}

#[test]
fn read_doc_scopes_to_heading_subtree() {
    let (_dir, index) = fixture();
    let scoped = index
        .read_doc("docs/guides/routing.md", Some("Direct handlers"), 1)
        .expect("heading read");
    let content = scoped["content"].as_str().expect("content");
    assert!(content.starts_with("## Direct handlers"));
    assert!(content.contains("Nested handler details"));
    assert!(!content.contains("RouteSpec records"));
    assert_eq!(scoped["heading"], "Direct handlers");

    let whole = index
        .read_doc("guides/routing", None, 1)
        .expect("whole page");
    let content = whole["content"].as_str().expect("content");
    assert!(content.contains("Intro to routing."));
    assert!(!content.contains("title: Routing"));

    let missing = index.read_doc("guides/routing", Some("Nope"), 1);
    assert!(matches!(missing, Err(DocsError::NotFound(_))));
}

#[test]
fn read_doc_paginates_large_pages() {
    let dir = tempfile::tempdir().expect("temp dir");
    let root = dir.path();
    let mut markdown = String::from("---\ntitle: Huge\n---\n\n# Huge\n\n## Big section\n\n");
    for number in 0..4000 {
        markdown.push_str(&format!("line {number} with some repeated padding text\n"));
    }
    std::fs::create_dir_all(root.join("docs")).expect("docs dir");
    std::fs::write(root.join("docs/huge.md"), markdown).expect("write page");
    let index = DocsIndex::build(root, "0.1.0", "sha").expect("index");
    let first = index.read_doc("huge", None, 1).expect("page 1");
    assert_eq!(first["truncated"], true);
    assert!(first["pages"].as_u64().expect("pages") > 1);
    assert_eq!(first["page"], 1);
    assert_eq!(first["next_page"], 2);
    let second = index.read_doc("huge", None, 2).expect("page 2");
    assert_ne!(first["content"], second["content"]);
    let out_of_range = index.read_doc("huge", None, 9999);
    assert!(matches!(out_of_range, Err(DocsError::InvalidParams(_))));
}

#[test]
fn read_source_numbers_lines_and_bounds_ranges() {
    let (_dir, index) = fixture();
    let file = index
        .read_source("crates/alpha/src/lib.rs", Some(2), Some(4))
        .expect("source read");
    let content = file["content"].as_str().expect("content");
    assert!(content.starts_with("2: "));
    assert!(content.contains("3: "));
    assert_eq!(file["path"], "crates/alpha/src/lib.rs");
    assert_eq!(file["truncated"], false);

    let default_range = index
        .read_source("crates/alpha/src/lib.rs", None, None)
        .expect("default read");
    assert_eq!(default_range["start"], 1);
}

#[test]
fn read_source_truncates_large_ranges() {
    let dir = tempfile::tempdir().expect("temp dir");
    let root = dir.path();
    std::fs::create_dir_all(root.join("crates/big/src")).expect("dirs");
    let mut source = String::new();
    for number in 0..2000 {
        source.push_str(&format!(
            "pub const LINE_{number}: &str = \"{pad}\";\n",
            pad = "x".repeat(80)
        ));
    }
    std::fs::write(root.join("crates/big/src/lib.rs"), source).expect("write source");
    let index = DocsIndex::build(root, "0.1.0", "sha").expect("index");
    let read = index
        .read_source("crates/big/src/lib.rs", None, None)
        .expect("bounded read");
    assert_eq!(read["truncated"], true);
    assert!(read["content"].as_str().expect("content").len() <= MAX_CONTENT_BYTES);
    assert!(read["next_start"].as_u64().expect("next_start") > 1);
}

#[test]
fn lists_and_greps_are_filterable() {
    let (_dir, index) = fixture();
    let docs = index.list_docs(Some("guides")).expect("list docs");
    assert_eq!(docs["total"], 1);
    assert_eq!(docs["docs"][0]["slug"], "guides/routing");

    let sources = index
        .list_source(Some("crates/alpha"))
        .expect("list source");
    assert_eq!(sources["total"], 2);
    assert_eq!(sources["files"][0]["path"], "crates/alpha/Cargo.toml");
    assert_eq!(sources["files"][1]["path"], "crates/alpha/src/lib.rs");
    assert_eq!(sources["files"][1]["crate"], "rume-alpha");

    let grep = index.grep_docs("RouteSpec", &[], 1).expect("grep docs");
    assert_eq!(grep["returned"], 2);
    assert_eq!(grep["matches"][0]["heading"], "RouteSpec");
    assert!(
        !grep["matches"][0]["before"]
            .as_array()
            .expect("before")
            .is_empty()
    );

    let source_grep = index
        .grep_source("alpha_handler", &[], 0)
        .expect("grep source");
    assert_eq!(source_grep["returned"], 1);
    assert_eq!(source_grep["matches"][0]["path"], "crates/alpha/src/lib.rs");
}

#[test]
fn source_allowlist_rejects_denied_paths() {
    let (_dir, index) = fixture();
    for path in [
        "AGENTS.md",
        ".env",
        "target/secret.rs",
        "plans/secret.md",
        "prompts/secret.md",
        ".agents/skill.md",
        "crates/alpha/.env",
        "crates/../AGENTS.md",
        "crates\\..\\AGENTS.md",
    ] {
        let result = index.read_source(path, None, None);
        assert!(
            matches!(result, Err(DocsError::PathNotAllowed(_))),
            "{path} must be rejected, got {result:?}"
        );
    }
    for source in &index.sources {
        assert!(
            !source.path.contains("AGENTS.md")
                && !source.path.contains(".env")
                && !source.path.starts_with("target/")
                && !source.path.starts_with("plans/")
                && !source.path.starts_with("prompts/")
                && !source.path.starts_with(".agents/"),
            "denied file indexed: {}",
            source.path
        );
    }
}

#[test]
fn absolute_paths_outside_root_are_rejected() {
    let (_dir, index) = fixture();
    let result = index.read_source("/etc/passwd", None, None);
    assert!(matches!(result, Err(DocsError::PathNotAllowed(_))));
}

#[test]
fn crate_map_lists_workspace_dag() {
    let (_dir, index) = fixture();
    let map = index.crate_map();
    assert_eq!(map["count"], 1);
    assert_eq!(map["crates"][0]["name"], "rume-alpha");
    assert_eq!(map["crates"][0]["path"], "crates/alpha");
    assert_eq!(
        map["crates"][0]["description"],
        "Alpha crate for docs tests."
    );
}

#[test]
fn explain_error_searches_docs_and_source() {
    let (_dir, index) = fixture();
    let explanation = index
        .explain_error("error[E0277]: the trait bound `X: Y` is not satisfied")
        .expect("explain");
    assert_eq!(explanation["error_code"], "E0277");
    assert!(!explanation["hints"].as_array().expect("hints").is_empty());
}

#[test]
fn from_versions_rejects_duplicate_labels_and_unknown_defaults() {
    let dir = tempfile::tempdir().expect("temp dir");
    let root = dir.path();
    let duplicate = DocsIndex::from_versions(
        vec![
            VersionSource::new("0.1", root),
            VersionSource::new("0.1", root),
        ],
        "0.1",
    );
    assert!(matches!(duplicate, Err(DocsError::InvalidParams(_))));

    let unknown = DocsIndex::from_versions(vec![VersionSource::new("0.1", root)], "9.9");
    assert!(matches!(unknown, Err(DocsError::VersionUnavailable { .. })));

    let empty = DocsIndex::from_versions(Vec::new(), "0.1");
    assert!(matches!(empty, Err(DocsError::InvalidParams(_))));
}

#[test]
fn versions_index_distinct_docs_and_sources() {
    let (_dir, index) = version_fixture();
    assert_eq!(index.default_version(), "0.2");
    assert_eq!(index.available_versions(), ["0.1", "0.2"]);

    let old = index.resolve(Some("0.1")).expect("0.1 index");
    let new = index.resolve(Some("0.2")).expect("0.2 index");
    let old_docs = old.docs[0].lines.join("\n");
    let new_docs = new.docs[0].lines.join("\n");
    assert!(old_docs.contains("in 0.1"));
    assert!(!old_docs.contains("in 0.2"));
    assert!(new_docs.contains("in 0.2"));
    assert!(!new_docs.contains("in 0.1"));

    assert!(
        old.sources
            .iter()
            .any(|file| file.path == "crates/alpha/src/lib.rs")
    );
    assert!(
        !old.sources
            .iter()
            .any(|file| file.path.starts_with("crates/beta"))
    );
    assert!(
        new.sources
            .iter()
            .any(|file| file.path == "crates/beta/src/lib.rs")
    );
    assert!(
        !new.sources
            .iter()
            .any(|file| file.path.starts_with("crates/alpha"))
    );
}

#[test]
fn search_and_read_resolve_the_requested_version() {
    let (_dir, index) = version_fixture();

    let old = index.resolve(Some("0.1")).expect("0.1 index");
    let old_hits = old.search_docs("RouteSpec", 10);
    assert!(!old_hits.is_empty());
    assert!(old_hits[0]["snippet"].as_str().unwrap().contains("0.1"));
    let old_read = old.read_doc("guides/routing", None, 1).expect("0.1 read");
    assert_eq!(old_read["version"], "0.1");
    assert_eq!(old_read["sha"], "test-sha");
    assert!(old_read["content"].as_str().unwrap().contains("in 0.1"));

    let new = index.resolve(Some("0.2")).expect("0.2 index");
    let new_hits = new.search_docs("RouteSpec", 10);
    assert!(!new_hits.is_empty());
    assert!(new_hits[0]["snippet"].as_str().unwrap().contains("0.2"));
    let new_read = new.read_doc("guides/routing", None, 1).expect("0.2 read");
    assert_eq!(new_read["version"], "0.2");
    assert!(new_read["content"].as_str().unwrap().contains("in 0.2"));
}

#[test]
fn omitted_version_uses_the_default() {
    let (_dir, index) = version_fixture();
    let default = index.resolve(None).expect("default index");
    assert_eq!(default.version, "0.2");
    assert_eq!(default.sha, "test-sha");
    let read = default.read_doc("guides/routing", None, 1).expect("read");
    assert!(read["content"].as_str().unwrap().contains("in 0.2"));
}

#[test]
fn unknown_version_lists_every_available_version() {
    let (_dir, index) = version_fixture();
    let error = index.resolve(Some("9.9")).expect_err("unknown version");
    match error {
        DocsError::VersionUnavailable {
            requested,
            available,
        } => {
            assert_eq!(requested, "9.9");
            assert_eq!(available, ["0.1", "0.2"]);
        }
        other => panic!("expected VersionUnavailable, got {other:?}"),
    }
}

#[test]
fn grep_and_crate_map_are_version_scoped() {
    let (_dir, index) = version_fixture();
    let old = index.resolve(Some("0.1")).expect("0.1 index");
    let new = index.resolve(Some("0.2")).expect("0.2 index");

    let old_grep = old.grep_source("alpha_handler", &[], 0).expect("old grep");
    assert_eq!(old_grep["returned"], 1);
    assert_eq!(old_grep["matches"][0]["path"], "crates/alpha/src/lib.rs");
    let new_grep = new.grep_source("alpha_handler", &[], 0).expect("new grep");
    assert_eq!(new_grep["returned"], 0);

    let old_map = old.crate_map();
    assert_eq!(old_map["crates"][0]["name"], "rume-alpha");
    let new_map = new.crate_map();
    assert_eq!(new_map["crates"][0]["name"], "rume-beta");
}

#[test]
fn allowlist_and_paths_are_enforced_per_version_root() {
    let (_dir, index) = version_fixture();
    let old = index.resolve(Some("0.1")).expect("0.1 index");
    let new = index.resolve(Some("0.2")).expect("0.2 index");

    for (version, path) in [
        (old, "AGENTS.md"),
        (old, ".env"),
        (old, "plans/secret.md"),
        (new, "AGENTS.md"),
        (new, ".env"),
        (new, "target/secret.rs"),
    ] {
        let result = version.read_source(path, None, None);
        assert!(
            matches!(result, Err(DocsError::PathNotAllowed(_))),
            "{path} must be rejected in {}",
            version.version
        );
    }

    // A file that exists in 0.1 is not visible through 0.2.
    let cross = new.read_source("crates/alpha/src/lib.rs", None, None);
    assert!(matches!(cross, Err(DocsError::NotFound(_))));

    // An absolute path into 0.1 cannot escape into the 0.2 root.
    let old_file = old.root.join("crates/alpha/src/lib.rs");
    let escape = new.read_source(old_file.to_str().expect("path"), None, None);
    assert!(matches!(escape, Err(DocsError::PathNotAllowed(_))));
}

#[test]
fn truncation_applies_within_a_version() {
    let dir = tempfile::tempdir().expect("temp dir");
    let root = dir.path();
    let old = root.join("0.1");
    std::fs::create_dir_all(old.join("crates/big/src")).expect("dirs");
    let mut source = String::new();
    for number in 0..2000 {
        source.push_str(&format!(
            "pub const LINE_{number}: &str = \"{pad}\";\n",
            pad = "x".repeat(80)
        ));
    }
    std::fs::write(old.join("crates/big/src/lib.rs"), source).expect("write source");
    let new = root.join("0.2");
    std::fs::create_dir_all(new.join("docs")).expect("dirs");
    std::fs::write(new.join("docs/index.md"), "# Small\n").expect("write docs");

    let index = DocsIndex::from_versions(
        vec![
            VersionSource::new("0.1", old),
            VersionSource::new("0.2", new),
        ],
        "0.2",
    )
    .expect("versioned index");

    let read = index
        .resolve(Some("0.1"))
        .expect("0.1 index")
        .read_source("crates/big/src/lib.rs", None, None)
        .expect("bounded read");
    assert_eq!(read["truncated"], true);
    assert!(read["content"].as_str().expect("content").len() <= MAX_CONTENT_BYTES);
    assert!(read["next_start"].as_u64().expect("next_start") > 1);

    // The same path is absent from the other version.
    let other = index.resolve(Some("0.2")).expect("0.2 index").read_source(
        "crates/big/src/lib.rs",
        None,
        None,
    );
    assert!(matches!(other, Err(DocsError::NotFound(_))));
}
