//! Port of `src/commands/install-tabby-plugin.ts`: install the tabby-cctabs plugin via npm, then restart Tabby the
//! way `cctabs restart-tabby` does.
//!
//! Tabby plugins are npm packages installed with `npm --prefix <plugins dir>` (npm resolves the plugin's
//! dependencies), so this still runs `npm`; it does not download a tarball itself. One difference from the TS: on
//! Windows it runs `npm.cmd`, because npm is a batch file there and Node's `spawnSync('npm')` (no shell) could not
//! start it, so the install always failed on Windows.

use std::process::Command as Proc;

use crate::cli::{Arg, Command, Ctx};
use crate::commands::restart_tabby::{save_and_close, start_restart_worker, SaveAndCloseOpts};
use crate::core::adapter::require_adapter;
use crate::core::fleet_state::{PendingReason, RestartableApp};
use crate::core::shell::platform_name;
use crate::core::tabby_plugin_dir::{install_without_npm, tabby_plugins_dir, TABBY_PLUGIN};
use crate::core::terminal::{detect_terminal, get_tabby, tabby_plugin_responds, KnownTerminal, ASK_URL};
use crate::log;

pub const COMMAND: Command = Command {
    name: "install-tabby-plugin",
    description: "Install the tabby-cctabs plugin, then restart Tabby the way `cctabs restart-tabby` does: every session saved, Tabby quit and reopened, everything restored. Must be run from inside Tabby.",
    args: &[
        Arg::boolean("yes", "Skip the \"this will restart Tabby\" confirmation").short('y'),
        Arg::boolean("no-restart", "Install the plugin only; do not quit Tabby. You restart it yourself."),
    ],
    run,
};

fn npm_bin() -> &'static str {
    if cfg!(windows) {
        "npm.cmd"
    } else {
        "npm"
    }
}

fn npm_install_args(dir: &str) -> Vec<String> {
    ["install", "--legacy-peer-deps", "--silent", "--prefix", dir, TABBY_PLUGIN].iter().map(|s| s.to_string()).collect()
}

/// What is left for the person when cctabs does not restart Tabby itself. `session` is the Claude conversation this
/// was run from, which ends when Tabby quits.
fn reopen_tabby_lines(session: Option<&str>) -> Vec<String> {
    let mut lines = vec!["One step left: quit Tabby and open it again. It loads new plugins only when it starts.".to_string()];
    lines.push(match session {
        Some(id) => format!("This conversation closes with it. To carry on, in the same folder: claude --resume {id}"),
        None => "A Claude running in a tab closes with it. To carry on, in the same folder: claude --continue".into(),
    });
    lines.push("Then check with: cctabs doctor".into());
    lines
}

fn run(ctx: &Ctx) -> anyhow::Result<()> {
    let yes = ctx.flag("yes");
    let no_restart = ctx.flag("no-restart");

    if detect_terminal() != KnownTerminal::Tabby {
        log::error("cctabs install-tabby-plugin must be run from inside a Tabby tab.");
        log::info(format!("Open Tabby and run this there. No Tabby yet: {}.", get_tabby()));
        std::process::exit(1);
    }

    // Only the AUTO-RESTART half is POSIX-specific (osascript / pkill + a /bin/zsh launcher script). The install
    // itself is `npm --prefix <plugins dir>`, which works anywhere - and the plugins dir has known the Windows path all
    // along. Refusing the whole command left Windows users in a loop: this said "run the manual snippet from `cctabs
    // doctor`", and doctor said "run `cctabs install-tabby-plugin`" and then printed a macOS path. So on an unsupported
    // platform, install and skip the restart.
    let can_auto_restart = matches!(platform_name(), "darwin" | "linux" | "win32");
    if !can_auto_restart && !no_restart {
        log::warn(format!(
            "Auto-restart isn't implemented for {} yet - installing the plugin and leaving Tabby alone.",
            platform_name()
        ));
        log::info("Quit and reopen Tabby yourself once this finishes, then run `cctabs doctor`.");
    }

    let dir = tabby_plugins_dir()?;
    let dir_text = dir.to_string_lossy().to_string();
    log::info(format!("Tabby plugins dir: {dir_text}"));
    std::fs::create_dir_all(&dir)?;
    let pkg_path = dir.join("package.json");
    if !pkg_path.exists() {
        std::fs::write(&pkg_path, "{\"private\":true}\n")?;
    }

    log::info(format!("Installing {TABBY_PLUGIN}…"));
    // stdio inherited, as the TS had it: npm's own output is what the person needs if it fails.
    match Proc::new(npm_bin()).args(npm_install_args(&dir_text)).status() {
        Ok(s) if s.success() => {}
        Ok(s) => {
            log::error("npm could not install the plugin (its message is above). Tabby was left alone.");
            log::info(format!("Another way: Tabby -> Settings -> Plugins, search \"cctabs\". Stuck? Ask at {ASK_URL}"));
            std::process::exit(s.code().unwrap_or(1));
        }
        // No npm here: cctabs itself needs none, and neither does Claude Code. The plugin is one file with no
        // dependencies of its own, so cctabs fetches that release and checks it.
        Err(_) => {
            if let Err(e) = install_without_npm(&dir) {
                log::error(format!("Could not install the plugin: {e:#}. Tabby was left alone."));
                log::info(format!("Another way: Tabby -> Settings -> Plugins, search \"cctabs\". Stuck? Ask at {ASK_URL}"));
                std::process::exit(1);
            }
        }
    }
    log::success("Plugin installed.");

    // The restart below asks the running plugin which tabs are open. On a first install there is none running yet:
    // Tabby loads plugins only when it starts. It used to go on, and stop on "plugin not reachable, run
    // `cctabs install-tabby-plugin`", the command that had just run.
    if no_restart || !can_auto_restart || !tabby_plugin_responds() {
        for line in reopen_tabby_lines(std::env::var("CLAUDE_CODE_SESSION_ID").ok().filter(|s| !s.is_empty()).as_deref()) {
            log::info(line);
        }
        return Ok(());
    }

    // The same controlled restart as `cctabs restart-tabby`: every session is saved and comes back, this one
    // included. This used to resume only "the newest session in this directory" (not necessarily this tab's) as a
    // --fork-session copy, while Tabby's own recovery could relaunch the original beside it, and its quit could hang
    // on the "still running" dialog.
    let adapter = require_adapter();
    let self_tab = save_and_close(
        adapter.as_ref(),
        &SaveAndCloseOpts {
            reason: PendingReason::TabbyRestart,
            yes,
            suspend_older_than: None,
            all_running: false,
            then: "close this tab, quit Tabby, reopen it with the new plugin, and restore everything in a new tab.".into(),
        },
    )?;
    start_restart_worker(&self_tab, RestartableApp::Tabby, None)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn npm_installs_the_pinned_plugin_into_the_plugins_dir() {
        assert_eq!(
            npm_install_args("/p"),
            ["install", "--legacy-peer-deps", "--silent", "--prefix", "/p", TABBY_PLUGIN]
        );
    }

    #[test]
    fn a_first_install_says_what_is_left_and_how_to_get_the_conversation_back() {
        let from_claude = reopen_tabby_lines(Some("abc-1")).join("\n");
        assert!(from_claude.contains("quit Tabby and open it again"));
        assert!(from_claude.contains("claude --resume abc-1"));
        assert!(reopen_tabby_lines(None).join("\n").contains("claude --continue"));
    }

    #[test]
    fn args_match_the_gunshi_define() {
        assert_eq!(COMMAND.args[0].name, "yes");
        assert_eq!(COMMAND.args[0].short, Some('y'));
        assert_eq!(COMMAND.args[1].name, "no-restart");
        let argv: Vec<String> = ["install-tabby-plugin", "--no-restart", "-y"].iter().map(|s| s.to_string()).collect();
        match crate::cli::parse("install-tabby-plugin", COMMAND.args, &argv) {
            crate::cli::Parsed::Run(ctx) => assert!(ctx.flag("no-restart") && ctx.flag("yes")),
            other => panic!("{other:?}"),
        }
    }
}
