//! `rume-docs`: serve the documentation site or the stdio docs MCP.

#![forbid(unsafe_code)]

use rume::Rume;
use rume_docs_site::{Command, DocsConfig, DocsSite, IndexConfig, parse_args, print_help};

#[tokio::main]
async fn main() -> Result<(), Box<dyn std::error::Error + Send + Sync>> {
    let command = match parse_args(std::env::args().skip(1)) {
        Ok(command) => command,
        Err(error) => {
            eprintln!("error: {error}");
            std::process::exit(2);
        }
    };

    let mut config = DocsConfig::from_env();
    match command {
        Command::Help => print_help(),
        Command::Serve => {
            let site = DocsSite::from_config(&config)?;
            rume_docs_site::mount(Rume::new(), site)
                .bind(config.addr)
                .run()
                .await?;
        }
        Command::Mcp(options) => {
            config.index = IndexConfig::default();
            config.apply_mcp_options(&options);
            let site = DocsSite::from_config(&config)?;
            if options.json {
                println!("{}", serde_json::to_string_pretty(&site.mcp().tools())?);
            } else {
                site.serve_stdio().await;
            }
        }
    }
    Ok(())
}
