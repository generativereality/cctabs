//! Port of `src/commands/rename.ts`: rename a tab and its saved session identity.

use std::time::Duration;

use crate::cli::{Arg, Command, Ctx};
use crate::core::adapter::require_adapter;
use crate::core::claude_procs::{launched_session_of, match_tabs_to_claude, read_process_table, ProcTab};
use crate::core::codex::Engine;
use crate::core::codex_state::{remember_codex, CodexIdentity};
use crate::core::config_dirs::ConfigDirScope;
use crate::core::draft_guard::{clear_own_text, draft_preview, wait_out_draft, DraftGuardResult, WaitOutDraftOpts};
use crate::core::input_draft::DraftState;
use crate::core::open_session::{send_text_with_confirmation, ConfirmedSendOptions};
use crate::core::rename_plan::{invalid_name_reason, last_custom_title, rename_route, RenameRoute};
use crate::core::session::{find_session_file_by_id, js_slice, persist_session_title, reset_title_index_cache, resolve_tab_session};
use crate::core::suspend_ops::suspended_tabs_in;
use crate::core::tab_agent::tab_agent;
use crate::core::tab_match::{name_clash_warning, tabs_named};
use crate::core::transcript::locate_transcript_file;
use crate::log;

fn sleep(ms: u64) {
    std::thread::sleep(Duration::from_millis(ms));
}

pub const COMMAND: Command = Command {
    name: "rename",
    description: "Rename a tab and its saved session identity",
    args: &[Arg::positional("tab", "Tab name or ID prefix"), Arg::positional("newName", "New name")],
    run,
};

fn run(ctx: &Ctx) -> anyhow::Result<()> {
    let query = ctx.pos(1).unwrap_or("");
    let new_name = ctx.pos(2).unwrap_or("");
    if query.is_empty() || new_name.is_empty() {
        log::fail("Usage: cctabs rename <tab> <new-name>");
    }
    if let Some(bad) = invalid_name_reason(new_name) {
        log::fail(format!("Can't rename to {}: {bad}.", serde_json::to_string(new_name)?));
    }
    let adapter = require_adapter();
    let data = adapter.get_all_data()?;
    let (tabs_by_id, tab_names) = (&data.tabs_by_id, &data.tab_names);
    let matches = adapter.resolve_tab(query, &data.tab_order, tab_names, false)?;
    if matches.is_empty() {
        log::fail(format!("No tab matching '{query}'"));
    }
    if matches.len() > 1 {
        log::error(format!("Multiple tabs match '{query}':"));
        for tid in &matches {
            log::log(format!("  \"{}\"  [{}]", tab_names.get(tid).map(|s| s.as_str()).unwrap_or("undefined"), js_slice(tid, 8)));
        }
        std::process::exit(1);
    }
    let tab_id = matches[0].as_str();
    let old_name = tab_names.get(tab_id).cloned().unwrap_or_else(|| js_slice(tab_id, 8));
    let term = tabs_by_id.get(tab_id).and_then(|blocks| blocks.iter().find(|b| b.view == "term"));
    let proc_rows = read_process_table();

    let agent = tab_agent(adapter.as_ref(), &data, tab_id)?;
    match agent.engine {
        None => {
            adapter.rename_tab(tab_id, new_name)?;
            adapter.close_socket();
            log::info("Tab renamed; engine unknown, so no conversation metadata was changed.");
            return Ok(());
        }
        Some(Engine::Codex) => {
            let Some(id) = agent.id.clone() else { log::fail("Codex session identity is unresolved; nothing renamed.") };
            if suspended_tabs_in(adapter.as_ref(), &data, proc_rows.as_deref()).contains_key(tab_id) {
                log::fail("Wake the suspended tab before renaming it.");
            }
            adapter.rename_tab(tab_id, new_name)?;
            remember_codex(
                &CodexIdentity { id, name: new_name.to_string(), cwd: agent.cwd.clone(), tab_id: Some(tab_id.to_string()), ..Default::default() },
                None,
            )?;
            adapter.close_socket();
            log::success(format!("Renamed Codex tab \"{old_name}\" → \"{new_name}\" (saved for resume and restore)"));
            return Ok(());
        }
        Some(Engine::Claude) => {}
    }

    // A suspended tab's placeholder already holds `claude --resume <id> --name <old>`, and `--name` writes the old
    // title back the moment it wakes. Any rename done here would be undone by the wake, so don't pretend.
    if suspended_tabs_in(adapter.as_ref(), &data, proc_rows.as_deref()).contains_key(tab_id) {
        adapter.close_socket();
        log::fail(format!(
            "\"{old_name}\" is suspended: its placeholder relaunches Claude under the old name. Wake it first (`cctabs wake {}`), then rename.",
            js_slice(tab_id, 8)
        ));
    }

    let claude = match (term, proc_rows.as_deref()) {
        (Some(term), Some(rows)) => match_tabs_to_claude(
            &[ProcTab { tab_id: tab_id.to_string(), name: old_name.clone(), shell_pid: term.shell_pid, cwd: None }],
            rows,
        )
        .remove(tab_id),
        _ => None,
    };

    // Which session is this tab? The live Claude's own argv is exact; the tab's name is only a guess, and wrong
    // whenever the tab label and the session's title already differ — which is when a rename is most needed.
    let cwd = term.and_then(|t| t.meta_get("cmd:cwd")).unwrap_or("").to_string();
    let mut session_id = claude.as_ref().and_then(|c| launched_session_of(&c.proc));
    let mut session_file: Option<String> = None;
    // Best-effort — the tab still gets relabelled.
    let _ = (|| -> anyhow::Result<()> {
        if let Some(id) = &session_id {
            session_file = locate_transcript_file(id, &ConfigDirScope::All)?.map(|l| l.file);
        } else if !cwd.is_empty() {
            if let Some(resolved) = resolve_tab_session(&cwd, &old_name, &ConfigDirScope::All)? {
                session_id = Some(resolved.id.clone());
                session_file = find_session_file_by_id(&resolved.id, &[resolved.dir.as_str(), cwd.as_str()], &ConfigDirScope::All);
            }
        }
        Ok(())
    })();

    // `/rename` is typed into the input box like any send, so it must not land on the end of someone's unsent draft
    // (see core/draft_guard.rs). Checked before anything changes, so a refusal leaves the tab exactly as it was.
    let mut box_was_empty = false;
    if let (Some(_), Some(term)) = (&claude, term) {
        let mut on_waiting = |text: &str, total_ms: u64| {
            log::info(format!(
                "\"{old_name}\" has an unsent draft ({}) — waiting up to {}s for it to clear…",
                draft_preview(text, 60),
                (total_ms as f64 / 1000.0).round()
            ))
        };
        let guard = wait_out_draft(adapter.as_ref(), &term.blockid, WaitOutDraftOpts { on_waiting: Some(&mut on_waiting), ..Default::default() })?;
        match guard {
            DraftGuardResult::GaveUp { text, .. } => {
                adapter.close_socket();
                log::fail(format!(
                    "Not renamed: \"{old_name}\" still has an unsent draft in its input box ({}), and `/rename` would be appended to it. Try again once it is sent or cleared.",
                    draft_preview(&text, 60)
                ));
            }
            DraftGuardResult::Ok { state, .. } => box_was_empty = matches!(state, DraftState::Empty { .. }),
        }
    }

    let named: Vec<(&String, &String)> = data.tab_order.iter().filter_map(|t| tab_names.get_key_value(t)).collect();
    let clash = name_clash_warning(new_name, &tabs_named(new_name, named, Some(tab_id)), tab_names);
    if let Some(clash) = clash {
        log::warn(clash);
    }

    adapter.rename_tab(tab_id, new_name)?;
    let route = rename_route(claude.is_some(), session_file.as_deref(), new_name);

    if let (RenameRoute::Slash { text }, Some(term)) = (&route, term) {
        // Typed like a person would. An unsent draft in the input box would be prefixed to it, which the landed-check
        // below can't tell apart — the command is meant for tabs driven from elsewhere, where that is rare. The
        // backend's own agent-aware send first (Orca): it submits the command and says so. On Windows it is the only
        // route that works — text typed into Claude's box there never renders, so the landed-check below cannot see it
        // (measured 2026-11-04), while `/rename` delivered this way ran.
        let native = match adapter.submit_prompt(&term.blockid, text, Some(15)) {
            Some(r) => r?,
            None => None,
        };
        if let Some(n) = native.as_ref().filter(|n| !n.accepted) {
            adapter.close_socket();
            log::fail(format!(
                "Relabelled the tab, but `{text}` was not accepted ({}). The running session still carries \"{old_name}\".",
                n.detail
            ));
        }
        let (landed, detail) = match &native {
            Some(n) => (true, n.detail.clone()),
            None => {
                let s = send_text_with_confirmation(adapter.as_ref(), &term.blockid, text, ConfirmedSendOptions::default())?;
                (s.landed, s.detail)
            }
        };
        if !landed {
            // Whatever part of it did arrive must not stay in the box, where every later send and rename reads it as
            // someone's draft and refuses. Only when the box was seen empty first: then all of it is ours.
            let cleared = box_was_empty && clear_own_text(adapter.as_ref(), &term.blockid, None)?;
            adapter.close_socket();
            log::fail(format!(
                "Relabelled the tab, but `{text}` did not reach Claude's input box ({detail}). Nothing was submitted{}; the running session still carries \"{old_name}\" and will restore under it.",
                if cleared { " and the box was cleared" } else { "" }
            ));
        }
        if native.is_none() {
            sleep(200);
            adapter.send_input(&term.blockid, "\r")?;
        }
        adapter.close_socket();

        // Claude writes the title as soon as it handles the command — or after the current turn, if one is in
        // flight. Check the transcript, briefly. A tab whose session we couldn't identify (a fresh `--name` launch
        // has no id in its argv) is findable by its NEW name once Claude has written it.
        let mut recorded = false;
        let mut i = 0;
        while i < 10 && !recorded {
            i += 1;
            sleep(300);
            reset_title_index_cache(); // built by the old-name lookup above; stale by now
            let check = || -> anyhow::Result<bool> {
                Ok(match &session_file {
                    Some(f) => last_custom_title(&std::fs::read_to_string(f)?).as_deref() == Some(new_name),
                    None => !cwd.is_empty() && resolve_tab_session(&cwd, new_name, &ConfigDirScope::All)?.is_some(),
                })
            };
            match check() {
                Ok(r) => recorded = r,
                Err(_) => break,
            }
            if session_file.is_none() && cwd.is_empty() {
                break;
            }
        }
        if recorded {
            log::success(format!("Renamed \"{old_name}\" → \"{new_name}\" (Claude recorded the new title)"));
        } else {
            log::success(format!("Renamed \"{old_name}\" → \"{new_name}\" (sent `{text}` to Claude)"));
            log::info("Not in the transcript yet: Claude applies it when its current turn ends.");
        }
        return Ok(());
    }

    if route == RenameRoute::Disk {
        if let (Some(file), Some(id)) = (&session_file, &session_id) {
            // On failure, fall through to the tab-only report.
            if persist_session_title(file, id, new_name).is_ok() {
                adapter.close_socket();
                log::success(format!("Renamed \"{old_name}\" → \"{new_name}\" (session title updated on disk)"));
                return Ok(());
            }
        }
    }

    adapter.close_socket();
    log::success(format!("Renamed \"{old_name}\" → \"{new_name}\""));
    log::info("Note: no on-disk Claude session matched this tab, so `cctabs resume` still keys off the previous name.");
    Ok(())
}
