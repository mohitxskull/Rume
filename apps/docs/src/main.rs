//! `rume-docs`: serve the Rume documentation site.

#![forbid(unsafe_code)]

use std::path::PathBuf;

use rume::Rume;
use rume_docs_site::DocsSite;

#[tokio::main]
async fn main() -> Result<(), Box<dyn std::error::Error + Send + Sync>> {
    let mut args = std::env::args().skip(1);
    if args.next().as_deref() == Some("mcp") {
        rume_docs_site::run_mcp(args.collect()).await;
        return Ok(());
    }
    let root = std::env::var_os("DOCS_ROOT")
        .map(PathBuf::from)
        .unwrap_or_else(find_docs_root);
    let version = std::env::var("RUME_DOCS_VERSION")
        .unwrap_or_else(|_| env!("CARGO_PKG_VERSION").to_string());
    let sha = std::env::var("RUME_DOCS_SHA").unwrap_or_else(|_| "unknown".to_string());
    let addr = std::env::var("DOCS_ADDR").unwrap_or_else(|_| "127.0.0.1:3000".to_string());
    let versions = std::env::var("RUME_DOCS_VERSIONS").ok();
    let base_url = std::env::var("RUME_DOCS_BASE_URL").ok();

    let site = DocsSite::load(&root, version, sha)?
        .with_versions_env(versions.as_deref())
        .with_base_url(
            base_url
                .as_deref()
                .unwrap_or(rume_docs_site::DEFAULT_BASE_URL),
        );
    rume_docs_site::mount(Rume::new(), site)
        .bind(addr)
        .run()
        .await?;
    Ok(())
}

/// Finds the repository root by walking up until `docs/index.md` exists.
fn find_docs_root() -> PathBuf {
    let mut directory = std::env::current_dir().unwrap_or_else(|_| PathBuf::from("."));
    loop {
        if directory.join("docs").join("index.md").is_file() {
            return directory;
        }
        if !directory.pop() {
            return PathBuf::from(".");
        }
    }
}
