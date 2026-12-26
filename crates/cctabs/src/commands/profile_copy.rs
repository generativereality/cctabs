//! Port of `src/commands/profile-copy.ts`: copy (or move) a Claude session into another Claude profile / account and
//! open it in a new tab.

use std::path::Path;

use cctabs_core::backends::env_get;

use crate::cli::{Arg, Command, Ctx};
use crate::commands::backends::pad_end;
use crate::core::account_question::AccountAnswer;
use crate::core::adapter::require_adapter;
use crate::core::backends::{launch_env_for, list_backends, resolve_backend};
use crate::core::claude_procs::read_process_table;
use crate::core::codex::Engine;
use crate::core::codex_sessions::read_codex_sessions;
use crate::core::config::{apply_prefix, home_dir, load_config};
use crate::core::config_dirs::{default_config_root, list_claude_config_dirs, resolve_path, ClaudeConfigDir, ConfigDirScope};
use crate::core::open_session::{open_session_reporting, OpenSessionOptions};
use crate::core::session::{find_session_file_by_id, js_slice, locate_session_by_id, persist_session_title, pjoin, resolve_tab_session, TabSession};
use crate::core::session_copy::{
    archive_project_dir, execute_session_copy, plan_session_copy, project_dir_has_transcripts, remove_source_session, CopyReason,
};
use crate::core::tab_agent::tab_agent;
use crate::core::tab_exit::wait_for_tab_exit;
use crate::core::tab_session::{exact_tab_session, proc_tabs_of};
use crate::core::worktree::repo_root_of;
use crate::log;
use crate::types::SessionStatus;

/// `resolve(p.replace(/^~(?=$|\/)/, homedir()))`.
fn expand_tilde(p: &str) -> String {
    let home = home_dir().to_string_lossy().to_string();
    let replaced = if p == "~" {
        home
    } else if let Some(rest) = p.strip_prefix("~/") {
        format!("{home}/{rest}")
    } else {
        p.to_string()
    };
    resolve_path(&replaced)
}

/// Local time as `YYYYMMDD-HHMMSS`.
fn timestamp_slug() -> String {
    chrono::Local::now().format("%Y%m%d-%H%M%S").to_string()
}

/// A single config dir, as the scope argument discovery functions want.
fn scope_for(root: &str) -> ConfigDirScope {
    ConfigDirScope::Dirs(vec![ClaudeConfigDir { root: root.to_string(), projects_root: pjoin(root, "projects"), backend: None }])
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct TargetProfile {
    /// Preset name, when `--to` named one.
    backend: Option<String>,
    config_root: String,
}

/// Resolve `--to` to a Claude config dir.
///
/// A backend preset is the primary spelling: it names the account, so the tab comes back under it and child tabs
/// inherit it. A bare path works too, since Claude Code keys its Keychain login by CLAUDE_CONFIG_DIR, but nothing
/// names it, so it gets a nudge towards `cctabs account add`.
fn resolve_target_profile(to: &str) -> Result<TargetProfile, String> {
    if to.starts_with('/') || to.starts_with('~') {
        let config_root = expand_tilde(to);
        // The default account: signed in by plain `claude`, nothing to set up or name.
        if config_root == default_config_root() {
            return Ok(TargetProfile { backend: None, config_root });
        }
        log::warn(format!(
            "--to {to} is a bare config dir. It needs its own login there (`CLAUDE_CONFIG_DIR={to} claude auth login`); to name it as an account, run `cctabs account add <name> --config-dir {to}`."
        ));
        return Ok(TargetProfile { backend: None, config_root });
    }

    let Some(spec) = resolve_backend(to) else {
        return Err(format!("Unknown backend preset \"{to}\". Run `cctabs backends` to list, or pass a config dir path."));
    };
    let Some(config_root) = env_get(&spec.env, "CLAUDE_CONFIG_DIR").filter(|c| !c.is_empty()) else {
        return Err(format!(
            "Backend preset \"{to}\" doesn't set env_CLAUDE_CONFIG_DIR, so it isn't a separate Claude profile — its sessions live in the default ~/.claude alongside everything else. Nothing to copy into."
        ));
    };
    Ok(TargetProfile { backend: Some(to.to_string()), config_root: expand_tilde(config_root) })
}

/// `/^[0-9a-f-]{8,36}$/i`.
fn looks_like_session_id(q: &str) -> bool {
    (8..=36).contains(&q.chars().count()) && q.chars().all(|c| c.is_ascii_hexdigit() || c == '-')
}

fn plural(n: usize) -> &'static str {
    if n == 1 {
        ""
    } else {
        "s"
    }
}

pub const COMMAND: Command = Command {
    name: "profile-copy",
    description: "Copy (or move) a Claude session into another Claude profile / account and open it in a new tab",
    args: &[
        Arg::positional("target", "Source tab name, or a session ID"),
        Arg::string("to", "Target backend preset (one that sets env_CLAUDE_CONFIG_DIR), or a config dir path. Run `cctabs backends` to list.").short('t'),
        Arg::string("name", "Name for the new tab / session (default: <source>-<preset>)").short('n'),
        Arg::boolean("move", "Remove the session from the source profile afterwards. Refuses while the source is still running unless --close-source."),
        Arg::boolean("close-source", "Close the source tab first and wait for its process to actually exit, then move."),
        Arg::boolean("force", "Overwrite an existing session file in the target profile").short('f'),
        Arg::boolean("no-open", "Copy the files but do not open a tab"),
        Arg::boolean("dry", "Report what would happen without copying, removing or opening anything"),
    ],
    run,
};

fn run(ctx: &Ctx) -> anyhow::Result<()> {
    let query = ctx.pos(1).unwrap_or("");
    let to = ctx.str("to").unwrap_or("");
    let explicit_name = ctx.str("name");
    let do_move = ctx.flag("move");
    let close_source = ctx.flag("close-source");
    let force = ctx.flag("force");
    let no_open = ctx.flag("no-open");
    let dry = ctx.flag("dry");

    if query.is_empty() {
        log::fail("A source tab name or session ID is required.");
    }
    if to.is_empty() {
        log::error("--to <preset|config-dir> is required. Presets that set env_CLAUDE_CONFIG_DIR:");
        for (name, _) in list_backends() {
            if let Some(spec) = resolve_backend(&name) {
                if let Some(dir) = env_get(&spec.env, "CLAUDE_CONFIG_DIR").filter(|d| !d.is_empty()) {
                    log::log(format!("  {} {dir}", pad_end(&name, 22)));
                }
            }
        }
        std::process::exit(1);
    }
    if close_source && !do_move {
        log::fail("--close-source only makes sense with --move. A copy leaves the source running on purpose.");
    }

    let target = match resolve_target_profile(to) {
        Ok(t) => t,
        Err(e) => log::fail(e),
    };

    let adapter = require_adapter();
    let data = adapter.get_all_data()?;
    let (tabs_by_id, tab_names) = (&data.tabs_by_id, &data.tab_names);

    // --- resolve the source session -------------------------------------
    // A tab name is the common spelling; a session id is the escape hatch for a session whose tab is already gone.
    let session_id: String;
    let mut source_name: Option<String> = None;
    let source_config_root: String;
    let mut lookup_dirs: Vec<String> = Vec::new();
    let mut source_tab_id: Option<String> = None;
    let mut source_pid: Option<u32> = None;
    let mut source_block_id: Option<String> = None;

    let tab_matches = adapter.resolve_tab(query, &data.tab_order, tab_names, false)?;
    if tab_matches.len() > 1 {
        log::error(format!("Multiple tabs match '{query}':"));
        for tid in &tab_matches {
            log::log(format!("  \"{}\"  [{}]", tab_names.get(tid).map(|s| s.as_str()).unwrap_or("undefined"), js_slice(tid, 8)));
        }
        std::process::exit(1);
    }
    let is_codex_id = looks_like_session_id(query) && read_codex_sessions(None).iter().any(|s| s.id.starts_with(query));
    if is_codex_id || (tab_matches.len() == 1 && tab_agent(adapter.as_ref(), &data, &tab_matches[0])?.engine != Some(Engine::Claude)) {
        log::fail("profile-copy migrates Claude accounts only. Use export/import for a Codex conversation.");
    }
    if tab_matches.len() == 1 {
        let tid = tab_matches[0].clone();
        let name = tab_names.get(&tid).cloned().unwrap_or_else(|| js_slice(&tid, 8));
        let term = tabs_by_id.get(&tid).and_then(|blocks| blocks.iter().find(|b| b.view == "term"));
        let cwd = term.and_then(|t| t.meta_get("cmd:cwd")).unwrap_or("").to_string();
        source_pid = term.and_then(|t| t.pid).filter(|p| *p != 0);
        source_block_id = term.map(|t| t.blockid.clone());
        if cwd.is_empty() {
            log::fail(format!("Tab \"{name}\" has no recorded cwd, so its session can't be located."));
        }
        let by_title = resolve_tab_session(&cwd, &name, &ConfigDirScope::All)?;
        // The running Claude's own record wins over a title: another tab of this name may share it.
        let exact = exact_tab_session(&tid, &proc_tabs_of(&data), read_process_table().as_deref());
        let resolved = match exact.filter(|id| by_title.as_ref().is_none_or(|r| &r.id != id)) {
            Some(id) => match locate_session_by_id(&id, None, &ConfigDirScope::All)? {
                Some(l) => Some(TabSession { id: l.id, dir: cwd.clone(), origin: l.origin }),
                None => log::fail(format!(
                    "The Claude in \"{name}\" is on session {}…, which has nothing in it yet, so there is nothing to copy.",
                    js_slice(&id, 8)
                )),
            },
            None => by_title,
        };
        let Some(resolved) = resolved else {
            log::fail(format!("No Claude session named \"{name}\" found for {cwd} in any config dir."));
        };
        session_id = resolved.id;
        source_config_root = resolved.origin.config_dir.unwrap_or_else(default_config_root);
        lookup_dirs = vec![resolved.dir, cwd];
        source_tab_id = Some(tid);
        source_name = Some(name);
    } else {
        let Some(located) = locate_session_by_id(query, None, &ConfigDirScope::All)? else {
            log::fail(format!("'{query}' matches no open tab and no session ID. Pass a tab name, or the full session UUID."));
        };
        session_id = located.id;
        source_config_root = located.origin.config_dir.unwrap_or_else(default_config_root);
    }
    let source_name_or_undefined = source_name.clone().unwrap_or_else(|| "undefined".into());

    if source_config_root == target.config_root {
        log::fail(format!("Session {}… already lives in {} — nothing to copy.", js_slice(&session_id, 8), target.config_root));
    }

    // Locate the transcript, scoped to the profile it was found in so a copy that already exists in the target can't
    // be mistaken for the original.
    let mut source_jsonl = find_session_file_by_id(&session_id, &lookup_dirs, &scope_for(&source_config_root));
    if source_jsonl.is_none() {
        // No usable lookup dirs (session-id path), or the slug guess missed: fall back to a scan of the source
        // profile's project dirs.
        let projects_root = list_claude_config_dirs()
            .into_iter()
            .find(|c| c.root == source_config_root)
            .map(|c| c.projects_root)
            .unwrap_or_else(|| pjoin(&source_config_root, "projects"));
        // No projects dir in that profile: nothing found.
        if let Ok(entries) = std::fs::read_dir(&projects_root) {
            for e in entries.flatten() {
                let candidate = pjoin(&pjoin(&projects_root, &e.file_name().to_string_lossy()), &format!("{session_id}.jsonl"));
                if Path::new(&candidate).exists() {
                    source_jsonl = Some(candidate);
                    break;
                }
            }
        }
    }
    let Some(source_jsonl) = source_jsonl else {
        log::fail(format!("Could not find {session_id}.jsonl anywhere under {}.", pjoin(&source_config_root, "projects")));
    };

    // --- plan -----------------------------------------------------------
    let fallback_cwd = lookup_dirs.first().map(|d| repo_root_of(d));
    let Some(plan) = plan_session_copy(&session_id, &source_jsonl, &pjoin(&target.config_root, "projects"), fallback_cwd.as_deref())?
    else {
        log::fail(format!(
            "No directory recorded in {source_jsonl} still exists, and no repo root could be derived — so there's nowhere to file the copy that `claude --resume` could find it from. Pass the session through `cctabs export`/`import` instead, or recreate the directory."
        ));
    };

    let config = load_config();
    let base_name = source_name.clone().unwrap_or_else(|| js_slice(&session_id, 8));
    // The source usually keeps running, so the copy needs a distinct name or prefix matching becomes ambiguous
    // between the two.
    let new_name = apply_prefix(
        &explicit_name.map(str::to_string).unwrap_or_else(|| format!("{base_name}-{}", target.backend.as_deref().unwrap_or("copy"))),
        &config.defaults.prefix,
    );

    let name_clash = adapter.resolve_tab(&new_name, &data.tab_order, tab_names, true)?;
    if !name_clash.is_empty() && explicit_name.is_none_or(|n| n.is_empty()) {
        log::warn(format!(
            "A tab named \"{new_name}\" already exists — pass --name to pick another, or it will be ambiguous to resume by name."
        ));
    }

    log::info(format!(
        "Session {}…  {}",
        js_slice(&session_id, 8),
        source_name.as_ref().map(|n| format!("\"{n}\"")).unwrap_or_default()
    ));
    log::log(format!("  from: {source_config_root}"));
    log::log(format!(
        "  to:   {}{}",
        target.config_root,
        target.backend.as_ref().map(|b| format!("  [preset: {b}]")).unwrap_or_default()
    ));
    log::log(format!("  file: {}", plan.source_jsonl));
    log::log(format!("     →  {}", plan.target_jsonl));
    if plan.sidecar_file_count > 0 {
        log::log(format!(
            "  sidecar: {} file{} (subagents / tool results)",
            plan.sidecar_file_count,
            plural(plan.sidecar_file_count)
        ));
    } else {
        log::log("  sidecar: none");
    }
    match plan.target.reason {
        CopyReason::RepoRoot => log::warn(format!(
            "The session's recorded directory no longer exists, so the copy is filed under the repo root ({}) instead. Filed under the original slug, `claude --resume` would fail with \"No conversation found with session ID\" even though the transcript is right there.",
            plan.target.dir
        )),
        CopyReason::Fallback => log::warn(format!("No usable cwd in the transcript — filing the copy under {}.", plan.target.dir)),
        CopyReason::RecordedCwd => {}
    }
    log::log(format!("  new tab name: {new_name}"));
    // Said before anything is copied: it is what Claude Code asks about when the copy opens, and `--to` answers it.
    log::warn(
        "The whole conversation goes to that account, with the files Claude read in it. If the account belongs to an organization, its admins may be able to read it.",
    );

    // --- liveness / move safety ------------------------------------------
    // A `mv` inside one filesystem is a rename: the inode is unchanged, so a running claude's open descriptor follows
    // the file. The old tab and the new one then append to the SAME transcript and interleave two conversations into
    // one unusable file. So a move is only ever safe against a dead source.
    let source_alive = source_pid.is_some()
        || match &source_block_id {
            Some(b) => matches!(adapter.detect_session_status(b)?, SessionStatus::Active | SessionStatus::Idle),
            None => false,
        };

    if do_move && source_alive && !close_source {
        adapter.close_socket();
        log::error(format!(
            "Refusing to --move: the source tab is still running ({}).",
            source_pid.map(|p| format!("pid {p}")).unwrap_or_else(|| "session detected".into())
        ));
        log::info("A move is a rename, so the running claude keeps writing to the moved file and both tabs interleave into one transcript.");
        log::info(format!(
            "Either drop --move (a copy diverges cleanly, like --fork-session), or pass --close-source to close \"{source_name_or_undefined}\" and wait for it to exit first."
        ));
        std::process::exit(1);
    }

    if dry {
        adapter.close_socket();
        log::log("");
        log::info(format!(
            "dry run — nothing copied. Would {}{}.",
            if do_move { "move" } else { "copy" },
            if no_open { "" } else { " and open a tab" }
        ));
        if do_move && source_alive {
            log::info(format!("Would close \"{source_name_or_undefined}\" and wait for its process to exit before removing the source."));
        }
        return Ok(());
    }

    // --- copy ------------------------------------------------------------
    let copied = match execute_session_copy(&plan, force) {
        Ok(r) => r,
        Err(e) => {
            adapter.close_socket();
            log::fail(e.to_string());
        }
    };
    let (sidecar_files_copied, bridge_pointers_stripped) = (copied.sidecar_files_copied, copied.bridge_pointers_stripped);
    log::success(format!(
        "Copied transcript{} → {}",
        if sidecar_files_copied > 0 {
            format!(" + {sidecar_files_copied} sidecar file{}", plural(sidecar_files_copied))
        } else {
            String::new()
        },
        plan.target_jsonl
    ));
    if bridge_pointers_stripped > 0 {
        log::log(format!(
            "  left out {bridge_pointers_stripped} Remote Control pointer{} to the source account's session, so the copy registers under its own name",
            plural(bridge_pointers_stripped)
        ));
    }

    // Name the copy on disk so `cctabs resume <newName>` finds it. Appended to the copy only — the source keeps its
    // own name.
    if let Err(e) = persist_session_title(&plan.target_jsonl, &session_id, &new_name) {
        log::warn(format!("Copied, but could not write the new title into the transcript: {e}"));
        log::warn(format!("`cctabs resume {new_name}` won't find it until the session is renamed."));
    }

    // --- move: close, wait for real exit, remove, sweep ------------------
    if do_move {
        if let (true, true, Some(tab_id)) = (source_alive, close_source, &source_tab_id) {
            log::info(format!("Closing \"{source_name_or_undefined}\" and waiting for its process to exit…"));
            for b in tabs_by_id.get(tab_id).map(|v| v.as_slice()).unwrap_or(&[]) {
                adapter.delete_block(&b.blockid)?;
            }
            let exit = wait_for_tab_exit(adapter.as_ref(), tab_id, source_pid, 20_000, 250);
            if !exit.process_gone {
                adapter.close_socket();
                log::fail(format!(
                    "The source process did not exit in time (tab gone: {}). The copy is in place at {}; the source was left untouched deliberately — removing it now could race the still-running process. Re-run with --move once it has exited.",
                    exit.tab_gone, plan.target_jsonl
                ));
            }
            log::success("Source process exited.");
        }

        let removal = remove_source_session(&plan.source_jsonl, &session_id)?;
        if removal.removed_jsonl {
            log::success(format!("Removed source transcript {}", plan.source_jsonl));
        }
        if removal.removed_sidecar {
            log::log("  removed its sidecar directory too");
        }
        if removal.swept_stub {
            log::success("Swept the metadata trailer the closing process wrote back to the old path.");
            log::log("  Left in place it would have shadowed the moved session on the next `restore`, since resolution matches the customTitle inside the file.");
        }

        // A worktree-named project dir left behind is treated as proof the worktree still exists, which sends a later
        // restore into a deleted path. Renaming it in place doesn't help — matching is on the customTitle inside the
        // transcripts — so it has to leave `projects/` entirely. Only when the directory that slug names is genuinely
        // gone — which is exactly the case that forced the copy to be relocated to the repo root. A slug whose
        // directory still exists is a live project dir and must stay.
        let source_project_dir = resolve_path(&pjoin(&plan.source_jsonl, ".."));
        if plan.target.reason == CopyReason::RepoRoot && !project_dir_has_transcripts(&source_project_dir) {
            if let Some(archived) = archive_project_dir(&source_project_dir, &source_config_root, &timestamp_slug())? {
                log::success(format!("Archived the now-empty source project dir → {archived}"));
                log::log("  Moved out of projects/ rather than renamed in place, so it can no longer shadow the session: resolution matches the customTitle inside the transcripts, not the directory name.");
            }
        }
    }

    // --- open the tab under the target account --------------------------
    if no_open {
        adapter.close_socket();
        log::info(format!("--no-open: resume it yourself with  cctabs resume {new_name} {}", plan.target.dir));
        return Ok(());
    }

    // The default account runs WITHOUT CLAUDE_CONFIG_DIR: set to `~/.claude`, Claude Code looks for its settings file
    // inside that folder instead of `~/.claude.json` and starts as if it had never been set up.
    let config_dir = Some(target.config_root.as_str()).filter(|r| *r != default_config_root());
    let launch = launch_env_for(target.backend.as_deref(), config_dir);
    adapter.close_socket();
    let opened = open_session_reporting(&OpenSessionOptions {
        tab_name: new_name.clone(),
        dir: plan.target.dir.clone(),
        claude_cmd: format!("claude --resume {session_id} --name {}", serde_json::to_string(&new_name)?),
        env_vars: launch.env,
        model_override: launch.model,
        after_active: true,
        // The user named the account with --to, which is what Claude Code asks about.
        continue_in_other_account: true,
        ..Default::default()
    })?;

    if matches!(opened.account, AccountAnswer::Continued | AccountAnswer::ContinuedUnnamed) {
        log::info("Claude Code asked whether to continue this conversation in the other account. Answered: copy and continue, as --to asked.");
        // Claude continued in a session of its own, so the file copied above is now an older duplicate. Under the same
        // name a later `resume` or `restore` could pick it. Renamed, not removed: after --move it is the only full
        // copy of the conversation as it was.
        let old = format!("{new_name} (before the move)");
        if let Err(e) = persist_session_title(&plan.target_jsonl, &session_id, &old) {
            log::warn(format!("Could not rename the copied file to \"{old}\": {e}. It has the same name as the live session."));
        }
    }
    if opened.account == AccountAnswer::Waiting {
        log::warn(format!("Tab \"{new_name}\" [{}] is open but NOT ready: it waits on the question above.", js_slice(&opened.tab_id, 8)));
        std::process::exit(2);
    }
    log::success(format!(
        "Tab \"{new_name}\" [{}] → claude --resume {}… at {}{}",
        js_slice(&opened.tab_id, 8),
        js_slice(&session_id, 8),
        plan.target.dir,
        target.backend.as_ref().map(|b| format!(" [backend: {b}]")).unwrap_or_default()
    ));
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn session_id_shape_is_the_ts_regex() {
        assert!(looks_like_session_id("0123abcd"));
        assert!(looks_like_session_id("0123ABCD-ef"));
        assert!(!looks_like_session_id("0123abc"));
        assert!(!looks_like_session_id("my-tab-name"));
        assert!(!looks_like_session_id(&"a".repeat(37)));
    }

    #[cfg(not(windows))]
    #[test]
    fn expands_only_a_leading_tilde_segment() {
        let home = home_dir().to_string_lossy().to_string();
        assert_eq!(expand_tilde("~"), resolve_path(&home));
        assert_eq!(expand_tilde("~/.claude-x"), resolve_path(&format!("{home}/.claude-x")));
        assert_eq!(expand_tilde("/a/b/../c"), "/a/c");
    }

    #[test]
    fn timestamp_slug_is_date_dash_time() {
        let s = timestamp_slug();
        assert_eq!(s.len(), 15);
        assert_eq!(&s[8..9], "-");
    }

    #[test]
    fn a_bare_path_target_needs_no_preset() {
        let t = resolve_target_profile("/tmp/some-claude").unwrap();
        assert_eq!(t.backend, None);
        assert!(t.config_root.ends_with("some-claude"));
    }
}
