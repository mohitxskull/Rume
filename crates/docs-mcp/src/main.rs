//! `rume-docs-mcp`: stdio MCP server for Rume docs and source.

use std::path::PathBuf;

use rume_docs_mcp::{DocsIndex, DocsMcpServer};

#[tokio::main]
async fn main() {
    let mut source = PathBuf::from(".");
    let mut version = std::env::var("RUME_DOCS_VERSION").ok();
    let mut sha = std::env::var("RUME_DOCS_SHA").ok();
    let mut json_output = false;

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

    let version = version.unwrap_or_else(|| env!("CARGO_PKG_VERSION").to_string());
    let sha = sha.unwrap_or_else(|| "unknown".to_string());
    let index = match DocsIndex::build(&source, version, sha) {
        Ok(index) => index,
        Err(error) => {
            eprintln!("error: {error}");
            std::process::exit(1);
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
        "rume-docs-mcp: read-only docs and source MCP server for Rume\n\n\
         Usage: rume-docs-mcp [--source <path>] [--version <version>] [--sha <sha>] [--json]\n\n\
         Options:\n\
           -s, --source <path>   Repository root to index (default: .)\n\
               --version <v>     Rume version to serve (default: RUME_DOCS_VERSION or the crate version)\n\
               --sha <sha>       Source identifier (default: RUME_DOCS_SHA or \"unknown\")\n\
               --json            Print the tool catalog and exit\n\
           -h, --help            Print this help"
    );
}
