//! `rume-docs-mcp`: stdio MCP server for Rume docs and source.

use std::path::PathBuf;

use rume_docs_mcp::{DocsIndex, DocsMcpServer, IndexConfig, VersionSource};

#[tokio::main]
async fn main() {
    let mut source = PathBuf::from(".");
    let mut version = std::env::var("RUME_DOCS_VERSION").ok();
    let mut sha = std::env::var("RUME_DOCS_SHA").ok();
    let versions_env = std::env::var("RUME_DOCS_VERSIONS").ok();
    let mut json_output = false;
    let mut no_source = false;
    let mut allow_sources: Vec<String> = Vec::new();

    let args: Vec<String> = std::env::args().skip(1).collect();
    let mut index = 0;
    while index < args.len() {
        match args[index].as_str() {
            "--source" | "-s" => {
                index += 1;
                match args.get(index) {
                    Some(path) => source = PathBuf::from(path),
                    None => {
                        eprintln!("error: --source needs a path");
                        std::process::exit(2);
                    }
                }
            }
            "--allow-source" => {
                index += 1;
                match args.get(index) {
                    Some(path) => allow_sources.push(path.clone()),
                    None => {
                        eprintln!("error: --allow-source needs a path");
                        std::process::exit(2);
                    }
                }
            }
            "--no-source" => no_source = true,
            "--version" => {
                index += 1;
                version = args.get(index).cloned();
            }
            "--sha" => {
                index += 1;
                sha = args.get(index).cloned();
            }
            "--json" => json_output = true,
            "--help" | "-h" => {
                print_help();
                return;
            }
            other => {
                eprintln!("error: unknown argument '{other}' (try --help)");
                std::process::exit(2);
            }
        }
        index += 1;
    }

    let mut config = if no_source {
        IndexConfig::docs_only()
    } else {
        IndexConfig::default()
    };
    if !allow_sources.is_empty() {
        config = config.source_allowlist(allow_sources);
    }

    let sha = sha.unwrap_or_else(|| "unknown".to_string());
    let index = match versions_env
        .as_deref()
        .map(str::trim)
        .filter(|raw| !raw.is_empty())
    {
        Some(raw) => match parse_version_sources(raw) {
            Ok(sources) => {
                let default = match version {
                    Some(version) => {
                        if !sources.iter().any(|source| source.label == version) {
                            eprintln!(
                                "error: version '{version}' is not listed in RUME_DOCS_VERSIONS (available: {})",
                                sources
                                    .iter()
                                    .map(|source| source.label.as_str())
                                    .collect::<Vec<_>>()
                                    .join(", ")
                            );
                            std::process::exit(2);
                        }
                        version
                    }
                    None => sources[0].label.clone(),
                };
                match DocsIndex::from_versions_with_config(sources, default, &config) {
                    Ok(mut index) => {
                        index.set_sha(sha);
                        index
                    }
                    Err(error) => {
                        eprintln!("error: {error}");
                        std::process::exit(1);
                    }
                }
            }
            Err(error) => {
                eprintln!("error: {error}");
                std::process::exit(2);
            }
        },
        None => {
            let version = version.unwrap_or_else(|| env!("CARGO_PKG_VERSION").to_string());
            match DocsIndex::build_with_config(&source, version, sha, &config) {
                Ok(index) => index,
                Err(error) => {
                    eprintln!("error: {error}");
                    std::process::exit(1);
                }
            }
        }
    };
    let server = DocsMcpServer::new(index);

    if json_output {
        match serde_json::to_string_pretty(&server.tools()) {
            Ok(rendered) => println!("{rendered}"),
            Err(error) => eprintln!("error: failed to render the tool catalog: {error}"),
        }
        return;
    }

    rume_docs_mcp::run_stdio(&server).await;
}

fn print_help() {
    println!(
        "rume-docs-mcp: read-only docs and source MCP server\n\n\
         Usage: rume-docs-mcp [--source <path>] [--version <version>] [--sha <sha>]\n\
                              [--allow-source <path>]... [--no-source] [--json]\n\n\
         Options:\n\
           -s, --source <path>   Repository root for the single-version index (default: .)\n\
               --version <v>     Default version (default: RUME_DOCS_VERSION, the first\n\
                                 RUME_DOCS_VERSIONS entry, or the crate version)\n\
               --sha <sha>       Source identifier applied to every version (default: RUME_DOCS_SHA or \"unknown\")\n\
               --allow-source <path>\n\
                                 Top-level path the source tools may read (repeatable;\n\
                                 replaces the default allowlist)\n\
               --no-source       Index documentation only\n\
               --json            Print the tool catalog and exit\n\
           -h, --help            Print this help\n\n\
         Environment:\n\
           RUME_DOCS_VERSIONS    Comma-separated label=path list, e.g.\n\
                                 0.2=/srv/rume-0.2,0.1=/srv/rume-0.1\n\
                                 When set, each path is indexed as its own version and\n\
                                 --source is ignored. Paths are used as given.\n\
           RUME_DOCS_VERSION     Default version label\n\
           RUME_DOCS_SHA         Source identifier for every version"
    );
}

fn parse_version_sources(raw: &str) -> Result<Vec<VersionSource>, String> {
    let mut sources: Vec<VersionSource> = Vec::new();
    for entry in raw.split(',') {
        let entry = entry.trim();
        if entry.is_empty() {
            continue;
        }
        let Some((label, path)) = entry.split_once('=') else {
            return Err(format!(
                "version entry '{entry}' must use the 'label=path' form"
            ));
        };
        let label = label.trim();
        let path = path.trim();
        if label.is_empty() {
            return Err(format!("version entry '{entry}' has an empty label"));
        }
        if path.is_empty() {
            return Err(format!("version entry '{entry}' has an empty path"));
        }
        if label
            .chars()
            .any(|character| character.is_control() || character.is_whitespace())
        {
            return Err(format!(
                "version label '{label}' contains whitespace or control characters"
            ));
        }
        if sources.iter().any(|source| source.label == label) {
            return Err(format!("duplicate version label '{label}'"));
        }
        sources.push(VersionSource::new(label, path));
    }
    if sources.is_empty() {
        return Err("RUME_DOCS_VERSIONS must list at least one 'label=path'".to_string());
    }
    Ok(sources)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_label_path_pairs_in_order() {
        let sources =
            parse_version_sources("0.2=/srv/rume-0.2, 0.1=/srv/rume-0.1").expect("versions");
        assert_eq!(
            sources
                .iter()
                .map(|source| source.label.as_str())
                .collect::<Vec<_>>(),
            ["0.2", "0.1"]
        );
        assert_eq!(sources[0].root, PathBuf::from("/srv/rume-0.2"));
        assert_eq!(sources[1].root, PathBuf::from("/srv/rume-0.1"));
    }

    #[test]
    fn keeps_equals_signs_inside_paths() {
        let sources = parse_version_sources("0.1=/tmp/rume=a").expect("versions");
        assert_eq!(sources[0].root, PathBuf::from("/tmp/rume=a"));
    }

    #[test]
    fn rejects_malformed_duplicate_and_empty_lists() {
        for raw in ["0.1", "=path", "0.1=", "0.1=a,0.1=b", " , ", "0. 1=a"] {
            assert!(
                parse_version_sources(raw).is_err(),
                "{raw} must be rejected"
            );
        }
    }
}
