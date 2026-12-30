//! Port of `src/core/session-rows.ts`: the `cctabs sessions --json` view of every terminal tab.

use std::collections::HashMap;

use serde::{Serialize, Serializer};

use crate::core::adapter::{AdapterMethod, TerminalAdapter};
use crate::core::claude_procs::{live_session_of, match_tabs_to_claude, registered_idle, registered_session_of, ProcMatchVia, ProcRow, ProcTab, TabProc};
use crate::core::codex::Engine;
use crate::core::codex_sessions::{codex_resume_id, match_codex_tabs, read_codex_sessions, CodexSession};
use crate::core::config_dirs::ConfigDirScope;
use crate::core::context_usage::{claude_context_usage, codex_context_usage, ContextUsage};
use crate::core::input_draft::DraftState;
use crate::core::restore_age::now_ms;
use crate::core::session::resolve_tab_session;
use crate::core::session_dir::session_dir_from_transcript;
use crate::core::session_lookup::{classify_session_lookup, SessionLookup};
use crate::core::session_status::{classify_terminal_buffer, parse_permission_mode};
use crate::core::suspend_ops::suspended_tabs_in;
use crate::core::tab_gone::gone_tabs;
use crate::core::tab_session::exact_session_of;
use crate::core::transcript::{count_sessions_in_dir, locate_transcript_file};
use crate::types::SessionStatus;

/// Rows of captured output to read per tab.
///
/// One read serves everything: the status classification, the mode pill, and the last line. 200 rows covers Claude
/// Code's full footer, which renders with blank padding below the prompt.
const BUFFER_ROWS: usize = 200;

/// Where `session_id` came from.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum SessionSource {
    Transcript,
    Registry,
    Argv,
    Suspended,
}

/// What is in the input box, read off the screen.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct PromptView {
    pub typed: String,
    pub suggestion: Option<String>,
}

fn via_str<S: Serializer>(v: &Option<ProcMatchVia>, s: S) -> Result<S::Ok, S::Error> {
    v.map(|v| v.as_str()).serialize(s)
}

/// One tab, as `cctabs sessions --json` reports it.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct SessionRow {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub engine: Option<Engine>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub codex_pid: Option<u32>,
    pub block_id: String,
    pub tab_id: String,
    pub name: String,
    pub cwd: String,
    pub current: bool,
    pub status: String,
    pub last_line: String,
    pub session_id: Option<String>,
    /// Whether `session_id` is absent because we looked and found nothing, or because we couldn't look — see
    /// [`SessionLookup`]. Always present, so a caller never has to infer it from a bare null.
    pub session_lookup: SessionLookup,
    /// Where `session_id` came from: the by-title transcript search, or the Claude running in this tab: Claude Code's
    /// own registry of live processes (`registry`), which wins when the two disagree, else its `--resume` argv
    /// (`argv`), only when the search found nothing. Absent when there is no id.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub session_source: Option<SessionSource>,
    /// For `session_lookup: "not-found"`: how many transcripts exist for this tab's directory under any title. `> 0`
    /// means the tab was renamed out from under a live session rather than having none.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub sessions_in_dir: Option<usize>,
    /// For `session_lookup: "lookup-failed"`: what went wrong.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub session_lookup_error: Option<String>,
    /// The tab's colour, so `restore --manifest` can put it back. Restore recreates a dead tab rather than reviving
    /// it, and a fresh tab starts uncoloured — so unlike Tabby's own tab recovery, this has to be carried explicitly.
    /// Omitted when the plugin doesn't report colours; `Some(None)` is a JSON `null`.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub color: Option<Option<String>>,
    /// Permission mode read from the session's own footer, so `restore` can put the tab back the way it was instead
    /// of in whatever the global `claude.flags` dictate. Omitted when the tab couldn't be read.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub permission_mode: Option<String>,
    /// Backend preset owning this session's Claude config dir, if any.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub backend: Option<String>,
    /// Non-default CLAUDE_CONFIG_DIR the session lives in, if any.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub config_dir: Option<String>,
    /// The Claude process running in this tab, when one could be matched.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub claude_pid: Option<u32>,
    /// How `claude_pid` was matched — see [`ProcMatchVia`].
    #[serde(skip_serializing_if = "Option::is_none", serialize_with = "via_str")]
    pub claude_pid_via: Option<ProcMatchVia>,
    /// For `status: "suspended"`: when it was suspended, and whether it is dormant — registered, but with no
    /// placeholder process running, which is what a Tabby restart leaves. A dormant tab still wakes on
    /// `send`/`resume` (cctabs puts the placeholder back first), just not on a bare Enter.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub suspended_at: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub suspended_dormant: Option<bool>,
    /// How full the session's context window is, from the last turn recorded in its transcript (see
    /// context_usage.rs). A suspended tab reports the size it will wake with. Omitted when no transcript or no turn
    /// was found.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub context: Option<ContextUsage>,
    /// What is in the input box, read off the screen: `typed` is a draft that Enter would send, `suggestion` is
    /// Claude's dim prompt suggestion (ghost text Tab accepts), which is NOT a draft. Omitted when the box can't be
    /// read — an older plugin without `screen`, a never-shown tab, a picker.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub prompt: Option<PromptView>,
    /// The tab's own cwd, when it disagrees with where the session's transcript says the conversation ran. `cwd` is
    /// then the transcript's, so a manifest built from this resumes the session in its own repo, not the tab's.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub tab_cwd_mismatch: Option<String>,
}

impl SessionRow {
    /// A row with only the always-present fields set (the rest absent).
    pub fn new(block_id: &str, tab_id: &str, name: &str, cwd: &str, status: &str, session_lookup: SessionLookup) -> Self {
        SessionRow {
            engine: None,
            codex_pid: None,
            block_id: block_id.into(),
            tab_id: tab_id.into(),
            name: name.into(),
            cwd: cwd.into(),
            current: false,
            status: status.into(),
            last_line: String::new(),
            session_id: None,
            session_lookup,
            session_source: None,
            sessions_in_dir: None,
            session_lookup_error: None,
            color: None,
            permission_mode: None,
            backend: None,
            config_dir: None,
            claude_pid: None,
            claude_pid_via: None,
            suspended_at: None,
            suspended_dormant: None,
            context: None,
            prompt: None,
            tab_cwd_mismatch: None,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct WorkspaceRow {
    pub id: String,
    pub name: String,
    pub current: bool,
    pub sessions: Vec<SessionRow>,
}

/// JS `s.slice(0, n)` on characters.
fn head(s: &str, n: usize) -> String {
    s.chars().take(n).collect()
}

/// Whether the session found by the tab's title gives way to the one the tab's own Claude says it is on.
fn title_overruled(by_title: Option<&str>, exact: Option<&str>) -> bool {
    matches!((by_title, exact), (Some(t), Some(e)) if t != e)
}

/// What a tab's screen says, corrected by the Claude under the tab's own shell. A tab nobody has shown can keep its last
/// mid-turn screen for good (Tabby on Windows), and the Claude in it knows better. `says_idle` is [`registered_idle`].
pub fn status_now(on_screen: SessionStatus, claude: Option<&TabProc>, says_idle: &dyn Fn(u32) -> bool) -> SessionStatus {
    let settled = || claude.is_some_and(|tp| tp.via == ProcMatchVia::ShellPid && says_idle(tp.proc.pid));
    if on_screen == SessionStatus::Active && settled() {
        SessionStatus::Idle
    } else {
        on_screen
    }
}

/// Build the `sessions --json` view of every terminal tab.
///
/// `proc_rows` is the process table, or `None` when there is none to read (then no argv fallback happens and no pids
/// are reported — the transcript answers alone, exactly as before).
pub fn collect_session_rows(adapter: &dyn TerminalAdapter, proc_rows: Option<&[ProcRow]>) -> anyhow::Result<Vec<WorkspaceRow>> {
    let says_idle = |pid| registered_idle(pid, None, now_ms());
    collect_session_rows_with(adapter, proc_rows, &read_codex_sessions(None), &|pid| registered_session_of(pid, None), &says_idle)
}

pub(crate) fn collect_session_rows_with(
    adapter: &dyn TerminalAdapter,
    proc_rows: Option<&[ProcRow]>,
    codex_sessions: &[CodexSession],
    registered: &dyn Fn(u32) -> Option<String>,
    says_idle: &dyn Fn(u32) -> bool,
) -> anyhow::Result<Vec<WorkspaceRow>> {
    let data = adapter.get_all_data()?;
    let (tabs_by_id, tab_names) = (&data.tabs_by_id, &data.tab_names);
    let current_tab = adapter.current_tab_id()?;
    let current_ws = adapter.current_workspace_id()?;

    let term_of = |tab_id: &str| tabs_by_id.get(tab_id).and_then(|blocks| blocks.iter().find(|b| b.view == "term"));
    let procs_by_tab = match proc_rows {
        Some(rows) => {
            let tabs: Vec<ProcTab> = data
                .tab_order
                .iter()
                .filter_map(|tab_id| {
                    let term = term_of(tab_id)?;
                    Some(ProcTab {
                        tab_id: tab_id.clone(),
                        name: tab_names.get(tab_id).cloned().unwrap_or_else(|| head(tab_id, 8)),
                        shell_pid: term.shell_pid,
                        cwd: None,
                    })
                })
                .collect();
            match_tabs_to_claude(&tabs, rows)
        }
        None => HashMap::new(),
    };
    let codex_tabs: Vec<ProcTab> = data
        .tab_order
        .iter()
        .filter_map(|tab_id| {
            let b = term_of(tab_id)?;
            Some(ProcTab {
                tab_id: tab_id.clone(),
                name: tab_names.get(tab_id).cloned().unwrap_or_default(),
                shell_pid: b.shell_pid,
                cwd: b.meta_get("cmd:cwd").map(str::to_string),
            })
        })
        .collect();
    let codex = match_codex_tabs(&codex_tabs, proc_rows.unwrap_or(&[]), codex_sessions);
    let suspended = suspended_tabs_in(adapter, &data, proc_rows);
    let gone = gone_tabs(adapter, &data, proc_rows);

    let mut out: Vec<WorkspaceRow> = Vec::new();

    for wsp in &data.workspaces {
        let ws = &wsp.workspacedata;
        let tab_ids: Vec<&String> = ws.tabids.iter().filter(|t| tabs_by_id.contains_key(*t)).collect();
        if tab_ids.is_empty() {
            continue;
        }

        let mut ws_row = WorkspaceRow { id: ws.oid.clone(), name: ws.name.clone(), current: ws.oid == current_ws, sessions: Vec::new() };

        for tab_id in tab_ids {
            let Some(b) = term_of(tab_id) else { continue };
            let tab_name = tab_names.get(tab_id).cloned().unwrap_or_else(|| head(tab_id, 8));
            let cwd = b.meta_get("cmd:cwd").unwrap_or("").to_string();
            // One read, three answers — see BUFFER_ROWS.
            let mut buffer = adapter.scrollback(&b.blockid, BUFFER_ROWS);
            let susp = suspended.get(tab_id);
            let cx = codex.get(tab_id);
            let engine = susp.and_then(|s| s.record.engine).unwrap_or(if cx.is_some() { Engine::Codex } else { Engine::Claude });
            if engine == Engine::Codex && susp.is_none() && adapter.implements(AdapterMethod::ScreenText) {
                // An empty or missing screen retains the stream evidence.
                if let Some(Some(screen)) = adapter.screen_text(&b.blockid) {
                    if !screen.is_empty() {
                        buffer = screen;
                    }
                }
            }
            let claude = procs_by_tab.get(tab_id).filter(|_| engine == Engine::Claude);
            let on_screen = status_now(classify_terminal_buffer(&buffer), claude, says_idle);
            // The registry/process verdict wins. A marker on screen that they contradict is a stale screen: the tab
            // is the shell it now is.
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
            let last_line = buffer.split('\n').map(str::trim).filter(|l| !l.is_empty()).last().unwrap_or("").to_string();

            // Worktree-aware resolution: returns the session id AND the directory Claude must launch from to resume
            // it. For a --worktree tab that dir is the worktree path (not the repo-root shell cwd), so the emitted
            // manifest round-trips through `restore` and resumes the right session.
            let mut session_id: Option<String> = None;
            let mut session_dir = cwd.clone();
            let mut source: Option<SessionSource> = None;
            // Which Claude account the session belongs to. Emitted so the manifest round-trips: a session living in a
            // backend's own CLAUDE_CONFIG_DIR can't be resumed without it.
            let mut backend: Option<String> = None;
            let mut config_dir: Option<String> = None;
            // The failure is captured rather than swallowed: a lookup that threw is reported as `lookup-failed`,
            // which is not the same answer as "this tab has no session" and must not be flattened into it.
            let mut lookup_error: Option<String> = None;
            // The tab's own cwd, when the session's transcript places it elsewhere.
            let mut tab_cwd_mismatch: Option<String> = None;
            if let Some(s) = susp.filter(|s| !s.record.session_id.is_empty()) {
                // The registry names the session exactly; no title search needed, and the placeholder's cwd may not be
                // where the session resumes.
                session_id = Some(s.record.session_id.clone());
                session_dir = if s.record.dir.is_empty() { cwd.clone() } else { s.record.dir.clone() };
                backend = s.record.backend.clone();
                config_dir = s.record.config_dir.clone();
                source = Some(SessionSource::Suspended);
            } else if engine == Engine::Codex {
                session_id = cx.and_then(|c| c.id.clone());
                session_dir = [
                    cx.and_then(|c| c.proc.cwd.clone()).unwrap_or_default(),
                    cwd.clone(),
                    cx.and_then(|c| c.session.as_ref().map(|s| s.cwd.clone())).unwrap_or_default(),
                ]
                .into_iter()
                .find(|d| !d.is_empty())
                .unwrap_or_default();
                if session_id.is_some() {
                    let from_transcript = cx.is_some_and(|c| c.session.is_some() && codex_resume_id(&c.proc.command).is_none());
                    source = Some(if from_transcript { SessionSource::Transcript } else { SessionSource::Argv });
                }
            } else if !cwd.is_empty() {
                match resolve_tab_session(&cwd, &tab_name, &ConfigDirScope::All) {
                    Ok(Some(resolved)) => {
                        session_id = Some(resolved.id);
                        session_dir = resolved.dir;
                        backend = resolved.origin.backend;
                        config_dir = resolved.origin.config_dir;
                        source = Some(SessionSource::Transcript);
                    }
                    Ok(None) => {}
                    Err(e) => lookup_error = Some(e.to_string()),
                }
            }

            // Ask the process too. A live Claude names its session exactly — in Claude Code's registry, or in its
            // `--resume` — and the title search has three measured blind spots: a renamed worktree (the transcript
            // sits under the old slug), an on-disk title that no longer matches the tab, and two tabs of one name in
            // one folder, which it gives the same session. The registry therefore overrules the title; argv, which
            // `/clear` makes stale, only fills in. Only the id is taken; the name stays the tab's.
            let tab_proc = procs_by_tab.get(tab_id);
            let exact = tab_proc.filter(|_| susp.is_none() && engine == Engine::Claude).and_then(|tp| exact_session_of(tp, registered));
            if title_overruled(session_id.as_deref(), exact.as_deref()) {
                session_id = None;
                session_dir = cwd.clone();
            }
            if let (None, Some(tp)) = (&session_id, tab_proc) {
                if let Some(live) = live_session_of(&tp.proc, registered) {
                    session_id = Some(live.id.clone());
                    source = Some(match live.via {
                        crate::core::claude_procs::LiveVia::Registry => SessionSource::Registry,
                        crate::core::claude_procs::LiveVia::Argv => SessionSource::Argv,
                    });
                    let located = locate_transcript_file(&live.id, &ConfigDirScope::All).ok().flatten();
                    backend = located.as_ref().and_then(|l| l.origin.backend.clone());
                    config_dir = located.as_ref().and_then(|l| l.origin.config_dir.clone());
                    lookup_error = None;
                    // The id no longer came from this tab's directory, so neither should the dir: take the
                    // transcript's, and say so when the tab disagrees.
                    if let Some(where_) = session_dir_from_transcript(located.as_ref().map(|l| l.file.as_str()), Some(&cwd)) {
                        session_dir = where_.dir;
                        if let Some(o) = where_.overruled {
                            tab_cwd_mismatch = Some(o);
                        }
                    }
                }
            }

            // A listing must not fail on one unreadable transcript (the readers answer `None`).
            let context = session_id.as_deref().and_then(|id| {
                if engine == Engine::Codex {
                    let file = cx.and_then(|c| c.session.clone()).or_else(|| codex_sessions.iter().find(|s| s.id == id).cloned())?.file;
                    codex_context_usage(&file)
                } else {
                    let file = locate_transcript_file(id, &ConfigDirScope::All).ok().flatten()?.file;
                    claude_context_usage(&file)
                }
            });

            let lookup = classify_session_lookup(&cwd, session_id.is_some(), lookup_error.as_deref(), || {
                if engine == Engine::Codex {
                    codex_sessions.iter().filter(|s| s.cwd == session_dir).count()
                } else {
                    count_sessions_in_dir(&cwd, &ConfigDirScope::All)
                }
            });

            // Only where an agent's input box can be on screen: one screen read per tab, and a shell or a suspended
            // tab has no box to read.
            let draft = if status == SessionStatus::Idle || status == SessionStatus::Active { adapter.input_draft(&b.blockid) } else { None };
            let prompt = match draft {
                Some(DraftState::Draft { text, suggestion }) => Some(PromptView { typed: text, suggestion }),
                Some(DraftState::Empty { suggestion }) => Some(PromptView { typed: String::new(), suggestion }),
                _ => None,
            };

            ws_row.sessions.push(SessionRow {
                engine: Some(engine),
                codex_pid: cx.map(|c| c.proc.pid),
                block_id: b.blockid.clone(),
                tab_id: tab_id.clone(),
                name: tab_name,
                cwd: session_dir,
                current: *tab_id == current_tab,
                status: status.as_str().to_string(),
                last_line: head(&last_line, 200),
                session_id,
                session_lookup: lookup.status,
                session_source: source,
                sessions_in_dir: lookup.sessions_in_dir,
                session_lookup_error: lookup.detail,
                color: b.color.clone(),
                permission_mode: permission_mode.map(|m| m.as_str().to_string()),
                backend: backend.filter(|b| !b.is_empty()),
                config_dir: config_dir.filter(|c| !c.is_empty()),
                claude_pid: tab_proc.map(|t| t.proc.pid),
                claude_pid_via: tab_proc.map(|t| t.via),
                suspended_at: susp.map(|s| s.record.suspended_at.clone()).filter(|s| !s.is_empty()),
                suspended_dormant: susp.is_some_and(|s| s.dormant).then_some(true),
                context,
                prompt,
                tab_cwd_mismatch,
            });
        }

        out.push(ws_row);
    }

    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::core::suspend_ops::test_support::{isolate_state, ScreenAdapter};
    use crate::types::{AllData, Block, Workspace, WorkspaceData};

    const A: &str = "11111111-1111-1111-1111-111111111111";

    // From codex-parity.test.ts.
    #[test]
    fn codex_status_uses_the_current_screen_instead_of_stale_pty_busy_redraws() {
        isolate_state();
        let block = Block {
            tabid: "t".into(),
            blockid: "b".into(),
            view: "term".into(),
            shell_pid: Some(10),
            meta: Some(HashMap::from([("cmd:cwd".to_string(), "/tmp".to_string())])),
            ..Default::default()
        };
        let data = AllData {
            blocks: vec![block.clone()],
            tabs_by_id: HashMap::from([("t".to_string(), vec![block])]),
            tab_order: vec!["t".into()],
            tab_names: HashMap::from([("t".to_string(), "codex".to_string())]),
            workspaces: vec![Workspace {
                workspacedata: WorkspaceData { oid: "w".into(), name: "w".into(), tabids: vec!["t".into()] },
                windowid: String::new(),
            }],
        };
        let adapter = ScreenAdapter {
            screen: Some(">_ OpenAI Codex\nWorked for 2s\n› Ask Codex to do anything".into()),
            data: Some(data),
            ..ScreenAdapter::scrollback(">_ OpenAI Codex\n• Working (1s • esc to interrupt)")
        };
        let rows = [ProcRow { pid: 10, ppid: 1, command: format!("codex resume {A}"), ..Default::default() }];
        let ws = collect_session_rows_with(&adapter, Some(&rows), &[], &|_| None, &|_| false).unwrap();
        assert_eq!(ws[0].sessions[0].engine, Some(Engine::Codex));
        assert_eq!(ws[0].sessions[0].status, "idle");
    }

    /// Two tabs named `three` in one folder, each running its own Claude (pids 11 and 21).
    fn same_name_fleet() -> AllData {
        let tab = |id: &str, shell: Option<u32>| Block {
            tabid: id.into(),
            blockid: format!("b-{id}"),
            view: "term".into(),
            shell_pid: shell,
            ..Default::default()
        };
        let blocks = vec![tab("one", Some(10)), tab("two", Some(20))];
        AllData {
            tabs_by_id: blocks.iter().map(|b| (b.tabid.clone(), vec![b.clone()])).collect(),
            tab_order: blocks.iter().map(|b| b.tabid.clone()).collect(),
            tab_names: blocks.iter().map(|b| (b.tabid.clone(), "three".to_string())).collect(),
            workspaces: vec![Workspace {
                workspacedata: WorkspaceData { oid: "w".into(), name: "w".into(), tabids: blocks.iter().map(|b| b.tabid.clone()).collect() },
                windowid: String::new(),
            }],
            blocks,
        }
    }

    #[test]
    fn two_tabs_of_one_name_in_one_folder_each_get_their_own_session() {
        const B: &str = "22222222-2222-2222-2222-222222222222";
        isolate_state();
        let adapter = ScreenAdapter { data: Some(same_name_fleet()), ..ScreenAdapter::scrollback("") };
        let row = |pid, ppid, command: &str| ProcRow { pid, ppid, command: command.into(), ..Default::default() };
        let rows = [row(10, 1, "-zsh"), row(11, 10, "claude --name three"), row(20, 1, "-zsh"), row(21, 20, "claude --name three")];
        let reg = |pid: u32| match pid {
            11 => Some(A.to_string()),
            21 => Some(B.to_string()),
            _ => None,
        };
        let ws = collect_session_rows_with(&adapter, Some(&rows), &[], &reg, &|_| false).unwrap();
        let ids: Vec<_> = ws[0].sessions.iter().map(|s| (s.session_id.as_deref(), s.session_source)).collect();
        assert_eq!(ids, vec![(Some(A), Some(SessionSource::Registry)), (Some(B), Some(SessionSource::Registry))]);
        // The search by title finds the newest of the two, B, for both tabs.
        assert!(title_overruled(Some(B), Some(A)));
        assert!(!title_overruled(Some(B), Some(B)));
        assert!(!title_overruled(Some(B), None));
        assert!(!title_overruled(None, Some(A)));
    }

    #[test]
    fn a_stale_mid_turn_screen_gives_way_to_a_claude_that_says_it_is_idle() {
        isolate_state();
        let adapter = ScreenAdapter { data: Some(same_name_fleet()), ..ScreenAdapter::scrollback("❯ hello ✻ Thundering… · esc to interrupt") };
        let row = |pid, ppid, command: &str| ProcRow { pid, ppid, command: command.into(), ..Default::default() };
        let rows = [row(10, 1, "-zsh"), row(11, 10, "claude --name three"), row(20, 1, "-zsh"), row(21, 20, "claude --name three")];
        let ws = collect_session_rows_with(&adapter, Some(&rows), &[], &|_| None, &|pid| pid == 11).unwrap();
        assert_eq!(ws[0].sessions.iter().map(|s| s.status.as_str()).collect::<Vec<_>>(), vec!["idle", "active"]);
    }

    #[test]
    fn a_row_serialises_with_the_ts_field_names() {
        let mut r = SessionRow::new("b", "t", "n", "/w", "idle", SessionLookup::NotFound);
        r.claude_pid_via = Some(ProcMatchVia::ShellPid);
        r.color = Some(None);
        r.session_source = Some(SessionSource::Argv);
        let v = serde_json::to_value(&r).unwrap();
        assert_eq!(v["claude_pid_via"], "shell-pid");
        assert_eq!(v["session_lookup"], "not-found");
        assert_eq!(v["session_source"], "argv");
        assert!(v["color"].is_null() && v.get("color").is_some());
        assert!(v.get("engine").is_none());
        assert!(v["session_id"].is_null());
    }
}
