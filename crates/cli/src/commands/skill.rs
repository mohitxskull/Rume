//! `rume skill install`: MCP client configuration for IDEs and agents.

use std::path::Path;

use crate::cli::{SkillCommands, SkillTarget};

/// Runs a `rume skill` subcommand.
pub fn run(command: SkillCommands) {
    match command {
        SkillCommands::Install { target, force } => install(target, force),
    }
}

/// Writes the selected MCP client configuration snippets.
fn install(target: SkillTarget, force: bool) {
    install_in(Path::new("."), target, force);
}

/// Writes the selected configurations under `root`.
fn install_in(root: &Path, target: SkillTarget, force: bool) {
    let targets = match target {
        SkillTarget::All => vec![SkillTarget::Claude, SkillTarget::Vscode, SkillTarget::Codex],
        single => vec![single],
    };

    for target in targets {
        let (path, contents) = match target {
            SkillTarget::Claude => (
                ".mcp.json",
                r#"{
  "mcpServers": {
    "rume": {
      "command": "rume",
      "args": ["mcp"]
    }
  }
}
"#,
            ),
            SkillTarget::Vscode => (
                ".vscode/mcp.json",
                r#"{
  "servers": {
    "rume": {
      "type": "stdio",
      "command": "rume",
      "args": ["mcp"]
    }
  }
}
"#,
            ),
            SkillTarget::Codex => (
                ".codex/config.toml",
                r#"[mcp_servers.rume]
command = "rume"
args = ["mcp"]
"#,
            ),
            SkillTarget::All => unreachable!("expanded above"),
        };

        let path = &root.join(path);
        if path.exists() && !force {
            eprintln!(
                "skip {}: already exists (pass --force to overwrite)",
                path.display()
            );
            continue;
        }
        if let Some(parent) = path
            .parent()
            .filter(|parent| !parent.as_os_str().is_empty())
            && let Err(err) = std::fs::create_dir_all(parent)
        {
            eprintln!("error: failed to create {}: {err}", parent.display());
            std::process::exit(1);
        }
        if let Err(err) = std::fs::write(path, contents) {
            eprintln!("error: failed to write {}: {err}", path.display());
            std::process::exit(1);
        }
        println!("wrote {}", path.display());
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn install_writes_every_target_and_refuses_to_clobber() {
        let dir = tempfile::TempDir::new().expect("temp dir");
        let root = dir.path();

        install_in(root, SkillTarget::All, false);
        for path in [".mcp.json", ".vscode/mcp.json", ".codex/config.toml"] {
            assert!(root.join(path).is_file(), "{path} should be written");
        }
        let before = std::fs::read_to_string(root.join(".mcp.json")).expect("read");
        install_in(root, SkillTarget::Claude, false);
        assert_eq!(
            std::fs::read_to_string(root.join(".mcp.json")).expect("read"),
            before
        );
        install_in(root, SkillTarget::Claude, true);
        assert!(
            std::fs::read_to_string(root.join(".mcp.json"))
                .expect("read")
                .contains("rume")
        );
    }
}
