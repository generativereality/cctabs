//! Port of `src/commands/sessions.ts`: list tabs with active/idle session status. The default command.
//!
//! Its plain and `--json` output are read by scripts: both stay byte-identical to the TypeScript.

use crate::cli::{Arg, Command, Ctx};
use crate::core::adapter::{require_adapter, AdapterMethod};
use crate::core::claude_procs::{match_tabs_to_claude, read_process_table, registered_idle, ProcTab};
use crate::core::codex::{codex_status, strip_ws};
use crate::core::codex_sessions::{match_codex_tabs, read_codex_sessions};
use crate::core::context_usage::{context_by_tab, context_of_session, format_context};
use crate::core::draft_guard::draft_preview;
use crate::core::input_draft::DraftState;
use crate::core::restore_age::now_ms;
use crate::core::session::{js_slice, js_trim};
use crate::core::session_rows::{collect_session_rows, status_now};
use crate::core::session_status::{classify_terminal_buffer, parse_permission_mode};
use crate::core::suspend_ops::suspended_tabs_in;
use crate::core::tab_gone::gone_tabs;
use crate::types::SessionStatus;

/// Rows of captured output to read per tab — see session_rows.rs.
const BUFFER_ROWS: usize = 200;

pub const COMMAND: Command = Command {
    name: "sessions",
    description: "List tabs with active/idle session status",
    args: &[Arg::boolean(
        "json",
        "Emit machine-readable JSON. Output can be piped to `cctabs restore --manifest -` on another machine.",
    )
    .short('j')],
    run,
};

/// JS `s.replace(process.env.HOME ?? '', '~')`: the first occurrence only (an unset HOME puts `~` in front, as JS
/// does for an empty pattern).
pub(crate) fn tilde_home(s: &str) -> String {
    let home = std::env::var("HOME").unwrap_or_default();
    s.replacen(&home, "~", 1)
}

/// The status column of the human view.
fn status_label(status: SessionStatus, dormant: bool) -> String {
    match status {
        SessionStatus::Suspended => {
            format!("⏸ suspended{}", if dormant { " (dormant — wakes via send/resume, not Enter)" } else { "" })
        }
        SessionStatus::Active => "● active (turn in flight)".into(),
        SessionStatus::Idle => "○ idle (waiting for input)".into(),
        SessionStatus::Unreadable => "? unreadable".into(),
        SessionStatus::Terminal => "  terminal".into(),
        SessionStatus::Gone => "✕ gone (its program has ended; the tab only shows its last screen)".into(),
    }
}

/// The input-box line, if any. A suggestion is said to be one, because in scrollback it reads exactly like a draft
/// someone never sent.
fn draft_line(draft: &DraftState) -> Option<String> {
    match draft {
        DraftState::Draft { text, suggestion } => Some(format!(
            "    draft in input box: {}{}",
            draft_preview(text, 60),
            suggestion.as_deref().map(|s| format!(" (+ suggested {})", draft_preview(s, 60))).unwrap_or_default()
        )),
        DraftState::Empty { suggestion: Some(s) } => {
            Some(format!("    input box empty · suggestion {} (dim, not typed)", draft_preview(s, 60)))
        }
        _ => None,
    }
}

/// The last non-blank line of a buffer, trimmed, cut to 80 (UTF-16) characters.
fn last_line(buffer: &str) -> String {
    buffer.split('\n').map(js_trim).filter(|l| !l.is_empty()).last().map(|l| js_slice(l, 80)).unwrap_or_default()
}

/// Is a question on screen instead of the input box: one of Claude's welcome screens, or a menu? Such a tab reads as
/// idle or as a plain terminal, and a prompt sent to it would answer the question.
fn asks_in_the_tab(buffer: &str) -> bool {
    let lines: Vec<String> = buffer.split('\n').map(strip_ws).filter(|l| !l.is_empty()).map(|l| l.to_lowercase()).collect();
    let tail = &lines[lines.len().saturating_sub(12)..];
    lines.last().is_some_and(|l| l.contains("entertoconfirm") || l.contains("entertoselect"))
        || tail.iter().any(|l| l.contains("choosethetextstyle") || l.contains("selectloginmethod"))
}

fn run(ctx: &Ctx) -> anyhow::Result<()> {
    let adapter = require_adapter();
    let as_json = ctx.flag("json");

    if as_json {
        let workspace_rows = collect_session_rows(adapter.as_ref(), read_process_table().as_deref())?;
        adapter.close_socket();
        // A struct, not `json!`: a `Value` map would sort the rows' keys.
        #[derive(serde::Serialize)]
        struct Out<'a> {
            workspaces: &'a [crate::core::session_rows::WorkspaceRow],
        }
        println!("{}", serde_json::to_string_pretty(&Out { workspaces: &workspace_rows })?);
        return Ok(());
    }

    let data = adapter.get_all_data()?;
    let (tabs_by_id, tab_names) = (&data.tabs_by_id, &data.tab_names);
    let current_tab = adapter.current_tab_id()?;
    let current_ws = adapter.current_workspace_id()?;
    let proc_rows = read_process_table();
    let suspended = suspended_tabs_in(adapter.as_ref(), &data, proc_rows.as_deref());
    let gone = gone_tabs(adapter.as_ref(), &data, proc_rows.as_deref());
    let codex_tabs: Vec<ProcTab> = data
        .tab_order
        .iter()
        .filter_map(|tab_id| {
            let b = tabs_by_id.get(tab_id)?.iter().find(|b| b.view == "term")?;
            Some(ProcTab { tab_id: tab_id.clone(), name: String::new(), shell_pid: b.shell_pid, cwd: None })
        })
        .collect();
    let codex = match_codex_tabs(&codex_tabs, proc_rows.as_deref().unwrap_or(&[]), &[]);
    // The nameless tabs above match by shell pid alone, which is the only tie `status_now` takes.
    let claude = match_tabs_to_claude(&codex_tabs, proc_rows.as_deref().unwrap_or(&[]));
    let codex_sessions = read_codex_sessions(None);
    let context = context_by_tab(&data, proc_rows.as_deref(), &codex_sessions);

    println!("Sessions");
    println!("{}", "=".repeat(50));

    for wsp in &data.workspaces {
        let ws = &wsp.workspacedata;
        let ws_marker = if ws.oid == current_ws { " (current)" } else { "" };
        let tab_ids: Vec<&String> = ws.tabids.iter().filter(|t| tabs_by_id.contains_key(*t)).collect();
        if tab_ids.is_empty() {
            continue;
        }

        println!("\nWorkspace: {}{ws_marker}", ws.name);

        for tab_id in tab_ids {
            let Some(b) = tabs_by_id.get(tab_id).and_then(|blocks| blocks.iter().find(|b| b.view == "term")) else {
                continue;
            };

            let name = tab_names.get(tab_id).cloned().unwrap_or_else(|| js_slice(tab_id, 8));
            let cur = if *tab_id == current_tab { " ◄" } else { "" };
            let cwd = tilde_home(b.meta_get("cmd:cwd").unwrap_or(""));

            let mut buffer = adapter.scrollback(&b.blockid, BUFFER_ROWS);
            if (codex.contains_key(tab_id) || codex_status(&buffer).is_some()) && adapter.implements(AdapterMethod::ScreenText) {
                // An empty or unreadable screen retains the stream evidence.
                if let Some(Some(screen)) = adapter.screen_text(&b.blockid) {
                    if !screen.is_empty() {
                        buffer = screen;
                    }
                }
            }
            let susp = suspended.get(tab_id);
            let claude = claude.get(tab_id).filter(|_| !codex.contains_key(tab_id));
            let on_screen = status_now(classify_terminal_buffer(&buffer), claude, &|pid| registered_idle(pid, None, now_ms()));
            let status = if susp.is_some() {
                SessionStatus::Suspended
            } else if on_screen == SessionStatus::Suspended && proc_rows.is_some() {
                gone.status(tab_id, SessionStatus::Terminal)
            } else {
                gone.status(tab_id, on_screen)
            };
            let permission_mode = match susp {
                Some(s) => s.record.permission_mode,
                None => parse_permission_mode(&buffer),
            };

            let status_label = status_label(status, susp.is_some_and(|s| s.dormant));

            println!("  [{}] \"{name}\"{cur}  {cwd}", js_slice(tab_id, 8));
            // A suspended tab has no process to ask, but its registry names the session.
            let ctx_usage = match susp.filter(|s| !s.record.session_id.is_empty()) {
                Some(s) => context_of_session(&s.record.session_id, s.record.engine.map(|e| e.as_str()), &codex_sessions),
                None => context.get(tab_id).cloned(),
            };
            println!(
                "    {status_label}{}{}",
                permission_mode.map(|m| format!("  ·  {}", m.as_str())).unwrap_or_default(),
                ctx_usage.map(|u| format!("  ·  {}", format_context(&u))).unwrap_or_default()
            );
            if !matches!(status, SessionStatus::Suspended | SessionStatus::Gone) && asks_in_the_tab(&buffer) {
                println!("    a question is waiting in the tab: answer it there (cctabs scrollback {name} shows it)");
            }
            let draft = if status == SessionStatus::Idle || status == SessionStatus::Active {
                adapter.input_draft(&b.blockid)
            } else {
                None
            };
            if let Some(line) = draft.as_ref().and_then(draft_line) {
                println!("{line}");
            }
            if let Some(s) = susp.filter(|s| !s.record.session_id.is_empty()) {
                println!("    session {}… · {}", js_slice(&s.record.session_id, 8), tilde_home(&s.record.dir));
            }
            // An unreadable tab is the one case where the status line alone would mislead, so say what we do know:
            // whether a process is running in it.
            if status == SessionStatus::Unreadable {
                match b.pid {
                    Some(pid) if pid != 0 => println!("    no output captured, but pid {pid} is running — open it to see"),
                    _ => println!("    no output captured and no process — the shell is gone"),
                }
            }
            if status == SessionStatus::Gone {
                println!("    bring it back: cctabs resume {name} <dir>");
            }
            if status == SessionStatus::Terminal {
                let last = last_line(&buffer);
                if !last.is_empty() {
                    println!("    last: {last}");
                }
            }
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn status_labels_read_as_the_ts_printed_them() {
        assert_eq!(status_label(SessionStatus::Suspended, false), "⏸ suspended");
        assert_eq!(status_label(SessionStatus::Suspended, true), "⏸ suspended (dormant — wakes via send/resume, not Enter)");
        assert_eq!(status_label(SessionStatus::Terminal, false), "  terminal");
    }

    #[test]
    fn a_question_in_the_tab_is_said() {
        assert!(asks_in_the_tab("WARNING: Claude Code running in Bypass Permissions mode\n❯ No, exit\n  Yes, I accept\nentertoconfirm·esctocancel\n\n"));
        assert!(asks_in_the_tab("Welcome to Claude Code\nChoose the text style that looks best\n❯ Dark mode\n  Light mode"));
        // A conversation about such a question, with the input box under it.
        assert!(!asks_in_the_tab("press enter to confirm\n──────\n❯ \n──────\n⏵⏵ auto mode on (shift+tab to cycle)"));
        assert!(!asks_in_the_tab(""));
    }

    #[test]
    fn draft_lines_name_a_suggestion_as_one() {
        let d = DraftState::Draft { text: "hi".into(), suggestion: Some("there".into()) };
        assert_eq!(draft_line(&d).unwrap(), "    draft in input box: \"hi\" (+ suggested \"there\")");
        let e = DraftState::Empty { suggestion: Some("go".into()) };
        assert_eq!(draft_line(&e).unwrap(), "    input box empty · suggestion \"go\" (dim, not typed)");
        assert_eq!(draft_line(&DraftState::Empty { suggestion: None }), None);
        assert_eq!(draft_line(&DraftState::Unknown { why: "x".into() }), None);
    }

    #[test]
    fn last_line_skips_blank_lines_and_cuts_at_80() {
        assert_eq!(last_line("a\n  b  \n\n   \n"), "b");
        assert_eq!(last_line(""), "");
        assert_eq!(last_line(&"x".repeat(100)).len(), 80);
    }
}
