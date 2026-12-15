//! Port of `src/commands/config-cmd.ts`: the `config` command, showing the config file path and current values.

use crate::cli::{Command, Ctx};
use crate::core::config::{config_path, ensure_config_exists, load_config};
use crate::log;

pub const COMMAND: Command = Command { name: "config", description: "Show config file path and current values", args: &[], run };

fn or_none(s: &str) -> &str {
    if s.is_empty() {
        "(none)"
    } else {
        s
    }
}

fn run(_ctx: &Ctx) -> anyhow::Result<()> {
    ensure_config_exists();
    let config = load_config();

    log::info(format!("Config: {}", config_path().display()));
    println!();
    let flags = if config.claude.flags.is_empty() { "(none)".to_string() } else { serde_json::to_string(&config.claude.flags)? };
    println!("claude.flags       = {flags}");
    println!("defaults.workspace = {}", or_none(&config.defaults.workspace));
    println!("defaults.prefix    = {}", or_none(&config.defaults.prefix));
    println!("defaults.color     = {}", or_none(&config.defaults.color));
    Ok(())
}
