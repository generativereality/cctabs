//! Port of `src/commands/suspend.ts`: `suspend` (stop the agent in a tab and leave a placeholder that knows its
//! session) and `wake` (bring it back). [`wake_in_place`] is shared with `resume`.
//!
//! The TS had no test file. The per-tab checks `suspend` runs before it stops anything are pulled out into
//! [`check_row`] so they can be tested without a terminal.

use std::collections::HashMap;
use std::path::Path;

use crate::cli::{Arg, Command, Ctx};
use crate::core::adapter::{require_adapter, TerminalAdapter};
use crate::core::claude_procs::{claude_procs_of, launched_session_of, live_session_pids, no_process_list, own_claude_proc, read_process_table, ClaudeProc, ProcMatchVia};
use crate::core::codex::Engine;
use crate::core::colors::resolve_tab_color;
use crate::core::session_rows::{collect_session_rows, SessionRow, SessionSource};
use crate::core::suspend_ops::{placeholder_shell_or_throw, report_wake, revive_dormant, suspend_tab, suspended_tabs_in, wake_suspended_tab, SuspendInput, WakeTarget};
use crate::core::tab_target::{resolve_tab_target, TabTargetResult};
use crate::log;
use crate::types::{AllData, PermissionMode};

/// `TAB_COLOR_NAMES.join(', ')` baked into the description (a test keeps them in step).
const COLOR_DESCRIPTION: &str = "Recolour the tab while it is suspended: blue, green, orange, purple, red, yellow, none or a hex value. Its own colour comes back when cctabs wakes it.";

pub const SUSPEND: Command = Command {
    name: "suspend",
    description: "Stop the agent in a tab and leave a placeholder that knows its session. The tab keeps its name and place; it wakes on Enter, on `cctabs resume`/`wake`, or when `cctabs send` targets it. A suspended tab is NOT on remote control (claude.ai / the phone) until woken.",
    args: &[
        Arg::boolean("force", "Suspend even if a turn is in flight (the turn is lost)"),
        Arg::string("color", COLOR_DESCRIPTION).short('c'),
    ],
    run: run_suspend,
};

pub const WAKE: Command = Command {
    name: "wake",
    description: "Wake a suspended tab and wait until Claude is at a ready prompt (answering the folder-trust dialog and resume picker on the way).",
    args: &[Arg::number("timeout", "Seconds to wait for a ready prompt (default: 120)")],
    run: run_wake,
};

fn short8(s: &str) -> String {
    s.chars().take(8).collect()
}

/// What `suspend` decides about one tab before touching it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum RowVerdict {
    /// Already suspended: an info line, not a failure.
    AlreadySuspended,
    Fail(String),
    /// Go ahead, stopping this process (`None`: the tab is already at a shell).
    Go(Option<u32>),
}

/// The checks `suspend` runs on one tab, in the TS order. `self_pid` is the Claude this runs under, if any; `procs` and
/// `live` come from the process table; `cwd_exists` is whether the row's directory is there.
pub(crate) fn check_row(
    row: &SessionRow,
    self_pid: Option<u32>,
    force: bool,
    procs: &[ClaudeProc],
    live: &HashMap<String, Vec<u32>>,
    cwd_exists: bool,
) -> RowVerdict {
    use RowVerdict::*;
    if row.status == "suspended" {
        return AlreadySuspended;
    }
    if row.current || (self_pid.is_some() && row.claude_pid == self_pid) {
        return Fail("that is this session — an agent cannot suspend itself".into());
    }
    if row.status == "gone" {
        return Fail(format!("its program has already ended, so there is nothing to suspend. Bring it back with `cctabs resume {}`", row.name));
    }
    let Some(session_id) = row.session_id.as_deref().filter(|s| !s.is_empty()) else {
        return Fail(format!(
            "no session resolved for \"{}\" ({}), so there would be nothing to wake into",
            row.name,
            row.session_lookup.as_str()
        ));
    };
    if row.status == "active" && !force {
        return Fail("a turn is in flight — suspending would lose it. Wait for it to finish, or pass --force".into());
    }
    if row.cwd.is_empty() || !cwd_exists {
        let shown = if row.cwd.is_empty() { "(none)" } else { row.cwd.as_str() };
        return Fail(format!("its directory {shown} is gone — a woken Claude could not start there"));
    }

    // Which process to stop. Exact ties only, the same rule as `restart`: a Claude under the tab's own shell, or one
    // launched on this session id.
    let mut claude_pid = row.codex_pid;
    if row.claude_pid.is_some() && row.claude_pid_via == Some(ProcMatchVia::ShellPid) {
        // The registry says which session it is on now; argv only which one it was started on, before any `/clear`.
        let launched = procs.iter().find(|p| Some(p.pid) == row.claude_pid && row.session_source != Some(SessionSource::Registry));
        let launched_id = launched.and_then(launched_session_of);
        if let Some(lid) = launched_id.filter(|l| !l.is_empty() && l != session_id) {
            return Fail(format!(
                "the Claude in this tab was launched on {}… but the tab resolves to {}… — not guessing which to keep",
                short8(&lid),
                short8(session_id)
            ));
        }
        claude_pid = row.claude_pid;
    } else if row.engine != Some(Engine::Codex) {
        let by_id = live.get(session_id).cloned().unwrap_or_default();
        if by_id.len() > 1 {
            return Fail(format!(
                "{} Claude processes are running session {}… — close the extra first",
                by_id.len(),
                short8(session_id)
            ));
        }
        claude_pid = by_id.first().copied();
    }
    if claude_pid.is_none() && (row.status == "idle" || row.status == "active" || row.claude_pid.is_some()) {
        return Fail("Claude is running here but cannot be tied to a process exactly (on Tabby, update its plugin for `stable-pid`), so it is left alone".into());
    }
    if claude_pid.is_none() && row.status == "unreadable" {
        return Fail("no Claude and no readable shell in this tab — close it and use `cctabs new <name> --resume <id> --suspended`".into());
    }
    Go(claude_pid)
}

fn run_suspend(ctx: &Ctx) -> anyhow::Result<()> {
    let queries: Vec<String> = ctx.positionals.iter().skip(1).cloned().collect();
    if queries.is_empty() {
        log::fail("Usage: cctabs suspend <tab> [<tab>…]");
    }
    let force = ctx.flag("force");

    let mut suspended_color: Option<Option<String>> = None;
    let checked = (|| -> anyhow::Result<()> {
        if let Some(c) = ctx.str("color") {
            suspended_color = Some(resolve_tab_color(c)?);
        }
        placeholder_shell_or_throw()?;
        Ok(())
    })();
    if let Err(e) = checked {
        log::fail(e.to_string());
    }

    let Some(proc_rows) = read_process_table() else {
        log::fail(format!("suspend needs a process table (`ps`) to stop the right Claude and to confirm the placeholder started: {}.", no_process_list()));
    };
    let self_pid = own_claude_proc(&proc_rows, std::process::id()).map(|p| p.pid);
    let adapter = require_adapter();
    let data = adapter.get_all_data()?;
    let rows: Vec<SessionRow> =
        collect_session_rows(adapter.as_ref(), Some(&proc_rows))?.into_iter().flat_map(|w| w.sessions).collect();
    let live = live_session_pids(&proc_rows);
    let procs = claude_procs_of(&proc_rows);

    let mut failed = 0;
    for query in &queries {
        let mut fail = |msg: &str| {
            log::error(format!("{query}: {msg}"));
            failed += 1;
        };

        let target = match resolve_tab_target(adapter.as_ref(), query, &data.tabs_by_id, &data.tab_order, &data.tab_names)? {
            TabTargetResult::Ok(t) => t,
            TabTargetResult::Err { message, lines } => {
                fail(&message);
                for l in lines.unwrap_or_default() {
                    log::log(l);
                }
                continue;
            }
        };
        let Some(row) = rows.iter().find(|r| Some(&r.tab_id) == target.tab_id.as_ref()) else {
            fail("not a terminal tab cctabs can see");
            continue;
        };

        let cwd_exists = !row.cwd.is_empty() && Path::new(&row.cwd).exists();
        let claude_pid = match check_row(row, self_pid, force, &procs, &live, cwd_exists) {
            RowVerdict::AlreadySuspended => {
                log::info(format!("\"{}\" is already suspended.", row.name));
                continue;
            }
            RowVerdict::Fail(m) => {
                fail(&m);
                continue;
            }
            RowVerdict::Go(pid) => pid,
        };
        let session_id = row.session_id.clone().unwrap_or_default();

        let input = SuspendInput {
            engine: row.engine,
            tab_id: row.tab_id.clone(),
            block_id: row.block_id.clone(),
            name: row.name.clone(),
            session_id: session_id.clone(),
            dir: row.cwd.clone(),
            backend: row.backend.clone(),
            config_dir: row.config_dir.clone(),
            permission_mode: row.permission_mode.as_deref().and_then(PermissionMode::parse),
            color: row.color.clone(),
            claude_pid,
            suspended_color: suspended_color.clone(),
            kill_timeout_ms: None,
        };
        match suspend_tab(adapter.as_ref(), &input) {
            Ok(out) => log::success(format!(
                "⏸ \"{}\" suspended [{}] — session {}…{}",
                row.name,
                short8(&out.tab_id),
                short8(&session_id),
                if out.recreated { " (in a new tab under the same name)" } else { "" }
            )),
            Err(e) => fail(&e.to_string()),
        }
    }

    adapter.close_socket();
    if failed > 0 {
        std::process::exit(1);
    }
    Ok(())
}

fn run_wake(ctx: &Ctx) -> anyhow::Result<()> {
    let Some(query) = ctx.pos(1).filter(|q| !q.is_empty()) else {
        log::fail("Usage: cctabs wake <tab>");
    };
    let adapter = require_adapter();
    let data = adapter.get_all_data()?;
    let target = match resolve_tab_target(adapter.as_ref(), query, &data.tabs_by_id, &data.tab_order, &data.tab_names)? {
        TabTargetResult::Ok(t) => t,
        TabTargetResult::Err { message, lines } => {
            adapter.close_socket();
            log::error(message);
            for l in lines.unwrap_or_default() {
                log::log(l);
            }
            std::process::exit(1);
        }
    };
    let name = target.name.clone().unwrap_or_else(|| query.to_string());
    let susp = target
        .tab_id
        .as_ref()
        .and_then(|tid| suspended_tabs_in(adapter.as_ref(), &data, read_process_table().as_deref()).remove(tid));
    let Some(susp) = susp else {
        adapter.close_socket();
        log::info(format!("\"{name}\" is not suspended."));
        return Ok(());
    };
    let timeout_sec = ctx.num("timeout").unwrap_or(120.0);
    let wake = WakeTarget { block_id: target.block_id.clone(), tab_id: target.tab_id.clone().unwrap_or_default(), name, record: susp.record };
    let code = wake_in_place(adapter.as_ref(), wake, susp.dormant, &data, timeout_sec)?;
    adapter.close_socket();
    if code != 0 {
        std::process::exit(code);
    }
    Ok(())
}

/// Wake (reviving a dormant tab first) and report. Returns an exit code. `timeout_sec`: TS default 120.
pub fn wake_in_place(
    adapter: &dyn TerminalAdapter,
    mut target: WakeTarget,
    dormant: bool,
    data: &AllData,
    timeout_sec: f64,
) -> anyhow::Result<i32> {
    if target.record.session_id.is_empty() {
        log::error(format!(
            "\"{}\" shows the suspended marker, but cctabs has no record of its session. Press Enter in the tab to wake it.",
            target.name
        ));
        return Ok(1);
    }
    if dormant {
        match revive_dormant(adapter, &target, data) {
            Ok(t) => target = t,
            Err(e) => {
                log::error(format!("Could not wake \"{}\": {e}", target.name));
                return Ok(1);
            }
        }
    }
    let r = wake_suspended_tab(adapter, &target, Some((timeout_sec * 1000.0).max(0.0) as u64))?;
    if !r.ok {
        log::error(format!("Could not wake \"{}\": {}", target.name, r.detail));
        return Ok(1);
    }
    report_wake(&target.name, &r);
    Ok(0)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::cli::{parse, Parsed};
    use crate::core::colors::tab_color_names;
    use crate::core::session_lookup::SessionLookup;

    #[test]
    fn color_description_lists_the_palette() {
        assert_eq!(
            COLOR_DESCRIPTION,
            format!(
                "Recolour the tab while it is suspended: {} or a hex value. Its own colour comes back when cctabs wakes it.",
                tab_color_names().join(", ")
            )
        );
    }

    fn argv(a: &[&str]) -> Vec<String> {
        a.iter().map(|s| s.to_string()).collect()
    }

    #[test]
    fn parses_several_tabs_and_options() {
        let Parsed::Run(ctx) = parse("suspend", SUSPEND.args, &argv(&["suspend", "a", "b", "--force", "-c", "red"])) else { panic!() };
        assert_eq!(&ctx.positionals[1..], &["a".to_string(), "b".to_string()]);
        assert!(ctx.flag("force"));
        assert_eq!(ctx.str("color"), Some("red"));
        let Parsed::Run(ctx) = parse("wake", WAKE.args, &argv(&["wake", "a", "--timeout", "5"])) else { panic!() };
        assert_eq!(ctx.num("timeout"), Some(5.0));
    }

    const SID: &str = "11111111-2222-3333-4444-555555555555";

    fn row(status: &str) -> SessionRow {
        let mut r = SessionRow::new("b1", "t1", "api", "/tmp", status, SessionLookup::Found);
        r.session_id = Some(SID.into());
        r
    }

    fn check(r: &SessionRow) -> RowVerdict {
        check_row(r, None, false, &[], &HashMap::new(), true)
    }

    #[test]
    fn refuses_what_it_cannot_wake_or_must_not_stop() {
        assert_eq!(check(&row("suspended")), RowVerdict::AlreadySuspended);
        let mut me = row("idle");
        me.current = true;
        assert_eq!(check(&me), RowVerdict::Fail("that is this session — an agent cannot suspend itself".into()));
        let mut own = row("idle");
        own.claude_pid = Some(42);
        assert!(matches!(check_row(&own, Some(42), false, &[], &HashMap::new(), true), RowVerdict::Fail(m) if m.contains("cannot suspend itself")));
        let mut none = row("terminal");
        none.session_id = None;
        none.session_lookup = SessionLookup::NotFound;
        assert_eq!(
            check(&none),
            RowVerdict::Fail("no session resolved for \"api\" (not-found), so there would be nothing to wake into".into())
        );
        assert!(matches!(check(&row("active")), RowVerdict::Fail(m) if m.starts_with("a turn is in flight")));
        assert!(matches!(check_row(&row("terminal"), None, false, &[], &HashMap::new(), false), RowVerdict::Fail(m) if m == "its directory /tmp is gone — a woken Claude could not start there"));
    }

    #[test]
    fn picks_the_process_exactly_or_not_at_all() {
        // At a shell with nothing running: suspend in place.
        assert_eq!(check(&row("terminal")), RowVerdict::Go(None));
        // By session id: one process.
        let live: HashMap<String, Vec<u32>> = [(SID.to_string(), vec![7])].into();
        assert_eq!(check_row(&row("idle"), None, false, &[], &live, true), RowVerdict::Go(Some(7)));
        // Two processes on the session: refuse.
        let two: HashMap<String, Vec<u32>> = [(SID.to_string(), vec![7, 8])].into();
        assert!(matches!(check_row(&row("idle"), None, false, &[], &two, true), RowVerdict::Fail(m) if m.starts_with("2 Claude processes")));
        assert!(matches!(check(&row("gone")), RowVerdict::Fail(m) if m.contains("already ended")));
        // Idle but not tied to a process.
        assert!(matches!(check(&row("idle")), RowVerdict::Fail(m) if m.starts_with("Claude is running here")));
        assert!(matches!(check(&row("unreadable")), RowVerdict::Fail(m) if m.starts_with("no Claude and no readable shell")));
        // Under the tab's shell, launched on another session: refuse.
        let mut r = row("idle");
        r.claude_pid = Some(9);
        r.claude_pid_via = Some(ProcMatchVia::ShellPid);
        let other = ClaudeProc { pid: 9, resume_id: Some("99999999-0000".into()), ..Default::default() };
        assert!(matches!(check_row(&r, None, false, &[other], &HashMap::new(), true), RowVerdict::Fail(m) if m.contains("launched on 99999999…")));
        let same = ClaudeProc { pid: 9, resume_id: Some(SID.into()), ..Default::default() };
        assert_eq!(check_row(&r, None, false, &[same], &HashMap::new(), true), RowVerdict::Go(Some(9)));
        // It was launched there, and Claude's own registry says it has moved on to this one.
        r.session_source = Some(SessionSource::Registry);
        let other = ClaudeProc { pid: 9, resume_id: Some("99999999-0000".into()), ..Default::default() };
        assert_eq!(check_row(&r, None, false, &[other], &HashMap::new(), true), RowVerdict::Go(Some(9)));
        // A Codex tab stops its Codex.
        let mut c = row("idle");
        c.engine = Some(Engine::Codex);
        c.codex_pid = Some(11);
        assert_eq!(check(&c), RowVerdict::Go(Some(11)));
        // --force takes an active turn.
        assert_eq!(check_row(&row("active"), None, true, &[], &live, true), RowVerdict::Go(Some(7)));
    }
}
