#![forbid(unsafe_code)]

mod cli;
mod commands;
mod prompts;
mod ui;

use crate::cli::{Cli, normalize_db_shortcuts};
use clap::Parser;

#[tokio::main]
async fn main() {
    let args = normalize_db_shortcuts(std::env::args());
    let cli = Cli::parse_from(args);
    commands::run(cli).await;
}
