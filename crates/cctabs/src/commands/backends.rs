//! Port of `src/commands/backends.ts`: list the backend presets.

use crate::cli::{Command, Ctx};
use crate::core::backends::list_backends;
use crate::log;

pub const COMMAND: Command = Command {
    name: "backends",
    description: "List available Claude Code backend presets (Anthropic, Ollama Cloud, local Ollama)",
    args: &[],
    run,
};

fn run(_ctx: &Ctx) -> anyhow::Result<()> {
    log::log("Available backends:\n");
    for (name, description) in list_backends() {
        log::log(format!("  {} {description}", pad_end(&name, 22)));
    }
    log::log("\nUsage:  cctabs new <tab> <dir> --backend <name>");
    log::log("Add custom presets in ~/.config/cctabs/config.toml under [backends.<name>].");
    Ok(())
}

/// JS `String.prototype.padEnd` with spaces.
pub(crate) fn pad_end(s: &str, width: usize) -> String {
    let n = s.chars().count();
    if n >= width {
        s.to_string()
    } else {
        format!("{s}{}", " ".repeat(width - n))
    }
}
