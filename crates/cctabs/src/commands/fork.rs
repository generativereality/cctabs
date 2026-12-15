//! Port of `src/commands/fork.ts`: fork a tab's conversation into a new tab, keeping its engine (Claude or Codex).
//!
//! The TS had no test file; the tests below pin the declared args and the descriptions.

use crate::cli::{Arg, Command, Ctx};
use crate::core::adapter::require_adapter;
use crate::core::backends::{backend_env_with_marker, list_backends, resolve_backend, resolve_backend_name};
use crate::core::claude_procs::read_process_table;
use crate::core::codex::{codex_status, Engine};
use crate::core::colors::resolve_color_preference;
use crate::core::config::{apply_prefix, keep_caller_in_front, load_config};
use crate::core::open_codex::{open_codex_session, OpenCodexOptions};
use crate::core::open_session::{open_session, OpenSessionOptions};
use crate::core::session_rows::collect_session_rows;
use crate::core::tab_agent::tab_agent;
use crate::core::tab_session::{live_tab_session, proc_tabs_of};
use crate::core::worktree::repo_root_of;
use crate::log;

/// `TAB_COLOR_NAMES.join(', ')` baked into the description (a test keeps them in step).
const COLOR_DESCRIPTION: &str = "Tab colour for the fork: blue, green, orange, purple, red, yellow, none or a hex value like \"#0275d8\". Defaults to the backend preset's `color`, else `[defaults] color`.";

pub const COMMAND: Command = Command {
    name: "fork",
    description: "Fork the source tab’s conversation into a new tab, preserving Claude or Codex. From an agent, run it as its own Bash call, nothing chained to it, so a `Bash(cctabs:*)` allow rule covers it.",
    args: &[
        Arg::positional("tab", "Source tab name or ID prefix"),
        Arg::string("name", "Name for the new tab").short('n'),
        Arg::string("model", "Override the fork’s model.").short('m'),
        Arg::string("backend", "Backend preset. Defaults to the CURRENT session's backend if any (via CCTABS_ACTIVE_BACKEND) — pass -b anthropic to force the default back explicitly. Run `cctabs backends` to list.").short('b'),
        Arg::boolean("background", "Keep the tab you ran this from in front; the new tab opens and starts behind it. Default from `[defaults] background` in the config. Needs Tabby plugin 0.2.1+ (`tab-focus`) or Orca.").short('B'),
        Arg::boolean("foreground", "Switch to the new tab (the default), overriding `[defaults] background`."),
        Arg::string("color", COLOR_DESCRIPTION).short('c'),
    ],
    run,
};

fn short8(s: &str) -> String {
    s.chars().take(8).collect()
}

/// `JSON.stringify` of a string.
fn json_str(s: &str) -> String {
    serde_json::to_string(s).unwrap_or_default()
}

/// The command a Claude fork is launched with. `--name` names the forked RC session to match the new tab (previously
/// a fork left the session unnamed) so it's distinguishable — and prefixed — on claude.ai.
pub(crate) fn fork_claude_cmd(session_id: &str, new_name: &str) -> String {
    format!("claude --resume {session_id} --fork-session --name {}", json_str(new_name))
}

fn run(ctx: &Ctx) -> anyhow::Result<()> {
    let Some(source_query) = ctx.pos(1).filter(|s| !s.is_empty()) else {
        log::fail("Source tab name is required");
    };
    let custom_name = ctx.str("name");

    let config = load_config();
    let background = keep_caller_in_front(ctx.flag("background"), ctx.flag("foreground"), &config);
    let adapter = require_adapter();
    let data = adapter.get_all_data()?;
    let matches = adapter.resolve_tab(source_query, &data.tab_order, &data.tab_names, false)?;

    if matches.is_empty() {
        log::fail(format!(
            "No tab matching '{source_query}' (tabs in workspaces with no open window are not visible — open that workspace first)"
        ));
    }
    if matches.len() > 1 {
        log::error(format!("Multiple tabs match '{source_query}':"));
        for tid in &matches {
            let name = data.tab_names.get(tid).map(String::as_str).unwrap_or("undefined");
            log::log(format!("  \"{name}\"  [{}]", short8(tid)));
        }
        std::process::exit(1);
    }

    let tab_id = matches[0].clone();
    let tab_name = data.tab_names.get(&tab_id).cloned().unwrap_or_else(|| short8(&tab_id));
    // Prefix the freshly-minted fork name so its tab title + `claude --name` (RC name) match this machine's
    // convention. Idempotent, so a default of `<already-prefixed-source>-fork` isn't prefixed twice.
    let new_name = apply_prefix(&custom_name.map(str::to_string).unwrap_or_else(|| format!("{tab_name}-fork")), &config.defaults.prefix);
    let term_blocks: Vec<_> =
        data.tabs_by_id.get(&tab_id).map(|v| v.iter().filter(|b| b.view == "term").cloned().collect()).unwrap_or_default();
    if term_blocks.is_empty() {
        log::fail(format!("Tab \"{tab_name}\" has no terminal block"));
    }

    let source = tab_agent(adapter.as_ref(), &data, &tab_id)?;
    let Some(engine) = source.engine else {
        log::fail("The source engine is unresolved; no conversation was forked.");
    };
    let default_color = Some(config.defaults.color.as_str());
    if engine == Engine::Codex {
        if ctx.str("backend").is_some_and(|b| !b.is_empty()) {
            log::fail("--backend applies to Claude, not a Codex fork.");
        }
        let Some(source_id) = source.id.clone().filter(|s| !s.is_empty()) else {
            log::fail("Cannot identify the source Codex session unambiguously; no fork was opened.");
        };
        // Not in a try in the TS either: a bad colour is reported as the error it is.
        let color = match resolve_color_preference(ctx.str("color"), None, default_color) {
            Ok(c) => c,
            Err(e) => log::fail(e.to_string()),
        };
        let new_tab_id = open_codex_session(&OpenCodexOptions {
            tab_name: new_name.clone(),
            dir: source.cwd.clone(),
            fork_id: Some(source_id.clone()),
            model: ctx.str("model").map(str::to_string),
            after_active: true,
            color,
            background,
            ..Default::default()
        })?;
        log::success(format!("Forked Codex \"{tab_name}\" → \"{new_name}\" [{}]", short8(&new_tab_id)));
        log::info(format!("source session: {source_id}"));
        return Ok(());
    }

    if codex_status(&adapter.scrollback(&term_blocks[0].blockid, 80)).is_some() {
        log::fail("This appears to be Codex, but its session could not be identified; no Claude fork was opened.");
    }

    let explicit_backend = ctx.str("backend").filter(|b| !b.is_empty());
    let backend_name = resolve_backend_name(explicit_backend);
    let mut env_vars: Option<Vec<(String, String)>> = None;
    let mut backend_color: Option<String> = None;
    if let Some(name) = &backend_name {
        let Some(backend) = resolve_backend(name) else {
            log::error(format!("Unknown backend \"{name}\". Available:"));
            for (n, d) in list_backends() {
                log::log(format!("  {n:<22} {d}"));
            }
            std::process::exit(1);
        };
        env_vars = Some(backend_env_with_marker(name, &backend));
        backend_color = backend.color.clone();
    }

    let color = match resolve_color_preference(ctx.str("color"), backend_color.as_deref(), default_color) {
        Ok(c) => c,
        Err(e) => log::fail(e.to_string()),
    };
    let inherited_backend = explicit_backend.is_none() && backend_name.is_some();
    let be = match &backend_name {
        Some(n) => format!(" [backend: {n}{}]", if inherited_backend { " (inherited)" } else { "" }),
        None => String::new(),
    };

    // A worktree tab's session lives under the repo root for lookup purposes, and that's also where the fork should
    // open. Shared with `profile-copy`, which needs the same mapping when a worktree has been deleted.
    let raw_dir = term_blocks[0]
        .meta_get("cmd:cwd")
        .map(str::to_string)
        .unwrap_or_else(|| std::env::current_dir().map(|p| p.to_string_lossy().to_string()).unwrap_or_default());
    let session_lookup_dir = repo_root_of(&raw_dir);
    let open_dir = session_lookup_dir;

    // The SOURCE TAB's own session, never the newest one in its folder: with several tabs in one repo the newest
    // transcript is usually the caller's, mid-turn running this very fork (rehearsal 2026-10-26: `fork api` opened the
    // lead tab's conversation). Asked of the Claude running in the tab first, then the same per-tab resolution
    // `sessions` reports.
    let proc_rows = read_process_table();
    let mut session_id = live_tab_session(&tab_id, &proc_tabs_of(&data), proc_rows.as_deref()).map(|l| l.id);
    if session_id.is_none() {
        let rows = collect_session_rows(adapter.as_ref(), proc_rows.as_deref())?;
        session_id = rows.into_iter().flat_map(|w| w.sessions).find(|r| r.tab_id == tab_id).and_then(|r| r.session_id);
    }
    let Some(session_id) = session_id.filter(|s| !s.is_empty()) else {
        log::error(format!("Could not identify the session of \"{tab_name}\"; no fork was opened."));
        log::info("cctabs does not guess from the newest session in the folder, which with several tabs there is usually another tab's. Check `cctabs sessions`.");
        std::process::exit(1);
    };

    let new_tab_id = open_session(&OpenSessionOptions {
        tab_name: new_name.clone(),
        dir: open_dir,
        claude_cmd: fork_claude_cmd(&session_id, &new_name),
        env_vars,
        model_override: ctx.str("model").map(str::to_string),
        after_active: true,
        color,
        background,
        ..Default::default()
    })?;
    log::success(format!("Forked \"{tab_name}\" → \"{new_name}\" [{}]{be}", short8(&new_tab_id)));
    log::info(format!("session: {session_id}"));
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::cli::{parse, Parsed};
    use crate::core::colors::tab_color_names;

    #[test]
    fn color_description_lists_the_palette() {
        assert_eq!(
            COLOR_DESCRIPTION,
            format!(
                "Tab colour for the fork: {} or a hex value like \"#0275d8\". Defaults to the backend preset's `color`, else `[defaults] color`.",
                tab_color_names().join(", ")
            )
        );
    }

    #[test]
    fn parses_the_source_and_shorts() {
        let argv: Vec<String> = ["fork", "api", "-n", "api-2", "-B", "-b", "kimi"].iter().map(|s| s.to_string()).collect();
        let Parsed::Run(ctx) = parse("fork", COMMAND.args, &argv) else { panic!() };
        assert_eq!(ctx.pos(1), Some("api"));
        assert_eq!(ctx.str("name"), Some("api-2"));
        assert!(ctx.flag("background"));
        assert_eq!(ctx.str("backend"), Some("kimi"));
        let none: Vec<String> = vec!["fork".into()];
        assert_eq!(parse("fork", COMMAND.args, &none), Parsed::Invalid("Positional argument 'tab' is required".into()));
    }

    #[test]
    fn names_the_forked_session_after_its_tab() {
        assert_eq!(fork_claude_cmd("abc", "x \"y\""), "claude --resume abc --fork-session --name \"x \\\"y\\\"\"");
    }
}
