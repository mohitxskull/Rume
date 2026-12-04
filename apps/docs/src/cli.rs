//! Command-line parsing for `rume-docs`.
//!
//! The docs site and the stdio MCP share one configuration; this module only
//! decides which transport runs and which flags override the environment.

use std::path::PathBuf;

/// How the docs binary was invoked.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Command {
    /// Serve the docs site and the HTTP MCP.
    Serve,
    /// Run the stdio MCP server.
    Mcp(McpOptions),
    /// Print usage.
    Help,
}

/// Options for `rume-docs mcp`.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct McpOptions {
    /// Repository root to index (overrides `DOCS_ROOT`).
    pub source: Option<PathBuf>,
    /// Default version label.
    pub version: Option<String>,
    /// Source identifier echoed in responses.
    pub sha: Option<String>,
    /// Top-level source paths the source tools may read.
    pub allow_sources: Vec<String>,
    /// Index documentation only.
    pub no_source: bool,
    /// Print the tool catalog and exit.
    pub json: bool,
}

/// Parses the arguments after the binary name.
///
/// # Errors
/// Returns a usage message for unknown commands or missing flag values.
pub fn parse<I>(args: I) -> Result<Command, String>
where
    I: IntoIterator<Item = String>,
{
    let mut args = args.into_iter();
    match args.next().as_deref() {
        None => Ok(Command::Serve),
        Some("mcp") => parse_mcp(args),
        Some("--help" | "-h") => Ok(Command::Help),
        Some(other) => Err(format!("unknown command '{other}' (try --help)")),
    }
}

fn parse_mcp<I>(args: I) -> Result<Command, String>
where
    I: IntoIterator<Item = String>,
{
    let args: Vec<String> = args.into_iter().collect();
    let mut options = McpOptions::default();
    let mut index = 0;
    while index < args.len() {
        match args[index].as_str() {
            "--source" | "-s" => {
                index += 1;
                let path = args
                    .get(index)
                    .ok_or_else(|| "--source needs a path".to_string())?;
                options.source = Some(PathBuf::from(path));
            }
            "--allow-source" => {
                index += 1;
                let path = args
                    .get(index)
                    .ok_or_else(|| "--allow-source needs a path".to_string())?;
                options.allow_sources.push(path.clone());
            }
            "--no-source" => options.no_source = true,
            "--version" => {
                index += 1;
                options.version = Some(
                    args.get(index)
                        .ok_or_else(|| "--version needs a value".to_string())?
                        .clone(),
                );
            }
            "--sha" => {
                index += 1;
                options.sha = Some(
                    args.get(index)
                        .ok_or_else(|| "--sha needs a value".to_string())?
                        .clone(),
                );
            }
            "--json" => options.json = true,
            "--help" | "-h" => return Ok(Command::Help),
            other => return Err(format!("unknown argument '{other}' (try --help)")),
        }
        index += 1;
    }
    Ok(Command::Mcp(options))
}

/// Prints usage for both transports.
pub fn print_help() {
    println!(
        "rume-docs: documentation site and docs MCP\n\n\
         Usage: rume-docs                              serve the docs site and HTTP MCP\n\
                rume-docs mcp [options]                run the stdio MCP server\n\n\
         mcp options:\n\
           -s, --source <path>   Repository root to index (default: DOCS_ROOT or .)\n\
               --version <v>     Default version (default: RUME_DOCS_VERSION, the first\n\
                                 RUME_DOCS_VERSIONS entry, or the crate version)\n\
               --sha <sha>       Source identifier (default: RUME_DOCS_SHA or \"unknown\")\n\
               --allow-source <path>\n\
                                 Top-level path the source tools may read (repeatable;\n\
                                 replaces the default allowlist)\n\
               --no-source       Index documentation only\n\
               --json            Print the tool catalog and exit\n\
           -h, --help            Print this help\n\n\
         Environment:\n\
           DOCS_ROOT             Repository root (default: discovered from docs/index.md)\n\
           DOCS_ADDR             HTTP bind address (default: 127.0.0.1:3000)\n\
           RUME_DOCS_VERSIONS    Comma-separated label or label=path list, e.g.\n\
                                 0.2=/srv/rume-0.2,0.1=/srv/rume-0.1\n\
           RUME_DOCS_VERSION     Default version label\n\
           RUME_DOCS_SHA         Source identifier for every version\n\
           RUME_DOCS_BASE_URL    Public origin for sitemap.xml and robots.txt"
    );
}

#[cfg(test)]
mod tests {
    use std::path::PathBuf;

    use super::{Command, McpOptions, parse};

    #[test]
    fn defaults_to_serving_the_site() {
        assert_eq!(parse(Vec::<String>::new()).expect("parse"), Command::Serve);
    }

    #[test]
    fn parses_mcp_flags() {
        let command = parse(
            [
                "mcp",
                "--source",
                "docs",
                "--version",
                "0.1",
                "--sha",
                "abc",
                "--no-source",
                "--json",
            ]
            .map(String::from),
        )
        .expect("parse");
        assert_eq!(
            command,
            Command::Mcp(McpOptions {
                source: Some(PathBuf::from("docs")),
                version: Some("0.1".to_string()),
                sha: Some("abc".to_string()),
                allow_sources: vec![],
                no_source: true,
                json: true,
            })
        );
    }

    #[test]
    fn rejects_unknown_commands_and_missing_values() {
        assert!(parse(["unknown"].map(String::from)).is_err());
        assert!(parse(["mcp", "--source"].map(String::from)).is_err());
        assert_eq!(
            parse(["--help"].map(String::from)).expect("help"),
            Command::Help
        );
    }
}
