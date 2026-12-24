//! Port of `src/core/suspend-ops.ts`: suspending a tab, waking it, and finding which tabs are suspended — the parts of
//! suspension that talk to a terminal and a process table (the pure parts are in `suspend.rs`).
//!
//! The TS wrapped the adapter in a `Proxy` to scope its scrollback to output newer than a wake; here that is
//! [`ScopedView`], an adapter that delegates everything else.

use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::LazyLock;
use std::time::{Duration, Instant};

use anyhow::{bail, Result};
use regex::Regex;

use crate::core::account_question::account_question;
use crate::core::adapter::{AdapterMethod, NewBlock, OpenTabOpts, PromptDelivery, TerminalAdapter, WorkspaceMatch};
use crate::core::orca_accounts::launch_env_for_session;
use crate::core::claude_procs::{live_session_pids, match_tabs_to_claude, read_process_table, ProcRow, ProcTab};
use crate::core::codex::{codex_ready, codex_trust_dialog, strip_ws, Engine};
use crate::core::codex_placeholder::cmd_codex_placeholder;
use crate::core::codex_sessions::{codex_live_session_pids, match_codex_tabs};
use crate::core::colors::{apply_tab_color, supports_tab_color};
use crate::core::config::{home_dir, load_config};
use crate::core::config_dirs::ConfigDirScope;
use crate::core::input_draft::DraftState;
use crate::core::open_session::{clear_startup_dialogs, confirm_resume_picker, read_tab, ResumePickerDeps, StartupDialogOpts};
use crate::core::session_status::{
    auto_mode_dialog_visible, claude_input_ready, mcp_approval_dialog_visible, suspend_marker_showing, trust_dialog_visible,
};
use crate::core::resume_report::{reports_resume, self_exe};
use crate::core::shell::{resolve_tab_shell, shell_quote_arg, tab_launch_argv, TabShell};
use crate::core::suspend::{
    match_suspended_tabs, placeholder_body, placeholder_sessions, read_records, record_path, remove_record,
    shell_can_host_placeholder, wake_nonce, write_record, PlaceholderSpec, SuspendRecord, SuspendTab, SuspendVia,
    SuspendedMatch,
};
use crate::core::tab_exit::{pid_alive, wait_for_tab_exit};
use crate::core::transcript::locate_transcript_file;
use crate::types::{AllData, Block, SessionStatus, Workspace};

fn sleep(ms: u64) {
    std::thread::sleep(Duration::from_millis(ms));
}

/// `new Date().toISOString()`.
fn now_iso() -> String {
    chrono::Utc::now().format("%Y-%m-%dT%H:%M:%S%.3fZ").to_string()
}

/// JS `String(n)` for a number of seconds that may have a fraction.
fn js_seconds(ms: u64) -> String {
    if ms % 1000 == 0 {
        (ms / 1000).to_string()
    } else {
        (ms as f64 / 1000.0).to_string()
    }
}

/// JS `s.slice(0, n)` on characters.
fn head(s: &str, n: usize) -> String {
    s.chars().take(n).collect()
}

fn format_size(bytes: u64) -> String {
    if bytes < 1024 {
        return format!("{bytes}B");
    }
    if bytes < 1024 * 1024 {
        return format!("{:.1}KB", bytes as f64 / 1024.0);
    }
    format!("{:.1}MB", bytes as f64 / (1024.0 * 1024.0))
}

/// Which tabs are suspended right now, keyed by tab id. `proc_rows` is `None` when there is no process table.
///
/// Also keeps the registry honest as a side effect, because every caller that looks is also the one best placed to
/// notice drift:
///   - a record found by name or by process under a NEW tab id (Tabby restarted) is re-pointed at that tab, so the
///     next lookup is exact;
///   - a record whose session a live Claude is now running was woken by hand without the placeholder's own `rm`
///     getting to it, and is dropped.
///
/// Records whose tab is simply absent are kept: that can be a closed window rather than a closed tab, and deleting on
/// absence would forget a fleet.
pub fn suspended_tabs_in(
    adapter: &dyn TerminalAdapter,
    data: &AllData,
    proc_rows: Option<&[ProcRow]>,
) -> HashMap<String, SuspendedMatch> {
    let records = read_records(None);
    struct Tab {
        tab: SuspendTab,
        block_id: String,
    }
    let tabs: Vec<Tab> = data
        .tab_order
        .iter()
        .filter_map(|tab_id| {
            let term = data.tabs_by_id.get(tab_id)?.iter().find(|b| b.view == "term")?;
            Some(Tab {
                tab: SuspendTab {
                    tab_id: tab_id.clone(),
                    name: data.tab_names.get(tab_id).cloned().unwrap_or_else(|| head(tab_id, 8)),
                    cwd: term.meta_get("cmd:cwd").map(str::to_string),
                    shell_pid: term.shell_pid,
                    shell_alive: term.shell_pid.map(pid_alive),
                    claude_running: false,
                },
                block_id: term.blockid.clone(),
            })
        })
        .collect();
    let proc_tabs = |with_cwd: bool| -> Vec<ProcTab> {
        tabs.iter()
            .map(|t| ProcTab {
                tab_id: t.tab.tab_id.clone(),
                name: t.tab.name.clone(),
                shell_pid: t.tab.shell_pid,
                cwd: if with_cwd { t.tab.cwd.clone() } else { None },
            })
            .collect()
    };
    let claude_by_tab = proc_rows.map(|rows| match_tabs_to_claude(&proc_tabs(false), rows)).unwrap_or_default();
    let codex_by_tab = match_codex_tabs(&proc_tabs(true), proc_rows.unwrap_or(&[]), &[]);
    let placeholders = proc_rows.map(placeholder_sessions);
    let block_of: HashMap<&str, &str> = tabs.iter().map(|t| (t.tab.tab_id.as_str(), t.block_id.as_str())).collect();

    let suspend_tabs: Vec<SuspendTab> = tabs
        .iter()
        .map(|t| SuspendTab {
            claude_running: claude_by_tab.contains_key(&t.tab.tab_id) || codex_by_tab.contains_key(&t.tab.tab_id),
            ..t.tab.clone()
        })
        .collect();
    let matched = match_suspended_tabs(&suspend_tabs, &records, placeholders.as_ref(), |tab_id| {
        suspend_marker_showing(&adapter.scrollback(block_of.get(tab_id).copied().unwrap_or(""), 20))
    });

    // -- heal the registry --
    for (tab_id, m) in &matched {
        if m.via == SuspendVia::Marker || m.record.session_id.is_empty() {
            continue;
        }
        if m.record.tab_id.as_deref() != Some(tab_id.as_str()) && !m.record.suspended_at.is_empty() {
            // Best effort.
            let _ = write_record(&SuspendRecord { tab_id: Some(tab_id.clone()), ..m.record.clone() }, None);
        }
    }
    if let Some(rows) = proc_rows {
        let live = live_session_pids(rows);
        for r in &records {
            let id = r.session_id.to_lowercase();
            let ph = placeholders.as_ref().and_then(|p| p.get(&id));
            if live.contains_key(&id) && ph.is_none_or(|p| p.woken) {
                remove_record(&r.session_id, None);
            }
        }
    }
    matched
}

/// The one-line summary the placeholder shows: transcript size and directory.
fn placeholder_detail(session_id: &str, dir: &str) -> String {
    let mut parts: Vec<String> = Vec::new();
    if let Ok(Some(located)) = locate_transcript_file(session_id, &ConfigDirScope::All) {
        // Size is decoration.
        if let Ok(meta) = std::fs::metadata(&located.file) {
            parts.push(format_size(meta.len()));
        }
    }
    parts.push(dir.replacen(&*home_dir().to_string_lossy(), "~", 1));
    parts.join(" · ")
}

/// Build the placeholder for a record, from the current config.
pub fn placeholder_spec_for(rec: &SuspendRecord) -> Result<PlaceholderSpec> {
    let launch = launch_env_for_session(rec.backend.as_deref(), rec.config_dir.as_deref(), Some(&rec.session_id));
    let dir = std::path::Path::new(&rec.dir);
    let config = load_config();
    Ok(PlaceholderSpec {
        engine: rec.engine,
        read_claude_md: dir.join("CLAUDE.md").exists() && !dir.join("AGENTS.md").exists(),
        session_id: rec.session_id.clone(),
        name: rec.name.clone(),
        dir: rec.dir.clone(),
        env: launch.env.unwrap_or_default(),
        model: launch.model,
        permission_mode: rec.permission_mode,
        extra_flags: if rec.engine == Some(Engine::Codex) { config.codex.flags } else { config.claude.flags },
        detail: Some(placeholder_detail(&rec.session_id, &rec.dir)),
        record_file: record_path(&rec.session_id, None)?,
        reporter: None,
    })
}

/// Refuse early, with a reason, on a shell that can't run the placeholder.
pub fn placeholder_shell_or_throw() -> Result<TabShell> {
    let shell = resolve_tab_shell();
    if !shell_can_host_placeholder(&shell) {
        bail!(
            "Suspended tabs need bash or zsh as the tab shell; this machine resolves to {}. Set CCTABS_SHELL to a bash or zsh to use them.",
            shell.command
        );
    }
    Ok(shell)
}

/// The placeholder line for this shell: the POSIX shell body, or cmd's Codex placeholder.
fn placeholder_line(shell: &TabShell, record: &SuspendRecord, reports: bool) -> Result<String> {
    let spec = PlaceholderSpec { reporter: reports.then(self_exe), ..placeholder_spec_for(record)? };
    if shell.posix {
        Ok(placeholder_body(&spec))
    } else {
        cmd_codex_placeholder(&spec)
    }
}

/// `cctabs __sleep <session>`: become the placeholder of a suspended session, in this terminal. What a suspended tab
/// reported to come back as (core/resume_report.rs). Returns only when it can't, leaving the shell it was started from.
pub fn run_sleep(session_id: &str) -> i32 {
    let rec = read_records(None).into_iter().find(|r| r.session_id.eq_ignore_ascii_case(session_id));
    let Some(rec) = rec else {
        eprintln!("cctabs: {session_id} is no longer suspended. `cctabs sessions` lists the tabs, `cctabs resume` opens one.");
        return 1;
    };
    let run = || -> Result<()> {
        let shell = placeholder_shell_or_throw()?;
        let args = tab_launch_argv(&shell, &placeholder_line(&shell, &rec, cfg!(unix))?);
        let mut cmd = std::process::Command::new(&shell.command);
        cmd.args(args);
        #[cfg(unix)]
        {
            use std::os::unix::process::CommandExt;
            Err(cmd.exec().into())
        }
        #[cfg(not(unix))]
        {
            cmd.status()?;
            Ok(())
        }
    };
    match run() {
        Ok(()) => 0,
        Err(e) => {
            eprintln!("cctabs: could not put {} back to sleep: {e}", rec.name);
            1
        }
    }
}

/// Open a new tab running the placeholder for `rec`, and register it. Returns the new tab id. `rec`'s `tab_id` and
/// `suspended_at` are ignored (the TS took them `Omit`ted). `color`: `None` leaves the colour alone.
pub fn open_placeholder_tab(
    adapter: &dyn TerminalAdapter,
    rec: &SuspendRecord,
    after_active: bool,
    color: Option<Option<String>>,
) -> Result<String> {
    open_placeholder_tab_in(adapter, rec, after_active, color, None)
}

/// [`open_placeholder_tab`] in a named workspace (see `OpenTabOpts::workspace`).
pub fn open_placeholder_tab_in(
    adapter: &dyn TerminalAdapter,
    rec: &SuspendRecord,
    after_active: bool,
    color: Option<Option<String>>,
    workspace: Option<&str>,
) -> Result<String> {
    if !adapter.implements(AdapterMethod::OpenTabDirect) {
        bail!("This terminal backend cannot open a tab with a command, which a placeholder needs.");
    }
    let shell = placeholder_shell_or_throw()?;
    let record = SuspendRecord { tab_id: None, suspended_at: now_iso(), ..rec.clone() };
    // Written before the tab exists, so a placeholder woken the instant it appears still has a record to delete.
    write_record(&record, None)?;
    let color = if color.is_some() && supports_tab_color(adapter) { color } else { None };
    let opened = (|| -> Result<NewBlock> {
        let opts = OpenTabOpts {
            cwd: rec.dir.clone(),
            title: rec.name.clone(),
            command: shell.command.clone(),
            args: tab_launch_argv(&shell, &placeholder_line(&shell, &record, reports_resume(adapter))?),
            after_active,
            color,
            background: false,
            workspace: workspace.map(String::from),
        };
        match adapter.open_tab_direct(&opts) {
            Some(r) => r,
            None => bail!("This terminal backend cannot open a tab with a command, which a placeholder needs."),
        }
    })();
    match opened {
        Ok(NewBlock { tab_id, .. }) => {
            write_record(&SuspendRecord { tab_id: Some(tab_id.clone()), ..record }, None)?;
            Ok(tab_id)
        }
        Err(e) => {
            remove_record(&rec.session_id, None);
            Err(e)
        }
    }
}

/// Replace the live shell in an existing tab with the placeholder, keeping the tab (and its id, position and colour).
///
/// Done with `exec`, so the tab's shell pid does not change and its argv becomes the placeholder's — which is what
/// lets `ps` identify it afterwards. The line starts with a space so shells set to ignore space-prefixed commands keep
/// it out of history, and ctrl-u first clears anything half-typed.
pub fn install_placeholder_in_shell(adapter: &dyn TerminalAdapter, block_id: &str, tab_id: &str, rec: &SuspendRecord) -> Result<()> {
    let shell = placeholder_shell_or_throw()?;
    let record = SuspendRecord { tab_id: Some(tab_id.to_string()), suspended_at: now_iso(), ..rec.clone() };
    write_record(&record, None)?;
    let line = placeholder_line(&shell, &record, reports_resume(adapter))?;
    if shell.posix {
        let argv: Vec<String> = std::iter::once(shell.command.clone()).chain(tab_launch_argv(&shell, &line)).collect();
        // One write, Enter included: a shell at its prompt runs a line that arrives with its newline however fast it
        // comes, and a lone trailing Enter is the write that went missing in an Orca pane on Windows (2026-11-04).
        let quoted: Vec<String> = argv.iter().map(|a| shell_quote_arg(a)).collect();
        adapter.send_input(block_id, &format!("\x15 exec {}\r", quoted.join(" ")))?;
        return Ok(());
    }
    // cmd's line editor clears with Escape; Ctrl-U becomes part of the command.
    adapter.send_input(block_id, "\x1b")?;
    sleep(100);
    adapter.send_input(block_id, &line)?;
    sleep(200);
    adapter.send_input(block_id, "\r")?;
    Ok(())
}

/// How long to wait for a placeholder to show in the process table. The waits return as soon as it does; 10-20s was
/// too short for Orca on Windows, which types a new pane's launch line 5-10s after its prompt (measured 2026-11-04).
pub const PLACEHOLDER_WAIT_MS: u64 = 45_000;

/// Wait until a placeholder is waiting for `session_id`, from the process table. `None` where there is no process
/// table to ask. (TS default `timeout_ms`: [`PLACEHOLDER_WAIT_MS`].)
pub fn wait_for_placeholder(session_id: &str, timeout_ms: u64) -> Option<bool> {
    let deadline = Instant::now() + Duration::from_millis(timeout_ms);
    loop {
        let rows = read_process_table()?;
        if placeholder_sessions(&rows).get(&session_id.to_lowercase()).is_some_and(|ph| !ph.woken) {
            return Some(true);
        }
        if Instant::now() >= deadline {
            return Some(false);
        }
        sleep(300);
    }
}

// ---------------------------------------------------------------------------
// suspend

#[derive(Debug, Clone, Default)]
pub struct SuspendInput {
    pub engine: Option<Engine>,
    pub tab_id: String,
    pub block_id: String,
    pub name: String,
    pub session_id: String,
    pub dir: String,
    pub backend: Option<String>,
    pub config_dir: Option<String>,
    pub permission_mode: Option<crate::types::PermissionMode>,
    /// The tab's colour now: `None` unknown, `Some(None)` none.
    pub color: Option<Option<String>>,
    /// The Claude to stop, or `None` when the tab is already at a shell.
    pub claude_pid: Option<u32>,
    /// Colour for the suspended tab (`None` leaves it alone).
    pub suspended_color: Option<Option<String>>,
    /// TS default 20 000.
    pub kill_timeout_ms: Option<u64>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SuspendOutcome {
    pub tab_id: String,
    pub recreated: bool,
}

/// Backend capability: put a suspended session into a NEW tab whose launch command is the placeholder, never by
/// typing it into an existing tab's shell.
///
/// Advertised by the Orca adapter on Windows. There, input typed into a pane while its process tree changes — Claude
/// exiting, the leftover login shell starting, an `exec` — is lost or arrives late (measured 2026-11-04, Orca 1.4.248
/// on Windows 11 ARM64): of several suspends typed into the shell, some left no placeholder and one placeholder was
/// woken at once by input that arrived after it. Placeholders started as a tab's launch command woke three out of
/// three.
pub const CAP_SUSPEND_BY_NEW_TAB: &str = "suspend-by-new-tab";

static PROMPT_END: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"[$%>#]$").unwrap());

/// Wait until the block's last visible line is a shell prompt (`$`, `%`, `>` or `#` at its end) that has SETTLED —
/// the same on two reads `settle_ms` apart — up to `timeout_ms`. Returns whether one was seen. A backend whose output
/// can't be read gets the old fixed wait. (TS defaults: 20 000 and 1500.)
///
/// Settled, because a prompt is drawn before the shell is reading: Git Bash in an Orca pane on Windows (2026-11-04)
/// printed `$` while its startup was still running, and a placeholder line typed the moment it appeared was dropped.
/// Typed 8s later the same line ran.
pub fn wait_for_shell_prompt(adapter: &dyn TerminalAdapter, block_id: &str, timeout_ms: u64, settle_ms: u64) -> bool {
    let start = Instant::now();
    let last_line = || -> Option<String> {
        let text = match adapter.screen_text(block_id) {
            Some(Some(s)) => s,
            _ => adapter.scrollback(block_id, 20),
        };
        text.split('\n').map(|l| l.trim_end().to_string()).filter(|l| !l.is_empty()).last()
    };
    let mut readable = false;
    sleep(500);
    while start.elapsed() < Duration::from_millis(timeout_ms) {
        let first = last_line();
        if first.is_some() {
            readable = true;
        }
        if let Some(f) = first.as_deref().filter(|f| PROMPT_END.is_match(f)) {
            sleep(settle_ms);
            if last_line().as_deref() == Some(f) {
                return true;
            }
            continue;
        }
        sleep(500);
    }
    if !readable {
        sleep(2000u64.saturating_sub(start.elapsed().as_millis() as u64));
    }
    false
}

/// `process.kill(pid, 'SIGTERM')`; an error (already gone) is ignored.
pub(crate) fn terminate(pid: u32) {
    #[cfg(unix)]
    if let Ok(p) = libc::pid_t::try_from(pid) {
        // SAFETY: sends SIGTERM to one pid.
        unsafe {
            libc::kill(p, libc::SIGTERM);
        }
    }
    #[cfg(windows)]
    {
        // What Node's `process.kill` does on Windows (libuv's uv_kill): TerminateProcess, exit code 1.
        type Handle = *mut core::ffi::c_void;
        #[link(name = "kernel32")]
        extern "system" {
            fn OpenProcess(access: u32, inherit: i32, pid: u32) -> Handle;
            fn TerminateProcess(h: Handle, code: u32) -> i32;
            fn CloseHandle(h: Handle) -> i32;
        }
        const PROCESS_TERMINATE: u32 = 0x0001;
        // SAFETY: plain Win32 calls on a handle we own and close.
        unsafe {
            let h = OpenProcess(PROCESS_TERMINATE, 0, pid);
            if !h.is_null() {
                TerminateProcess(h, 1);
                CloseHandle(h);
            }
        }
    }
}

/// Stop the Claude in a tab and leave the placeholder in its place.
///
/// The order is what keeps it recoverable: the registry record is written before anything is stopped, so a suspend
/// interrupted halfway leaves a record that `restore` and `sessions` can still act on, not a tab nobody can name.
pub fn suspend_tab(adapter: &dyn TerminalAdapter, s: &SuspendInput) -> Result<SuspendOutcome> {
    let shell = placeholder_shell_or_throw()?;
    if !shell.posix && s.engine != Some(Engine::Codex) {
        bail!("cmd.exe placeholders support Codex; use Git Bash for Claude");
    }
    let rec = SuspendRecord {
        engine: s.engine,
        session_id: s.session_id.clone(),
        name: s.name.clone(),
        dir: s.dir.clone(),
        backend: s.backend.clone(),
        config_dir: s.config_dir.clone(),
        permission_mode: s.permission_mode,
        // Only remember a colour to restore if we are about to change it.
        color: s.suspended_color.as_ref().map(|_| s.color.clone().flatten()),
        tab_id: None,
        suspended_at: String::new(),
    };
    write_record(&SuspendRecord { tab_id: Some(s.tab_id.clone()), suspended_at: now_iso(), ..rec.clone() }, None)?;

    if let Some(pid) = s.claude_pid {
        terminate(pid);
        let timeout = s.kill_timeout_ms.unwrap_or(20_000);
        let deadline = Instant::now() + Duration::from_millis(timeout);
        while pid_alive(pid) && Instant::now() < deadline {
            sleep(250);
        }
        if pid_alive(pid) {
            remove_record(&s.session_id, None);
            bail!("Claude (pid {pid}) did not exit within {}s — tab left as it was.", js_seconds(timeout));
        }
    }

    // A backend where typing into the tab's leftover shell is not dependable gets a NEW tab running the placeholder
    // as its launch command instead.
    let by_new_tab = adapter.backend_capabilities().is_some_and(|c| c.iter().any(|t| t == CAP_SUSPEND_BY_NEW_TAB));
    if s.claude_pid.is_some() && !by_new_tab {
        // Let the tab's launch line reach its trailing `exec $SHELL -l -i` and draw a prompt; the placeholder is typed
        // into that shell. Waited for on screen, not by the clock: a fixed 2s is the old behaviour, and too short
        // where a login shell starts slowly.
        wait_for_shell_prompt(adapter, &s.block_id, 20_000, 1500);
    }

    let mut still_there = adapter.blocks_list()?.iter().any(|b| b.tabid == s.tab_id);
    if still_there && by_new_tab {
        adapter.delete_block(&s.block_id)?;
        wait_for_tab_exit(adapter, &s.tab_id, None, 10_000, 250);
        still_there = false;
    }
    let mut tab_id = s.tab_id.clone();
    let mut recreated = false;
    if still_there {
        install_placeholder_in_shell(adapter, &s.block_id, &s.tab_id, &rec)?;
    } else {
        // The tab ran Claude as its only process (not a cctabs-launched tab) and closed with it — or the backend wants
        // a new tab (see by_new_tab). Put a placeholder tab back under the same name.
        let color = if s.suspended_color.is_some() { s.suspended_color.clone() } else { s.color.clone() };
        tab_id = open_placeholder_tab(adapter, &rec, by_new_tab, color)?;
        recreated = true;
    }

    if wait_for_placeholder(&s.session_id, PLACEHOLDER_WAIT_MS) == Some(false) {
        bail!(
            "Stopped Claude, but no placeholder for {}… appeared in the process table. The registry still has it, so `cctabs resume {}` or `cctabs restore` can bring it back.",
            head(&s.session_id, 8),
            s.name
        );
    }
    if let Some(color) = &s.suspended_color {
        if !recreated {
            apply_tab_color(adapter, &tab_id, color.as_deref())?;
        }
    }
    Ok(SuspendOutcome { tab_id, recreated })
}

// ---------------------------------------------------------------------------
// wake

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WakeTarget {
    pub block_id: String,
    pub tab_id: String,
    pub name: String,
    pub record: SuspendRecord,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum WakeReady {
    /// Claude's input was seen ready on screen.
    Confirmed,
    /// The process started but the tab's output can't be read, so readiness is a timed guess; a caller delivering a
    /// message must verify it against the transcript instead.
    Assumed,
}

impl WakeReady {
    pub fn as_str(&self) -> &'static str {
        match self {
            WakeReady::Confirmed => "confirmed",
            WakeReady::Assumed => "assumed",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WakeResult {
    pub ok: bool,
    pub ready: Option<WakeReady>,
    pub detail: String,
}

impl WakeResult {
    fn fail(detail: String) -> Self {
        WakeResult { ok: false, ready: None, detail }
    }
}

/// A view of the adapter whose scrollback starts at THIS wake's echo line.
///
/// A suspended tab's buffer still holds the Claude that ran there before — footer, mode pill, the lot — and every "is
/// Claude ready?" check in this codebase reads a tail. Without scoping, a tab whose placeholder printed only two lines
/// reads as ready before Claude has even started, and the dialogs below it are never looked for.
pub struct ScopedView<'a> {
    inner: &'a dyn TerminalAdapter,
    block_id: String,
    token: String,
    seen_once: AtomicBool,
}

impl<'a> ScopedView<'a> {
    pub fn new(inner: &'a dyn TerminalAdapter, block_id: &str, token: &str) -> Self {
        ScopedView { inner, block_id: block_id.to_string(), token: token.to_string(), seen_once: AtomicBool::new(false) }
    }
    /// The echo line has been seen.
    pub fn seen(&self) -> bool {
        self.seen_once.load(Ordering::SeqCst)
    }
}

impl TerminalAdapter for ScopedView<'_> {
    fn scrollback(&self, id: &str, n: usize) -> String {
        let full = self.inner.scrollback(id, 3000);
        let lines: Vec<&str> = full.split('\n').collect();
        let tail = || lines[lines.len().saturating_sub(n)..].join("\n");
        if id != self.block_id {
            return tail();
        }
        let at = lines.iter().rposition(|l| strip_ws(l).contains(&self.token));
        if at.is_some() {
            self.seen_once.store(true, Ordering::SeqCst);
        }
        match at {
            // The echo scrolled out of the ring under a large history repaint: by then everything left in the buffer
            // is newer than the wake, so the raw tail is safe to read.
            None => {
                if self.seen() {
                    tail()
                } else {
                    String::new()
                }
            }
            Some(at) => {
                let after = &lines[at + 1..];
                after[after.len().saturating_sub(n)..].join("\n")
            }
        }
    }
    fn get_all_data(&self) -> Result<AllData> {
        self.inner.get_all_data()
    }
    fn close_socket(&self) {
        self.inner.close_socket()
    }
    fn blocks_list(&self) -> Result<Vec<Block>> {
        self.inner.blocks_list()
    }
    fn confirm_scrollback_empty(&self, b: &str, attempts: u32, interval_ms: u64) -> bool {
        self.inner.confirm_scrollback_empty(b, attempts, interval_ms)
    }
    fn detect_session_status(&self, b: &str) -> Result<SessionStatus> {
        self.inner.detect_session_status(b)
    }
    fn delete_block(&self, b: &str) -> Result<()> {
        self.inner.delete_block(b)
    }
    fn new_tab(&self, w: Option<&str>) -> Result<bool> {
        self.inner.new_tab(w)
    }
    fn wait_for_new_block(&self, before: &std::collections::HashSet<String>, timeout_ms: u64) -> Result<Option<NewBlock>> {
        self.inner.wait_for_new_block(before, timeout_ms)
    }
    fn rename_tab(&self, t: &str, name: &str) -> Result<()> {
        self.inner.rename_tab(t, name)
    }
    fn send_input(&self, b: &str, text: &str) -> Result<serde_json::Value> {
        self.inner.send_input(b, text)
    }
    fn implements(&self, m: AdapterMethod) -> bool {
        self.inner.implements(m)
    }
    fn open_tab_direct(&self, o: &OpenTabOpts) -> Option<Result<NewBlock>> {
        self.inner.open_tab_direct(o)
    }
    fn reorder_tabs(&self, order: &[String]) -> Option<Result<()>> {
        self.inner.reorder_tabs(order)
    }
    fn set_tab_color(&self, t: &str, c: Option<&str>) -> Option<Result<()>> {
        self.inner.set_tab_color(t, c)
    }
    fn backend_capabilities(&self) -> Option<Vec<String>> {
        self.inner.backend_capabilities()
    }
    fn input_draft(&self, b: &str) -> Option<DraftState> {
        self.inner.input_draft(b)
    }
    fn confirm_draft(&self, b: &str, d: &DraftState) -> Option<Result<DraftState>> {
        self.inner.confirm_draft(b, d)
    }
    fn screen_text(&self, b: &str) -> Option<Option<String>> {
        self.inner.screen_text(b)
    }
    fn submit_prompt(&self, b: &str, text: &str, wait_sec: Option<u64>) -> Option<Result<Option<PromptDelivery>>> {
        self.inner.submit_prompt(b, text, wait_sec)
    }
    fn resolve_tab(&self, q: &str, ids: &[String], names: &HashMap<String, String>, exact: bool) -> Result<Vec<String>> {
        self.inner.resolve_tab(q, ids, names, exact)
    }
    fn resolve_block(&self, q: &str, blocks: &[Block]) -> Vec<Block> {
        self.inner.resolve_block(q, blocks)
    }
    fn resolve_workspace(&self, ws: &[Workspace], q: &str) -> Vec<WorkspaceMatch> {
        self.inner.resolve_workspace(ws, q)
    }
    fn current_tab_id(&self) -> Result<String> {
        self.inner.current_tab_id()
    }
    fn current_block_id(&self) -> Result<String> {
        self.inner.current_block_id()
    }
    fn current_workspace_id(&self) -> Result<String> {
        self.inner.current_workspace_id()
    }
}

fn picker_visible(s: &str) -> bool {
    let s = strip_ws(s).to_lowercase();
    s.contains("resumefromsummary") && s.contains("resumefullsession")
}

/// Wake a suspended tab and wait until Claude is at a ready prompt. (TS default `timeout_ms`: 120 000.)
///
/// The keypress is the easy part. What makes this worth a function is everything between the keypress and a usable
/// input box, each of which has already stranded a restored tab:
///
///   - the folder-trust dialog, whose FIRST option is now "No, exit" — answered by clear_startup_dialogs, which
///     locates Yes and verifies the cursor before pressing Enter;
///   - the auto-mode dialog;
///   - the resume picker for large or old sessions, where the answer must be the full session, not a summary —
///     confirm_resume_picker, reused as is;
///   - the MCP approval prompt, which is deliberately NOT answered: the wake fails and says so, instead of stalling
///     silently.
///
/// Readiness needs the footer seen twice in a row, in output newer than the wake. When the tab's output can't be read
/// at all, the process table is the only evidence: a Claude launched on this session. That is reported as `assumed`,
/// never as `confirmed`.
pub fn wake_suspended_tab(adapter: &dyn TerminalAdapter, t: &WakeTarget, timeout_ms: Option<u64>) -> Result<WakeResult> {
    let timeout_ms = timeout_ms.unwrap_or(120_000);
    let started = Instant::now();
    let elapsed_ms = || started.elapsed().as_millis() as u64;
    let deadline = started + Duration::from_millis(timeout_ms);
    let session_id = t.record.session_id.to_lowercase();
    let codex = t.record.engine == Some(Engine::Codex);
    let launched = || -> Option<bool> {
        let rows = read_process_table()?;
        let live = if codex { codex_live_session_pids(&rows) } else { live_session_pids(&rows) };
        Some(live.contains_key(&session_id))
    };

    let nonce = wake_nonce();
    // Match on "(nonce)" as the placeholder prints it — the bare nonce also appears in the tty's echo of what we
    // typed, before the wake happened.
    let token = format!("({nonce})");
    let view = ScopedView::new(adapter, &t.block_id, &token);

    // One write, Enter included. The placeholder is a shell `read`, which takes a line however fast it arrives — the
    // burst rule is Claude's input box, not this. Sent as two writes, the lone Enter was the part that went missing in
    // an Orca pane on Windows (2026-11-04): the nonce sat unsubmitted in the `read`, nothing woke, and the next wake
    // appended to it.
    adapter.send_input(&t.block_id, &format!("\x15{nonce}\r"))?;

    // -- 1. did the placeholder take the keypress? --
    let mut took = false;
    let mut nudged = false;
    while elapsed_ms() < 20_000 {
        sleep(400);
        view.scrollback(&t.block_id, 5);
        if view.seen() || launched() == Some(true) {
            took = true;
            break;
        }
        // Still waiting after 8s: one more Enter. If the line was lost, an empty line wakes the `read` all the same
        // (launched() is the evidence then); if it is merely slow, the Enter lands in a starting Claude's empty box,
        // where it does nothing.
        if !nudged && elapsed_ms() > 8000 {
            nudged = true;
            adapter.send_input(&t.block_id, "\r")?;
        }
    }
    if !took {
        let can_tell = launched().is_some();
        return Ok(WakeResult::fail(if can_tell {
            format!(
                "\"{}\" did not respond to the wake keypress within 20s — no Claude started for {}…. Open the tab to see what's in it.",
                t.name,
                head(&session_id, 8)
            )
        } else {
            format!("\"{}\" gave no sign of waking within 20s, and there's no process table to check.", t.name)
        }));
    }
    if !t.record.session_id.is_empty() {
        remove_record(&t.record.session_id, None);
    }
    // Restore the tab's own colour, if suspending had changed it. Cosmetic.
    if let Some(color) = &t.record.color {
        let _ = apply_tab_color(adapter, &t.tab_id, color.as_deref());
    }

    // -- 2. drive it to a ready prompt --
    let mut ready_streak = 0;
    let mut picker_handled = false;
    let mut dialog_passes = 0;
    while Instant::now() < deadline {
        // Codex redraws its placeholder by diffs, so the PTY log loses it. Only read the current screen after THIS
        // wake's nonce/process evidence. The same where a terminal shows only its screen: a Claude that took all of it
        // has wiped the nonce, and its process is the evidence.
        let by_process = !view.seen() && adapter.implements(AdapterMethod::ScreenText) && launched() == Some(true);
        let tail = if by_process || (codex && (view.seen() || launched() == Some(true))) {
            read_tab(adapter, &t.block_id, 60)
        } else {
            view.scrollback(&t.block_id, 60)
        };

        if tail.trim().is_empty() {
            // Nothing readable after the wake. Fall back on the process.
            if !view.seen() && launched() == Some(true) && elapsed_ms() > 15_000 {
                return Ok(WakeResult {
                    ok: true,
                    ready: Some(WakeReady::Assumed),
                    detail: "Claude started, but its output could not be read, so readiness was not confirmed on screen".into(),
                });
            }
            sleep(700);
            continue;
        }

        if codex {
            let trust = codex_trust_dialog(&tail);
            if trust.visible && trust.on_trust && dialog_passes < 1 {
                sleep(400);
                let current = codex_trust_dialog(&read_tab(adapter, &t.block_id, 60));
                if current.visible && current.on_trust {
                    adapter.send_input(&t.block_id, "\r")?;
                    dialog_passes += 1;
                }
            }
            if codex_ready(&tail) {
                ready_streak += 1;
                if ready_streak >= 3 {
                    return Ok(WakeResult { ok: true, ready: Some(WakeReady::Confirmed), detail: "Codex is at its prompt".into() });
                }
            } else {
                ready_streak = 0;
            }
            sleep(800);
            continue;
        }
        if account_question(&tail).is_some() {
            return Ok(WakeResult::fail(format!(
                "\"{}\" is waiting: its conversation belongs to another account than the one it is signed in to now. cctabs does not answer that one for you — open the tab and choose.",
                t.name
            )));
        }
        if mcp_approval_dialog_visible(&tail) {
            return Ok(WakeResult::fail(format!(
                "\"{}\" is waiting on an MCP server approval prompt. cctabs does not answer that one for you — open the tab and choose.",
                t.name
            )));
        }

        if claude_input_ready(&tail) {
            ready_streak += 1;
            if ready_streak >= 2 {
                return Ok(WakeResult { ok: true, ready: Some(WakeReady::Confirmed), detail: "Claude is at its prompt".into() });
            }
            sleep(800);
            continue;
        }
        ready_streak = 0;

        if (trust_dialog_visible(&tail) || auto_mode_dialog_visible(&tail)) && dialog_passes < 3 {
            dialog_passes += 1;
            // The session is being resumed in the directory it last ran in, so the folder is one the user already
            // trusted once.
            let cleared = clear_startup_dialogs(&view, &t.block_id, &StartupDialogOpts { trusted: true, dir: Some(t.record.dir.clone()), sleep: None })?;
            if !cleared {
                return Ok(WakeResult::fail(format!(
                    "\"{}\" is stuck on a startup dialog that could not be answered safely — open the tab and answer it (choose \"Yes, I trust this folder\").",
                    t.name
                )));
            }
            continue;
        }

        if picker_visible(&tail) && !picker_handled {
            picker_handled = true;
            confirm_resume_picker(&view, &t.block_id, &ResumePickerDeps { trusted: Some(true), dir: Some(t.record.dir.clone()), sleep: None })?;
            continue;
        }

        // Claude gone after the wake took: it quit (a "No" on some dialog, a bad flag, a missing directory). Report it
        // rather than waiting out the clock.
        if elapsed_ms() > 20_000 && launched() == Some(false) {
            let lines: Vec<&str> = tail.split('\n').map(str::trim).filter(|l| !l.is_empty()).collect();
            let last = lines[lines.len().saturating_sub(3)..].join(" ⏎ ");
            return Ok(WakeResult::fail(format!("Claude exited during the wake of \"{}\". Last output: {}", t.name, head(&last, 240))));
        }
        sleep(700);
    }

    Ok(WakeResult::fail(format!(
        "\"{}\" woke but Claude was not seen at a ready prompt within {}s. Open the tab to see what it's waiting on.",
        t.name,
        (timeout_ms as f64 / 1000.0).round() as u64
    )))
}

/// Put a placeholder back into a dormant suspended tab — registered, but with no placeholder process to wake —
/// keeping the tab's place in the bar.
///
/// The replacement is a new tab (a tab with no process has no shell to type into), moved into the old one's slot
/// before the old one is closed, so the bar never visibly reshuffles. Returns the new target.
pub fn revive_dormant(adapter: &dyn TerminalAdapter, t: &WakeTarget, data: &AllData) -> Result<WakeTarget> {
    let rec = &t.record;
    let tab_id = open_placeholder_tab(
        adapter,
        &SuspendRecord {
            // The TS left the engine out here, which revived a dormant Codex tab as a Claude placeholder.
            engine: rec.engine,
            session_id: rec.session_id.clone(),
            name: rec.name.clone(),
            dir: rec.dir.clone(),
            backend: rec.backend.clone(),
            config_dir: rec.config_dir.clone(),
            permission_mode: rec.permission_mode,
            color: rec.color.clone(),
            tab_id: None,
            suspended_at: String::new(),
        },
        false,
        None,
    )?;
    let order: Vec<String> = data
        .workspaces
        .iter()
        .flat_map(|w| w.workspacedata.tabids.iter())
        .map(|id| if *id == t.tab_id { tab_id.clone() } else { id.clone() })
        .collect();
    // Order is cosmetic.
    let _ = adapter.reorder_tabs(&order);
    for b in data.tabs_by_id.get(&t.tab_id).map(|v| v.as_slice()).unwrap_or(&[]) {
        adapter.delete_block(&b.blockid)?;
    }
    if wait_for_placeholder(&rec.session_id, PLACEHOLDER_WAIT_MS) != Some(true) {
        bail!("Recreated \"{}\" as a placeholder, but it did not come up.", rec.name);
    }
    let block = adapter.blocks_list()?.into_iter().find(|b| b.tabid == tab_id && b.view == "term");
    let Some(block) = block else { bail!("Recreated \"{}\", but its new tab has no terminal.", rec.name) };
    Ok(WakeTarget {
        tab_id: tab_id.clone(),
        block_id: block.blockid,
        name: t.name.clone(),
        record: SuspendRecord { tab_id: Some(tab_id), ..rec.clone() },
    })
}

/// Log line for a successful wake.
pub fn report_wake(name: &str, r: &WakeResult) {
    if r.ready == Some(WakeReady::Assumed) {
        crate::log::warn(format!("Woke \"{name}\" — {}", r.detail));
    } else {
        crate::log::success(format!("Woke \"{name}\" — {}", r.detail));
    }
}

/// Test doubles shared with `tab_agent` and `session_rows`.
#[cfg(test)]
pub(crate) mod test_support {
    use super::*;
    use std::sync::atomic::AtomicUsize;
    use std::sync::{Mutex, Once};

    /// Point the suspended-tab registry and the Codex identity store at an empty temp dir, so a test never reads or
    /// heals the real ones.
    pub fn isolate_state() {
        static ONCE: Once = Once::new();
        ONCE.call_once(|| {
            let dir = std::env::temp_dir().join(format!("cctabs-w4-test-{}", std::process::id()));
            std::env::set_var("CCTABS_SUSPENDED_DIR", dir.join("suspended"));
            std::env::set_var("CCTABS_CODEX_STATE_DIR", dir.join("codex"));
        });
    }

    type Text = Box<dyn Fn(&str) -> String + Send + Sync>;

    /// A fake adapter: scrollback computed from the last text sent, an optional screen, and the all-data answer.
    pub struct ScreenAdapter {
        /// Gets the last input that started with Ctrl-U, minus the Ctrl-U.
        pub scrollback: Text,
        pub screen: Option<String>,
        pub screens: AtomicUsize,
        pub last_wake: Mutex<String>,
        pub data: Option<AllData>,
    }

    impl ScreenAdapter {
        pub fn scrollback(text: &str) -> Self {
            let text = text.to_string();
            ScreenAdapter { scrollback: Box::new(move |_| text.clone()), screen: None, screens: AtomicUsize::new(0), last_wake: Mutex::new(String::new()), data: None }
        }
    }

    impl TerminalAdapter for ScreenAdapter {
        fn get_all_data(&self) -> Result<AllData> {
            Ok(self.data.clone().unwrap_or_default())
        }
        fn close_socket(&self) {}
        fn blocks_list(&self) -> Result<Vec<Block>> {
            Ok(self.data.as_ref().map(|d| d.blocks.clone()).unwrap_or_default())
        }
        fn scrollback(&self, _: &str, _: usize) -> String {
            (self.scrollback)(&self.last_wake.lock().unwrap())
        }
        fn confirm_scrollback_empty(&self, _: &str, _: u32, _: u64) -> bool {
            false
        }
        fn detect_session_status(&self, _: &str) -> Result<SessionStatus> {
            unimplemented!()
        }
        fn delete_block(&self, _: &str) -> Result<()> {
            unimplemented!()
        }
        fn new_tab(&self, _: Option<&str>) -> Result<bool> {
            unimplemented!()
        }
        fn wait_for_new_block(&self, _: &std::collections::HashSet<String>, _: u64) -> Result<Option<NewBlock>> {
            unimplemented!()
        }
        fn rename_tab(&self, _: &str, _: &str) -> Result<()> {
            unimplemented!()
        }
        fn send_input(&self, _: &str, text: &str) -> Result<serde_json::Value> {
            if let Some(rest) = text.strip_prefix('\x15') {
                *self.last_wake.lock().unwrap() = rest.to_string();
            }
            Ok(serde_json::Value::Null)
        }
        fn implements(&self, m: AdapterMethod) -> bool {
            m == AdapterMethod::ScreenText && self.screen.is_some()
        }
        fn screen_text(&self, _: &str) -> Option<Option<String>> {
            let s = self.screen.clone()?;
            self.screens.fetch_add(1, Ordering::SeqCst);
            Some(Some(s))
        }
        fn resolve_tab(&self, _: &str, _: &[String], _: &HashMap<String, String>, _: bool) -> Result<Vec<String>> {
            unimplemented!()
        }
        fn resolve_block(&self, _: &str, _: &[Block]) -> Vec<Block> {
            unimplemented!()
        }
        fn resolve_workspace(&self, _: &[Workspace], _: &str) -> Vec<WorkspaceMatch> {
            unimplemented!()
        }
        fn current_tab_id(&self) -> Result<String> {
            Ok(String::new())
        }
        fn current_block_id(&self) -> Result<String> {
            Ok(String::new())
        }
        fn current_workspace_id(&self) -> Result<String> {
            Ok(String::new())
        }
    }
}

#[cfg(test)]
mod tests {
    use super::test_support::*;
    use super::*;

    #[test]
    fn codex_wake_uses_current_screen_after_its_nonce_when_pty_redraws_omit_the_placeholder() {
        isolate_state();
        let adapter = ScreenAdapter {
            // The nonce as sent includes its Enter, as the TS fake kept it; the token match strips whitespace.
            scrollback: Box::new(|nonce| format!("▶ cctabs: resuming test ({nonce})\nWorked for 2s")),
            screen: Some("› Ask Codex to do anything".into()),
            ..ScreenAdapter::scrollback("")
        };
        let target = WakeTarget {
            name: "test".into(),
            block_id: "b".into(),
            tab_id: "t".into(),
            record: SuspendRecord {
                session_id: "00000000-0000-0000-0000-000000000000".into(),
                name: "test".into(),
                dir: "/tmp".into(),
                engine: Some(Engine::Codex),
                ..Default::default()
            },
        };
        let result = wake_suspended_tab(&adapter, &target, Some(4000)).unwrap();
        assert!(result.ok);
        assert_eq!(result.ready, Some(WakeReady::Confirmed));
        assert_eq!(adapter.screens.load(Ordering::SeqCst), 3);
    }

    #[test]
    fn scoped_view_reads_only_after_the_token() {
        let adapter = ScreenAdapter::scrollback("old footer\n▶ cctabs: resuming x (w1)\nnew line");
        let view = ScopedView::new(&adapter, "b", "(w1)");
        assert!(!view.seen());
        assert_eq!(view.scrollback("b", 5), "new line");
        assert!(view.seen());
        let other = ScreenAdapter::scrollback("a\nb");
        assert_eq!(ScopedView::new(&other, "b", "(w2)").scrollback("b", 5), "");
    }

    #[test]
    fn sizes_and_seconds_print_as_the_ts_did() {
        assert_eq!(format_size(10), "10B");
        assert_eq!(format_size(2048), "2.0KB");
        assert_eq!(format_size(3 * 1024 * 1024), "3.0MB");
        assert_eq!(js_seconds(20_000), "20");
        assert_eq!(js_seconds(2_500), "2.5");
    }
}
