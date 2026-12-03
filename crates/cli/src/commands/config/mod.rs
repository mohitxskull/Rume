mod check;
mod explain;

use crate::cli::ConfigCommands;

pub fn run(command: ConfigCommands) {
    match command {
        ConfigCommands::Check {
            unredacted,
            format,
            json,
        } => {
            let fmt = if json { "json" } else { &format };
            check::run(unredacted, fmt);
        }
        ConfigCommands::Explain {
            key,
            unredacted,
            json,
        } => explain::run(&key, unredacted, json),
    }
}

/// Loads the merged configuration and redacts every secret value.
///
/// Shared with `rume mcp` so the `rume://config` resource can never expose a
/// secret that `rume config check` would hide.
pub(crate) fn redacted_config_json() -> Result<serde_json::Value, String> {
    let value = rume::config::load_raw(std::path::Path::new(".")).map_err(|err| err.to_string())?;
    let mut value = value;
    check::redact_toml_value(&mut value);
    serde_json::to_value(value).map_err(|err| err.to_string())
}
