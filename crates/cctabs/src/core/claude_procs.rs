//! Port of `src/core/claude-procs.ts`: the machine's running Claude Code processes, read from the process table.
//!
//! A second source of truth next to the transcripts, and for one question a better one: which session a running
//! Claude was launched to resume. The by-title transcript search misses a live session in two measured ways — its
//! worktree was renamed, so the transcript sits under the old project slug, or its last on-disk `customTitle` no
//! longer matches the tab — and in both cases the process's own `--resume <id>` still names it exactly.
//!
//! What argv does NOT give reliably is the tab name. `--name` is a spawn-time snapshot: rename the tab afterwards and
//! the process keeps the old name, so a manifest built from argv names lists one session twice under two names. That
//! happened, and restore then spawned a second Claude onto a live session. So: the id comes from argv, the name
//! always comes from the tab list.
//!
//! Nor is `--resume` infallible — a `/clear` inside the session starts a new id the argv never learns about. That is
//! why argv is a fallback for an id the transcripts could not resolve, never an override of one they did.

use std::collections::{HashMap, HashSet, VecDeque};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{LazyLock, Once};
use std::time::Duration;

use regex::Regex;
use serde_json::Value;

use crate::core::codex::{command_words, is_codex_command};
use crate::core::config_dirs::list_claude_config_dirs;
use crate::core::session::pjoin;
use crate::core::terminal::{run_captured, RunOutput};
use crate::log;

/// One row of the process table.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ProcRow {
    pub pid: u32,
    pub ppid: u32,
    pub command: String,
    pub cwd: Option<String>,
    /// Start time, epoch ms.
    pub started_at: Option<i64>,
}

/// A process that is Claude Code itself, with what its argv says.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ClaudeProc {
    pub pid: u32,
    pub ppid: u32,
    pub command: String,
    pub cwd: Option<String>,
    pub started_at: Option<i64>,
    /// The `--resume` / `-r` session id, when it was launched with one.
    pub resume_id: Option<String>,
    /// `--session-id`, the other way to pin an id at launch.
    pub session_id_arg: Option<String>,
    /// `--name` as it was at spawn time. Stale after a tab rename — see the module doc.
    pub name: Option<String>,
}

/// What [`parse_claude_args`] reads out of a Claude command line.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ClaudeArgs {
    pub resume_id: Option<String>,
    pub session_id_arg: Option<String>,
    pub name: Option<String>,
}

impl ClaudeProc {
    fn of(r: &ProcRow) -> ClaudeProc {
        let a = parse_claude_args(&r.command);
        ClaudeProc {
            pid: r.pid,
            ppid: r.ppid,
            command: r.command.clone(),
            cwd: r.cwd.clone(),
            started_at: r.started_at,
            resume_id: a.resume_id,
            session_id_arg: a.session_id_arg,
            name: a.name,
        }
    }
}

static UUID: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"(?i)^[0-9a-f]{8}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{12}$").unwrap()
});
static ROW: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"^\s*(\d+)\s+(\d+)\s+(.*)$").unwrap());
static CLAUDE_BIN: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"(?i)^claude(?:\.exe)?$").unwrap());

/// Parse `ps -Ao pid=,ppid=,command=` output. Pure.
///
/// Lines that don't start with two integers are skipped rather than failing the table: a ps that prints a header, or
/// a truncated last line, must not take every process down with it.
pub fn parse_process_table(out: &str) -> Vec<ProcRow> {
    let mut rows = Vec::new();
    for line in out.split('\n') {
        let Some(m) = ROW.captures(line) else { continue };
        let (Ok(pid), Ok(ppid)) = (m[1].parse::<u32>(), m[2].parse::<u32>()) else { continue };
        rows.push(ProcRow { pid, ppid, command: m[3].trim().to_string(), ..Default::default() });
    }
    rows
}

/// Is this command line Claude Code itself (not a shell that mentions it)?
///
/// The first word decides. `zsh -c claude --resume …` is the tab's *shell*, whose argv carries the same flags —
/// counting it would find every session twice, and signalling it would kill the tab rather than the Claude in it.
pub fn is_claude_command(command: &str) -> bool {
    let words = command_words(command);
    let argv0 = words.first().map(|s| s.as_str()).unwrap_or("");
    CLAUDE_BIN.is_match(argv0.rsplit(['\\', '/']).next().unwrap_or(""))
}

/// Pull the flags cctabs cares about out of a Claude command line. Pure.
///
/// `ps` prints argv joined by spaces with the original quoting gone, so a multi-word `--name` is read up to the next
/// flag. Only a UUID-shaped value is accepted as a session id: `claude --resume` with no id opens a picker, and
/// whatever word follows it is not a session.
pub fn parse_claude_args(command: &str) -> ClaudeArgs {
    let words: Vec<&str> = command.split_whitespace().collect();
    let mut out = ClaudeArgs::default();

    let value_of = |i: usize, inline: Option<&str>| -> Option<String> {
        match inline {
            Some(v) => Some(v.to_string()),
            None => words.get(i + 1).map(|s| s.to_string()),
        }
    };

    for i in 1..words.len() {
        let w = words[i];
        let eq = w.find('=').filter(|&e| e > 0 && w.starts_with("--"));
        let (flag, inline) = match eq {
            Some(e) => (&w[..e], Some(&w[e + 1..])),
            None => (w, None),
        };

        if flag == "--resume" || flag == "-r" {
            if let Some(v) = value_of(i, inline).filter(|v| UUID.is_match(v)) {
                out.resume_id = Some(v.to_lowercase());
            }
        } else if flag == "--session-id" {
            if let Some(v) = value_of(i, inline).filter(|v| UUID.is_match(v)) {
                out.session_id_arg = Some(v.to_lowercase());
            }
        } else if flag == "--name" || flag == "-n" {
            if let Some(v) = inline {
                out.name = Some(v.to_string());
            } else {
                let parts: Vec<&str> = words[i + 1..].iter().take_while(|w| !w.starts_with('-')).copied().collect();
                if !parts.is_empty() {
                    out.name = Some(parts.join(" "));
                }
            }
        }
    }
    out
}

/// The Claude processes in a process table. Pure.
pub fn claude_procs_of(rows: &[ProcRow]) -> Vec<ClaudeProc> {
    rows.iter().filter(|r| is_claude_command(&r.command)).map(ClaudeProc::of).collect()
}

/// The session a Claude process was launched on, from its argv: `--resume` first, then `--session-id`.
pub fn launched_session_of(p: &ClaudeProc) -> Option<String> {
    p.resume_id.clone().or_else(|| p.session_id_arg.clone())
}

/// The session a running Claude says it is on, from Claude Code's own registry of live processes:
/// `<config dir>/sessions/<pid>.json`, `{pid, sessionId, …}` (measured on Claude Code 2.1.303). Searched in every
/// config dir (`roots`, defaulting to every config dir cctabs knows), since a backend preset's Claude registers under
/// its own.
///
/// Better than argv where both exist: it names a session that was started fresh — no `--resume`, so argv has nothing
/// — and one that has since been renamed. A live Claude writes its own pid's file when it starts, so a file for a
/// live Claude pid is that process's, never a dead one's leftover.
pub fn registered_session_of(pid: u32, roots: Option<&[String]>) -> Option<String> {
    registry_record_of(pid, roots)?.get("sessionId").and_then(Value::as_str).map(String::from)
}

/// Whether a running Claude's own registry entry says it is waiting for input, and has for at least `REGISTRY_SETTLED_MS`
/// (`status: "idle"` with `statusUpdatedAt`, Claude Code 2.1.358). `false` when it is busy, has only just changed, or an
/// older Claude Code doesn't say.
pub fn registered_idle(pid: u32, roots: Option<&[String]>, now_ms: i64) -> bool {
    const REGISTRY_SETTLED_MS: f64 = 2000.0;
    let Some(rec) = registry_record_of(pid, roots) else { return false };
    let since = rec.get("statusUpdatedAt").and_then(Value::as_f64);
    rec.get("status").and_then(Value::as_str) == Some("idle") && since.is_some_and(|t| now_ms as f64 - t >= REGISTRY_SETTLED_MS)
}

/// The registry entry of a live Claude: the first root whose `sessions/<pid>.json` names this pid and a session.
fn registry_record_of(pid: u32, roots: Option<&[String]>) -> Option<Value> {
    let owned: Vec<String>;
    let roots = match roots {
        Some(r) => r,
        None => {
            owned = list_claude_config_dirs().into_iter().map(|c| c.root).collect();
            &owned
        }
    };
    for root in roots {
        let file = pjoin(&pjoin(root, "sessions"), &format!("{pid}.json"));
        // Not registered here, or unreadable: try the next root.
        let Ok(text) = std::fs::read_to_string(&file) else { continue };
        let Ok(rec) = serde_json::from_str::<Value>(&text) else { continue };
        let pid_ok = rec.get("pid").and_then(Value::as_f64) == Some(pid as f64);
        if let Some(id) = rec.get("sessionId").and_then(Value::as_str) {
            if pid_ok && UUID.is_match(id) {
                return Some(rec);
            }
        }
    }
    None
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LiveVia {
    Registry,
    Argv,
}

impl LiveVia {
    pub fn as_str(&self) -> &'static str {
        match self {
            LiveVia::Registry => "registry",
            LiveVia::Argv => "argv",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LiveSession {
    pub id: String,
    pub via: LiveVia,
}

/// The session a running Claude is on: its registry entry, else what its argv launched. Which one answered is
/// returned with it. `registered` is [`registered_session_of`] outside tests.
pub fn live_session_of(p: &ClaudeProc, registered: impl Fn(u32) -> Option<String>) -> Option<LiveSession> {
    if let Some(reg) = registered(p.pid).filter(|s| !s.is_empty()) {
        return Some(LiveSession { id: reg, via: LiveVia::Registry });
    }
    launched_session_of(p).map(|id| LiveSession { id, via: LiveVia::Argv })
}

/// `[pid, ppid, …]` up to the root, walked through `rows`. Pure. (`cap` was 64 by default in the TS.)
pub fn ancestors_of(pid: u32, rows: &[ProcRow], cap: usize) -> Vec<u32> {
    let parent: HashMap<u32, u32> = rows.iter().map(|r| (r.pid, r.ppid)).collect();
    let mut out = vec![pid];
    let mut cur = pid;
    for _ in 0..cap {
        let Some(&next) = parent.get(&cur) else { break };
        if next <= 1 || next == cur || out.contains(&next) {
            break;
        }
        out.push(next);
        cur = next;
    }
    out
}

/// Every descendant of `pid` in `rows`, breadth-first. Pure.
pub fn descendants_of(pid: u32, rows: &[ProcRow]) -> Vec<ProcRow> {
    let mut children: HashMap<u32, Vec<&ProcRow>> = HashMap::new();
    for r in rows {
        children.entry(r.ppid).or_default().push(r);
    }
    let mut out = Vec::new();
    let mut seen: HashSet<u32> = HashSet::from([pid]);
    let mut queue = VecDeque::from([pid]);
    while let Some(cur) = queue.pop_front() {
        for c in children.get(&cur).map(|v| v.as_slice()).unwrap_or(&[]) {
            if !seen.insert(c.pid) {
                continue;
            }
            out.push((*c).clone());
            queue.push_back(c.pid);
        }
    }
    out
}

/// The Claude process this code is running under — the nearest `claude` among our own ancestors. That is the one pid
/// a fleet restart must never signal. `self_pid` is `std::process::id()` outside tests.
pub fn own_claude_proc(rows: &[ProcRow], self_pid: u32) -> Option<ClaudeProc> {
    let by_pid: HashMap<u32, &ProcRow> = rows.iter().map(|r| (r.pid, r)).collect();
    for pid in ancestors_of(self_pid, rows, 64) {
        if let Some(r) = by_pid.get(&pid) {
            if is_claude_command(&r.command) {
                return Some(ClaudeProc::of(r));
            }
        }
    }
    None
}

/// How long the process list may take. On a Mac at load 750 one `ps` took up to a second; one that hasn't answered
/// after this is stuck (23 Dec 2026: no `ps` on the machine answered for about 15 minutes, and cctabs waited with it).
pub const PS_LIMIT: Duration = Duration::from_secs(20);
/// The limit right after a `ps` that didn't answer, until one does.
const PS_LIMIT_AGAIN: Duration = Duration::from_secs(3);

/// Run a command and collect its stdout as text, giving it up after `timeout`. `None` when it could not start or did
/// not answer in time; the exit status is returned with the output.
fn run_capture(bin: &str, args: &[&str], timeout: Duration) -> Option<(Option<i32>, String)> {
    let r = run_captured(bin, args, None, Some(timeout));
    if r.error.is_some() {
        return None;
    }
    Some((r.status, r.stdout))
}

/// `ps`, given up after [`PS_LIMIT`]. A `ps` that doesn't answer is said once per run: the callers go on without the
/// process list, or stop where going on could put a second Claude on a conversation.
pub fn run_ps(args: &[&str]) -> RunOutput {
    static SAID: Once = Once::new();
    // One long wait is enough: a command asks several times, and would add 20 seconds for each.
    let limit = if PS_SILENT.load(Ordering::Relaxed) { PS_LIMIT_AGAIN } else { PS_LIMIT };
    let r = run_captured("ps", args, None, Some(limit));
    let silent = r.error_code.as_deref() == Some("ETIMEDOUT");
    PS_SILENT.store(silent, Ordering::Relaxed);
    if silent {
        SAID.call_once(|| log::warn(ps_silent()));
    }
    r
}

/// Whether the last `ps` was given up on.
static PS_SILENT: AtomicBool = AtomicBool::new(false);

/// For a caller about to start or close something on the strength of what is NOT running: `None` when the process list
/// exists but did not answer, which must never be read as "nothing is running". A computer without `ps` (a bare Linux
/// container) gives an empty list, as it always did.
pub fn rows_or_unknown(rows: Option<Vec<ProcRow>>) -> Option<Vec<ProcRow>> {
    unknown_unless_absent(rows, cfg!(windows) || PS_SILENT.load(Ordering::Relaxed))
}

/// Why there is no process list, for a command that can't go on without one.
pub fn no_process_list() -> &'static str {
    if PS_SILENT.load(Ordering::Relaxed) {
        "it did not answer. Try again in a while"
    } else {
        "there is none on this platform"
    }
}

fn unknown_unless_absent(rows: Option<Vec<ProcRow>>, silent: bool) -> Option<Vec<ProcRow>> {
    match rows {
        None if !silent => Some(vec![]),
        r => r,
    }
}

fn ps_silent() -> String {
    format!(
        "This computer's list of running programs (`ps`) did not answer within {}s, so cctabs can't tell which Claude runs in which tab.",
        PS_LIMIT.as_secs()
    )
}

/// JS `Date.parse` of `ps -o lstart=` output (`Mon Dec 14 10:00:00 2026`), read as local time.
fn parse_lstart(s: &str) -> Option<i64> {
    use chrono::TimeZone;
    let squashed = s.split_whitespace().collect::<Vec<_>>().join(" ");
    let ndt = chrono::NaiveDateTime::parse_from_str(&squashed, "%a %b %d %H:%M:%S %Y").ok()?;
    let t = chrono::Local.from_local_datetime(&ndt);
    t.earliest().or_else(|| t.latest()).map(|d| d.timestamp_millis())
}

/// Read the live process table. Returns `None` where it cannot be read, so callers can tell "no Claude is running"
/// from "can't tell". On Windows the table comes from `Get-CimInstance Win32_Process`.
///
/// `-ww` matters: without it BSD `ps` truncates the command column to the terminal width, and a tab whose `--resume`
/// falls past the cut reads as a Claude with no session — the same trap as `ps aux | grep`.
pub fn read_process_table() -> Option<Vec<ProcRow>> {
    if cfg!(windows) {
        let script = "[Console]::OutputEncoding = New-Object System.Text.UTF8Encoding; @(Get-CimInstance Win32_Process | ForEach-Object { [pscustomobject]@{ pid=$_.ProcessId; ppid=$_.ParentProcessId; command=$(if ($_.CommandLine) {$_.CommandLine} else {$_.Name}); startedAt=$(if ($_.CreationDate) {$_.CreationDate.ToUniversalTime().ToString('o')} else {$null}) } }) | ConvertTo-Json -Compress";
        let (status, stdout) =
            run_capture("powershell.exe", &["-NoProfile", "-NonInteractive", "-Command", script], Duration::from_millis(15_000))?;
        if status != Some(0) {
            return None;
        }
        return parse_windows_processes(&stdout).ok();
    }
    let r = run_ps(&["-Aww", "-o", "pid=,ppid=,command="]);
    if r.status != Some(0) || r.stdout.is_empty() {
        return None;
    }
    let mut rows = parse_process_table(&r.stdout);
    for row in rows.iter_mut().filter(|p| is_codex_command(&p.command)) {
        let pid = row.pid.to_string();
        if let Some((_, start)) = run_capture("ps", &["-p", &pid, "-o", "lstart="], Duration::from_millis(2000)) {
            if let Some(date) = parse_lstart(start.trim()) {
                row.started_at = Some(date);
            }
        }
        row.cwd = process_cwd(row.pid);
    }
    Some(rows)
}

/// The `n…` line of `lsof -Fn` output, without its `n`.
fn lsof_name(pid: u32, fd: &str) -> Option<String> {
    let (_, out) = run_capture("lsof", &["-a", "-p", &pid.to_string(), "-d", fd, "-Fn"], Duration::from_millis(2000))?;
    out.split('\n').find(|l| l.starts_with('n')).map(|l| l[1..].to_string())
}

/// The executable a process is running (POSIX), or `None` where it can't be read.
pub fn process_exe(pid: u32) -> Option<String> {
    if cfg!(windows) {
        return None;
    }
    if cfg!(target_os = "linux") {
        return std::fs::read_link(format!("/proc/{pid}/exe")).ok().map(|p| p.to_string_lossy().to_string());
    }
    lsof_name(pid, "txt")
}

/// The folder a process is running in (POSIX), or `None` where it can't be read (Windows, exited).
pub fn process_cwd(pid: u32) -> Option<String> {
    if cfg!(windows) {
        return None;
    }
    if cfg!(target_os = "linux") {
        return std::fs::read_link(format!("/proc/{pid}/cwd")).ok().map(|p| p.to_string_lossy().to_string());
    }
    lsof_name(pid, "cwd")
}

/// This user's processes only (POSIX), for questions about THIS user's apps.
///
/// [`read_process_table`] lists every user's processes, which is right for matching tabs to Claudes (by pid) and
/// wrong for "is my Tabby still running": with a second macOS account's Tabby open, `restart-tabby` waited 60s for a
/// Tabby that was not its own to exit and never reopened (demo rehearsal 2026-10-26). `None` where `ps -U` is
/// unavailable (Windows) or failed.
pub fn read_own_process_table() -> Option<Vec<ProcRow>> {
    #[cfg(unix)]
    {
        // SAFETY: getuid has no preconditions and cannot fail.
        let uid = unsafe { libc::getuid() };
        let r = run_ps(&["-ww", "-U", &uid.to_string(), "-o", "pid=,ppid=,command="]);
        if r.status != Some(0) || r.stdout.is_empty() {
            return None;
        }
        Some(parse_process_table(&r.stdout))
    }
    #[cfg(not(unix))]
    {
        None
    }
}

/// A tab reduced to what process matching needs.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ProcTab {
    pub cwd: Option<String>,
    pub tab_id: String,
    pub name: String,
    /// The tab's own shell pid (the `stable-pid` capability), when reported.
    pub shell_pid: Option<u32>,
}

/// How a tab's Claude process was found.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ProcMatchVia {
    /// A Claude beneath the tab's own shell pid. Exact.
    ShellPid,
    /// The only Claude whose spawn-time `--name` equals the tab's current name. Right unless the tab was renamed onto
    /// a name another process still carries, which is why it is only taken when unique in both directions.
    ArgvName,
}

impl ProcMatchVia {
    pub fn as_str(&self) -> &'static str {
        match self {
            ProcMatchVia::ShellPid => "shell-pid",
            ProcMatchVia::ArgvName => "argv-name",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TabProc {
    pub proc: ClaudeProc,
    pub via: ProcMatchVia,
}

/// Pair each tab with the Claude process running in it. Pure.
///
/// Exact where the backend reports each tab's shell pid: the Claude beneath it is the tab's. Otherwise falls back to
/// `--name`, accepted only when exactly one process carries that name and exactly one tab has it — two tabs or two
/// processes sharing a name are indistinguishable this way, and guessing which process to signal is exactly what a
/// restart must not do. A tab that matches neither way is simply absent from the result.
pub fn match_tabs_to_claude(tabs: &[ProcTab], rows: &[ProcRow]) -> HashMap<String, TabProc> {
    let procs = claude_procs_of(rows);
    let mut out: HashMap<String, TabProc> = HashMap::new();
    let mut taken: HashSet<u32> = HashSet::new();

    for t in tabs {
        let Some(shell_pid) = t.shell_pid.filter(|p| *p != 0) else { continue };
        // Nearest first: descendants_of is breadth-first, so a Claude a subagent's shell started deeper down never
        // outranks the tab's own.
        let proc = descendants_of(shell_pid, rows).iter().find_map(|r| procs.iter().find(|p| p.pid == r.pid)).cloned();
        if let Some(proc) = proc {
            taken.insert(proc.pid);
            out.insert(t.tab_id.clone(), TabProc { proc, via: ProcMatchVia::ShellPid });
        }
    }

    let mut tabs_by_name: HashMap<&str, usize> = HashMap::new();
    for t in tabs {
        *tabs_by_name.entry(t.name.as_str()).or_default() += 1;
    }

    for t in tabs {
        if out.contains_key(&t.tab_id) || t.shell_pid.is_some_and(|p| p != 0) {
            continue;
        }
        if tabs_by_name.get(t.name.as_str()) != Some(&1) {
            continue;
        }
        let named: Vec<&ClaudeProc> =
            procs.iter().filter(|p| p.name.as_deref() == Some(t.name.as_str()) && !taken.contains(&p.pid)).collect();
        if named.len() != 1 {
            continue;
        }
        taken.insert(named[0].pid);
        out.insert(t.tab_id.clone(), TabProc { proc: named[0].clone(), via: ProcMatchVia::ArgvName });
    }

    out
}

/// Session id → the Claude pids whose argv launched it. Pure.
pub fn live_session_pids(rows: &[ProcRow]) -> HashMap<String, Vec<u32>> {
    let mut out: HashMap<String, Vec<u32>> = HashMap::new();
    for p in claude_procs_of(rows) {
        if let Some(id) = launched_session_of(&p) {
            out.entry(id).or_default().push(p.pid);
        }
    }
    out
}

/// Full CIM command lines, without console formatting or truncation.
pub fn parse_windows_processes(json: &str) -> anyhow::Result<Vec<ProcRow>> {
    let values: Value = serde_json::from_str(json.strip_prefix('\u{feff}').unwrap_or(json))?;
    let list = match values {
        Value::Array(a) => a,
        v => vec![v],
    };
    Ok(list
        .iter()
        .filter_map(|r| {
            let pid = r.get("pid").and_then(Value::as_u64).filter(|p| *p > 0 && *p <= u32::MAX as u64)?;
            let command = r.get("command").and_then(Value::as_str)?;
            let ppid = r.get("ppid").and_then(Value::as_u64).unwrap_or(0) as u32;
            let started_at = r.get("startedAt").and_then(Value::as_str).and_then(crate::core::restore_age::js_date_parse);
            Some(ProcRow { pid: pid as u32, ppid, command: command.to_string(), cwd: None, started_at })
        })
        .collect())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::core::session::test_support::tmp;
    use std::fs;

    const A: &str = "aaaaaaaa-1111-4111-8111-111111111111";
    const B: &str = "bbbbbbbb-2222-4222-8222-222222222222";
    const C: &str = "cccccccc-3333-4333-8333-333333333333";

    // Shaped like a real Tabby fleet: Tabby → login shell → claude → helper.
    fn ps() -> String {
        format!(
            "
  100     1 /Applications/Tabby.app/Contents/MacOS/Tabby
  200   100 /bin/zsh -l -i -c claude '--model' 'opus' --resume {A} --name \"alpha\"; exec '/bin/zsh' -l -i
  201   200 claude --model opus --resume {A} --name alpha
  202   201 caffeinate -i -t 300
  300   100 /bin/zsh -l -i -c claude --name \"beta tab\"; exec '/bin/zsh' -l -i
  301   300 claude --name beta tab --permission-mode plan
  302   301 /bin/zsh -c cctabs whoami
  303   302 node /usr/local/bin/cctabs whoami
  400   100 /bin/zsh -l -i
  401   400 /opt/homebrew/bin/claude -r {} --name=gamma
garbage line
",
            B.to_uppercase()
        )
    }
    fn rows() -> Vec<ProcRow> {
        parse_process_table(&ps())
    }
    fn args(resume: Option<&str>, sid: Option<&str>, name: Option<&str>) -> ClaudeArgs {
        ClaudeArgs { resume_id: resume.map(String::from), session_id_arg: sid.map(String::from), name: name.map(String::from) }
    }
    fn tab(id: &str, name: &str, shell_pid: Option<u32>) -> ProcTab {
        ProcTab { tab_id: id.into(), name: name.into(), shell_pid, cwd: None }
    }

    #[test]
    fn reads_pid_ppid_and_the_full_command_skipping_lines_that_are_not_rows() {
        let rows = rows();
        assert_eq!(rows.len(), 10);
        assert_eq!((rows[1].pid, rows[1].ppid), (200, 100));
        assert!(rows[1].command.contains("exec"));
    }

    #[test]
    fn is_decided_by_argv0_so_the_tab_shell_that_mentions_claude_is_not_counted() {
        assert!(is_claude_command("claude --resume x"));
        assert!(is_claude_command("/opt/homebrew/bin/claude"));
        assert!(!is_claude_command(&format!("/bin/zsh -l -i -c claude --resume {A}")));
        assert!(!is_claude_command("claude-helper --x"));
    }

    #[test]
    fn takes_resume_r_and_name_eq_lowercasing_ids() {
        assert_eq!(parse_claude_args(&format!("claude --resume {A} --name alpha")), args(Some(A), None, Some("alpha")));
        assert_eq!(parse_claude_args(&format!("claude -r {} --name=gamma", B.to_uppercase())), args(Some(B), None, Some("gamma")));
    }

    #[test]
    fn reads_a_multi_word_name_up_to_the_next_flag() {
        assert_eq!(parse_claude_args("claude --name beta tab --permission-mode plan").name.as_deref(), Some("beta tab"));
    }

    #[test]
    fn refuses_a_non_uuid_after_resume() {
        assert_eq!(parse_claude_args("claude --resume --name x").resume_id, None);
        assert_eq!(parse_claude_args("claude --resume notes").resume_id, None);
    }

    #[test]
    fn reads_session_id_as_a_separate_field() {
        assert_eq!(parse_claude_args(&format!("claude --session-id {A}")), args(None, Some(A), None));
    }

    #[test]
    fn walks_ancestors_up_to_the_root() {
        assert_eq!(ancestors_of(303, &rows(), 64), vec![303, 302, 301, 300, 100]);
    }

    #[test]
    fn lists_descendants_breadth_first() {
        assert_eq!(descendants_of(300, &rows()).iter().map(|r| r.pid).collect::<Vec<_>>(), vec![301, 302, 303]);
    }

    #[test]
    fn finds_the_claude_we_are_running_under_and_only_that_one() {
        assert_eq!(own_claude_proc(&rows(), 303).map(|p| p.pid), Some(301));
        assert_eq!(own_claude_proc(&rows(), 400), None);
    }

    #[test]
    fn maps_live_session_ids_to_the_claude_pids_that_launched_them_never_the_shell() {
        let live = live_session_pids(&rows());
        assert_eq!(live.get(A), Some(&vec![201]));
        assert_eq!(live.get(B), Some(&vec![401]));
        assert_eq!(live.len(), 2);
    }

    #[test]
    fn finds_three_claude_processes_not_six() {
        assert_eq!(claude_procs_of(&rows()).iter().map(|p| p.pid).collect::<Vec<_>>(), vec![201, 301, 401]);
    }

    #[test]
    fn matches_exactly_by_shell_pid_when_the_backend_reports_one() {
        let m = match_tabs_to_claude(&[tab("t1", "renamed-since", Some(200))], &rows());
        let t = &m["t1"];
        assert_eq!(t.proc.pid, 201);
        assert_eq!(t.via, ProcMatchVia::ShellPid);
    }

    #[test]
    fn falls_back_to_a_unique_name_when_there_is_no_shell_pid() {
        let m = match_tabs_to_claude(&[tab("t3", "gamma", None)], &rows());
        assert_eq!(m["t3"].proc.pid, 401);
        assert_eq!(m["t3"].via, ProcMatchVia::ArgvName);
    }

    #[test]
    fn does_not_fall_back_by_name_for_a_tab_that_reported_a_shell_pid_with_no_claude_under_it() {
        let m = match_tabs_to_claude(&[tab("t4", "gamma", Some(400))], &rows());
        assert_eq!(m["t4"].proc.pid, 401); // 401 IS under 400 — exact route
        let none = match_tabs_to_claude(&[tab("t5", "gamma", Some(999))], &rows());
        assert!(!none.contains_key("t5"));
    }

    #[test]
    fn refuses_a_name_shared_by_two_tabs_or_two_processes_rather_than_guess() {
        let two_tabs = match_tabs_to_claude(&[tab("x", "gamma", None), tab("y", "gamma", None)], &rows());
        assert!(two_tabs.is_empty());
        let dup_rows = parse_process_table(&format!("{}\n  501   100 claude --resume {A} --name gamma\n", ps()));
        assert!(match_tabs_to_claude(&[tab("z", "gamma", None)], &dup_rows).is_empty());
    }

    #[test]
    fn never_uses_a_stale_argv_name_to_pair_a_renamed_tab_with_a_different_process() {
        assert!(match_tabs_to_claude(&[tab("t1", "alpha-2", None)], &rows()).is_empty());
    }

    // tab-session.test.ts: registeredSessionOf.
    #[test]
    fn reads_config_sessions_pid_json_checking_the_pid_inside() {
        let (_g, root) = tmp("cctabs-reg-");
        let sessions = pjoin(&root, "sessions");
        fs::create_dir_all(&sessions).unwrap();
        fs::write(pjoin(&sessions, "301.json"), serde_json::json!({ "pid": 301, "sessionId": C, "name": "x" }).to_string()).unwrap();
        fs::write(pjoin(&sessions, "302.json"), serde_json::json!({ "pid": 999, "sessionId": C }).to_string()).unwrap();
        assert_eq!(registered_session_of(301, Some(&[pjoin(&root, "missing"), root.clone()])).as_deref(), Some(C));
        assert_eq!(registered_session_of(302, Some(&[root.clone()])), None);
        assert_eq!(registered_session_of(303, Some(&[root.clone()])), None);
    }

    #[test]
    fn registered_idle_needs_claudes_own_word_and_a_settled_one() {
        let (_g, root) = tmp("cctabs-reg-idle-");
        let sessions = pjoin(&root, "sessions");
        fs::create_dir_all(&sessions).unwrap();
        let put = |pid: u32, extra: serde_json::Value| {
            let mut rec = serde_json::json!({ "pid": pid, "sessionId": C });
            rec.as_object_mut().unwrap().extend(extra.as_object().unwrap().clone());
            fs::write(pjoin(&sessions, &format!("{pid}.json")), rec.to_string()).unwrap();
        };
        put(1, serde_json::json!({ "status": "idle", "statusUpdatedAt": 10_000 }));
        put(2, serde_json::json!({ "status": "busy", "statusUpdatedAt": 10_000 }));
        put(3, serde_json::json!({}));
        let idle = |pid, now| registered_idle(pid, Some(&[root.clone()]), now);
        assert!(idle(1, 12_000));
        assert!(!idle(1, 11_000)); // a prompt sent a moment ago may not be in the file yet
        assert!(!idle(2, 60_000));
        assert!(!idle(3, 60_000)); // an older Claude Code
        assert!(!idle(4, 60_000));
    }

    #[test]
    fn live_session_prefers_the_registry_then_argv() {
        let p = ClaudeProc { pid: 7, resume_id: Some(A.into()), ..Default::default() };
        assert_eq!(live_session_of(&p, |_| Some(C.into())), Some(LiveSession { id: C.into(), via: LiveVia::Registry }));
        assert_eq!(live_session_of(&p, |_| None), Some(LiveSession { id: A.into(), via: LiveVia::Argv }));
        assert_eq!(live_session_of(&ClaudeProc::default(), |_| None), None);
    }

    #[test]
    fn parses_windows_cim_rows() {
        let rows = parse_windows_processes(
            "\u{feff}[{\"pid\":10,\"ppid\":4,\"command\":\"claude.exe --resume x\",\"startedAt\":\"2026-10-01T09:00:00.0000000Z\"},{\"pid\":0,\"command\":\"Idle\"},{\"pid\":11,\"ppid\":10,\"command\":null}]",
        )
        .unwrap();
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].pid, 10);
        assert_eq!(rows[0].started_at, crate::core::restore_age::js_date_parse("2026-10-01T09:00:00Z"));
        assert_eq!(parse_windows_processes("{\"pid\":5,\"ppid\":1,\"command\":\"x\"}").unwrap().len(), 1);
    }

    #[test]
    fn a_silent_process_list_is_unknown_and_a_missing_one_is_empty() {
        assert_eq!(unknown_unless_absent(None, true), None);
        assert_eq!(unknown_unless_absent(None, false), Some(vec![]));
        let rows = vec![ProcRow { pid: 1, ..Default::default() }];
        assert_eq!(unknown_unless_absent(Some(rows.clone()), true), Some(rows));
    }

    #[test]
    fn reads_ps_lstart() {
        use chrono::TimeZone;
        let want = chrono::Local.with_ymd_and_hms(2026, 12, 4, 9, 5, 7).earliest().unwrap().timestamp_millis();
        assert_eq!(parse_lstart("Fri Dec  4 09:05:07 2026"), Some(want));
    }
}
