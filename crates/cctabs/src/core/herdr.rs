//! Port of `src/core/herdr.ts`: the cctabs adapter for Herdr (https://herdr.dev), the terminal multiplexer for coding
//! agents, driven through its own `herdr` CLI. Nothing of ours runs inside Herdr.
//!
//! Model mapping:
//!   - a cctabs block/tab is one Herdr PANE, addressed by its terminal id (`term_…`, minus the prefix). Herdr's pane
//!     ids (`w1:p2`) change when a pane moves to another workspace; the terminal id does not.
//!   - a pane's name is its tab's label, or the pane's own label in a split tab.
//!   - a cctabs workspace is a Herdr workspace.
//!
//! Which Herdr server: the one `herdr` itself picks — inside a Herdr pane that is the pane's own (HERDR_SESSION /
//! HERDR_SOCKET_PATH, which Herdr exports), outside the default session, or the named one in HERDR_SESSION.
//!
//! Where Herdr knows more than the screen, it is asked: the shell pid from `pane process-info`, busy/idle from Herdr's
//! own agent detection, prompts through `agent prompt` (bracketed paste + Enter, and it says whether the agent started
//! working). Its screen read keeps SGR attributes (`--format ansi`), so Claude's dim prompt suggestion is told from a
//! typed draft exactly as in Tabby.

use std::collections::{HashMap, HashSet};
use std::fmt;
use std::path::Path;
use std::sync::{Mutex, OnceLock};
use std::time::{Duration, Instant};

use anyhow::Result;
use regex::Regex;
use serde::Deserialize;
use serde_json::Value;

use crate::core::adapter::{AdapterMethod, NewBlock, OpenTabOpts, PromptDelivery, TerminalAdapter, WorkspaceMatch};
use crate::core::input_draft::{read_input_draft, DraftState, ScreenRow};
use crate::core::orca::{exec_file_exit, group_by, make_temp_dir, path_key, real_or, split_marker};
use crate::core::session_status::classify_terminal_buffer;
use crate::core::shell::{platform_name, shell_quote_arg};
use crate::core::tab_exit::pid_alive;
use crate::core::tab_match::{match_tabs_by_name, normalize_tab_name};
use crate::core::tabby::walk_ancestor_pids;
use crate::core::terminal::{run_captured, RunOutput};
use crate::types::{AllData, Block, SessionStatus, Workspace, WorkspaceData};

/// A `herdr` command that failed. `to_string()` is `"<what>: <reason>"`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HerdrCommandError {
    pub what: String,
    pub code: Option<String>,
    pub reason: String,
}

impl HerdrCommandError {
    pub fn new(what: impl Into<String>, code: Option<String>, reason: impl Into<String>) -> Self {
        HerdrCommandError { what: what.into(), code, reason: reason.into() }
    }
}

impl fmt::Display for HerdrCommandError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}: {}", self.what, self.reason)
    }
}

impl std::error::Error for HerdrCommandError {}

/// Parse a `herdr` JSON reply (`{id, result}` or `{id, error}`), from stdout or else stderr. `exit` is how the exit is
/// printed when there is nothing else to say.
pub fn parse_reply(what: &str, stdout: &str, stderr: &str, exit: &str) -> Result<Value, HerdrCommandError> {
    for text in [stdout, stderr] {
        let t = text.trim();
        if !t.starts_with('{') {
            continue;
        }
        let Ok(r) = serde_json::from_str::<Value>(t) else { continue };
        if let Some(e) = r.get("error").filter(|e| crate::core::terminal::js_truthy(e)) {
            let code = e.get("code").and_then(|c| c.as_str()).map(String::from);
            let msg = e.get("message").and_then(|m| m.as_str()).or(code.as_deref()).unwrap_or("failed").to_string();
            return Err(HerdrCommandError::new(what, code, msg));
        }
        if let Some(res) = r.get("result") {
            return Ok(res.clone());
        }
    }
    let src = if stderr.is_empty() { stdout } else { stderr };
    let mut reason = src.trim().split('\n').take(3).collect::<Vec<_>>().join(" ");
    if reason.is_empty() {
        reason = format!("herdr exited {exit}");
    }
    Err(HerdrCommandError::new(what, None, reason))
}

/// The `herdr` to run: CCTABS_HERDR_BIN, else the one Herdr names in its panes, else PATH.
pub fn herdr_bin(env: &dyn Fn(&str) -> Option<String>) -> String {
    env("CCTABS_HERDR_BIN").filter(|v| !v.is_empty()).or_else(|| env("HERDR_BIN_PATH").filter(|v| !v.is_empty())).unwrap_or_else(|| "herdr".into())
}

fn bin() -> String {
    herdr_bin(&|k| std::env::var(k).ok())
}

const TIMEOUT_MS: u64 = 60_000;

fn run(args: &[&str], timeout_ms: u64) -> RunOutput {
    run_captured(&bin(), args, None, Some(Duration::from_millis(timeout_ms)))
}

fn herdr_sync(what: &str, args: &[&str], timeout_ms: u64) -> Result<Value> {
    let r = run(args, timeout_ms);
    if let Some(e) = r.error {
        return Err(HerdrCommandError::new(what, None, e).into());
    }
    let exit = r.status.map(|c| c.to_string()).unwrap_or_else(|| "null".into());
    Ok(parse_reply(what, &r.stdout, &r.stderr, &exit)?)
}

fn herdr_async(what: &str, args: &[&str], timeout_ms: u64) -> Result<Value> {
    let r = run(args, timeout_ms);
    Ok(parse_reply(what, &r.stdout, &r.stderr, &exec_file_exit(&r))?)
}

/// A command that prints nothing on success (`pane run`, `pane send-text`).
fn herdr_quiet(what: &str, args: &[&str], timeout_ms: u64) -> Result<()> {
    let r = run(args, timeout_ms);
    if r.error.is_none() && r.status == Some(0) {
        return Ok(());
    }
    parse_reply(what, &r.stdout, &r.stderr, &exec_file_exit(&r))?;
    // Herdr said nothing of its own: Node's execFile error message.
    let b = bin();
    let message = if r.error_code.as_deref() == Some("ENOENT") {
        format!("spawn {b} ENOENT")
    } else {
        format!("Command failed: {b} {}\n{}", args.join(" "), r.stderr)
    };
    Err(HerdrCommandError::new(what, None, message).into())
}

/// `pane read` answers in plain text, not JSON.
fn herdr_text(what: &str, args: &[&str], timeout_ms: u64) -> Result<String> {
    let r = run(args, timeout_ms);
    if let Some(e) = r.error {
        return Err(HerdrCommandError::new(what, None, e).into());
    }
    if r.status != Some(0) {
        // Fails with Herdr's own error.
        let exit = r.status.map(|c| c.to_string()).unwrap_or_else(|| "null".into());
        parse_reply(what, &r.stdout, &r.stderr, &exit)?;
    }
    Ok(r.stdout)
}

/// True when a Herdr server answers for this environment. Cheap enough for detection fallbacks.
pub fn herdr_server_responds() -> bool {
    herdr_sync("Checking Herdr", &["workspace", "list"], 5000).is_ok()
}

// ---- wire shapes (only the fields cctabs reads) ----

#[derive(Debug, Clone, Default, PartialEq, Deserialize)]
#[serde(default)]
pub struct HerdrPane {
    pub pane_id: String,
    pub tab_id: String,
    pub workspace_id: String,
    pub terminal_id: String,
    pub cwd: Option<String>,
    pub foreground_cwd: Option<String>,
    pub agent_status: Option<String>,
    pub label: Option<String>,
    pub focused: Option<bool>,
}

#[derive(Debug, Clone, Default, PartialEq, Deserialize)]
#[serde(default)]
pub struct HerdrTab {
    pub tab_id: String,
    pub workspace_id: String,
    pub label: Option<String>,
    pub pane_count: Option<u32>,
}

#[derive(Debug, Clone, Default, PartialEq, Deserialize)]
#[serde(default)]
pub struct HerdrWorkspace {
    pub workspace_id: String,
    pub label: Option<String>,
}

#[derive(Debug, Clone, Default, PartialEq, Deserialize)]
#[serde(default)]
struct HerdrAgent {
    pane_id: String,
    terminal_id: Option<String>,
    agent: Option<String>,
    agent_status: Option<String>,
}

// ---- pure helpers (unit-tested) ----

/// cctabs ids are the terminal id without `term_`, so short ids stay distinct.
pub fn block_id_of(terminal_id: &str) -> String {
    terminal_id.strip_prefix("term_").unwrap_or(terminal_id).to_string()
}
pub fn terminal_id_of(block_id: &str) -> String {
    if block_id.starts_with("term_") {
        block_id.to_string()
    } else {
        format!("term_{block_id}")
    }
}

/// One row of a `pane read --format ansi` screen as text plus its dim ranges (UTF-16 units), the shape
/// read_input_draft takes. Only SGR 2 (dim, faint) and what ends it (22, 0, a bare `m`) matter; every other escape is
/// dropped. Pure.
pub fn row_from_ansi(line: &str) -> ScreenRow {
    let chars: Vec<char> = line.chars().collect();
    let mut text = String::new();
    let mut len16 = 0usize;
    let mut dim: Vec<(usize, usize)> = vec![];
    let mut dim_from: Option<usize> = None;
    // The cells drawn in reverse video (SGR 7): the cursor, when Claude draws it itself.
    let mut inverse = false;
    let mut inverse_at: Vec<usize> = vec![];
    let mut set_dim = |on: bool, len16: usize, dim_from: &mut Option<usize>| {
        if on && dim_from.is_none() {
            *dim_from = Some(len16);
        }
        if !on {
            if let Some(from) = dim_from.take() {
                if len16 > from {
                    dim.push((from, len16));
                }
            }
        }
    };
    let mut i = 0;
    while i < chars.len() {
        let c = chars[i];
        if c == '\x1b' {
            let next = chars.get(i + 1).copied();
            if next == Some('[') {
                // CSI: parameters, then one final byte in @-~
                let mut j = i + 2;
                while j < chars.len() && !('@'..='~').contains(&chars[j]) {
                    j += 1;
                }
                if chars.get(j) == Some(&'m') {
                    let params: Vec<String> = chars[i + 2..j].iter().collect::<String>().split(';').map(String::from).collect();
                    // Walk the list, skipping the arguments of 38/48/58 colours.
                    let mut k = 0;
                    while k < params.len() {
                        let p = if params[k].is_empty() { Some(0.0) } else { params[k].trim().parse::<f64>().ok() };
                        if matches!(p, Some(x) if x == 38.0 || x == 48.0 || x == 58.0) {
                            k += match params.get(k + 1).map(|s| s.as_str()) {
                                Some("5") => 2,
                                Some("2") => 4,
                                _ => 0,
                            };
                            k += 1;
                            continue;
                        }
                        if p == Some(0.0) || p == Some(22.0) {
                            set_dim(false, len16, &mut dim_from);
                        } else if p == Some(2.0) {
                            set_dim(true, len16, &mut dim_from);
                        }
                        if p == Some(7.0) {
                            inverse = true;
                        } else if p == Some(0.0) || p == Some(27.0) {
                            inverse = false;
                        }
                        k += 1;
                    }
                }
                i = j + 1;
                continue;
            }
            if next == Some(']') {
                // OSC: up to BEL or ST
                let mut j = i + 2;
                while j < chars.len() && chars[j] != '\x07' && !(chars[j] == '\x1b' && chars.get(j + 1) == Some(&'\\')) {
                    j += 1;
                }
                i = if chars.get(j) == Some(&'\x07') { j + 1 } else { j + 2 };
                continue;
            }
            i += 2;
            continue;
        }
        if c == '\r' {
            i += 1;
            continue;
        }
        if inverse {
            inverse_at.push(len16);
        }
        text.push(c);
        len16 += c.len_utf16();
        i += 1;
    }
    set_dim(false, len16, &mut dim_from);
    // In an empty box a cursor Claude draws sits ON the placeholder's first letter, shown in reverse video instead
    // of dim (`❯ ` ESC[7mT ESC[0m ESC[2mry "fix lint errors"`, Herdr 0.9.5, Claude Code 2.1.357). It is not typed: with
    // something typed the cursor stands after it. So that one letter belongs to the dim text that follows it.
    let before = text.find(['❯', '›']).map(|b| {
        let glyph = b + '❯'.len_utf8();
        let rest = &text[glyph..];
        text[..glyph].encode_utf16().count() + rest[..rest.len() - rest.trim_start().len()].encode_utf16().count()
    });
    if let (Some(first), [at]) = (before, inverse_at.as_slice()) {
        let width = text.chars().scan(0, |n, c| { let s = *n; *n += c.len_utf16(); Some((s, c.len_utf16())) }).find(|(s, _)| s == at).map_or(1, |(_, w)| w);
        if *at == first {
            if let Some(d) = dim.iter_mut().find(|d| d.0 == at + width) {
                d.0 = *at;
            }
        }
    }
    ScreenRow { text, dim }
}

/// A whole ANSI screen as rows. Pure.
pub fn rows_from_ansi(screen: &str) -> Vec<ScreenRow> {
    screen.strip_suffix('\n').unwrap_or(screen).split('\n').map(row_from_ansi).collect()
}

/// Herdr's agent status as a cctabs status; `None` when the buffer should decide.
pub fn status_from_agent_status(s: Option<&str>) -> Option<SessionStatus> {
    match s {
        Some("working") => Some(SessionStatus::Active),
        Some("idle" | "done" | "blocked") => Some(SessionStatus::Idle),
        _ => None,
    }
}

/// Names for every pane. A pane alone in its tab is called by the tab's label (what the tab bar shows, and what `tab
/// rename` sets). In a split tab the panes share that label, so a pane's own label (`pane rename`) names it when it has
/// one, and the rest get their short id after the tab's label. A tab Herdr numbered itself (label = its number) counts
/// as unnamed.
pub fn pane_names(panes: &[HerdrPane], tabs: &[HerdrTab]) -> HashMap<String, String> {
    let mut out = HashMap::new();
    for group in group_by(panes, |p| p.tab_id.clone()) {
        let tab_id = &group[0].tab_id;
        let label = normalize_tab_name(tabs.iter().find(|t| &t.tab_id == tab_id).and_then(|t| t.label.as_deref()).unwrap_or(""));
        for p in &group {
            let id = block_id_of(&p.terminal_id);
            let short: String = id.chars().take(8).collect();
            let own = normalize_tab_name(p.label.as_deref().unwrap_or(""));
            let name = if group.len() == 1 {
                if label.is_empty() { short } else { label.clone() }
            } else if !own.is_empty() {
                own
            } else if !label.is_empty() {
                format!("{label} [{short}]")
            } else {
                short
            };
            out.insert(id, name);
        }
    }
    out
}

/// The Herdr workspace whose panes sit deepest at or above `dir`. Pure.
pub fn workspace_for_dir(dir: &str, panes: &[HerdrPane], platform: &str) -> Option<String> {
    // On Windows Herdr reports `C:\Users\…`; compare in path_key's form there.
    let d = path_key(dir, platform);
    let mut best = None;
    let mut best_len: isize = -1;
    for p in panes {
        let Some(cwd) = p.cwd.as_deref().filter(|c| !c.is_empty()) else { continue };
        let c = path_key(cwd, platform);
        if c.is_empty() {
            continue;
        }
        let prefix = if c.ends_with('/') { c.clone() } else { format!("{c}/") };
        if (d == c || d.starts_with(&prefix)) && c.len() as isize > best_len {
            best = Some(p.workspace_id.clone());
            best_len = c.len() as isize;
        }
    }
    best
}

/// A launch body longer than this goes into a script (see herdr_launch_line).
pub const HERDR_INLINE_MAX: usize = 600;

/// What a launch script holds.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ScriptKind {
    Sh,
    Cmd,
}

/// Writes a launch body somewhere and returns the path.
pub type WriteScript<'a> = &'a mut dyn FnMut(&str, ScriptKind) -> String;

/// What to run in a new Herdr pane to launch `command args` in `cwd`. Pure, but for `write_script`. `cd <dir> && exec
/// <argv>`, so the pane's shell becomes the launch, as in a Tabby tab. `pane run` refuses a line longer than the
/// terminal's canonical input limit (macOS: 1024 bytes), so a long `-c` body goes into a script the line sources; a
/// leading `true <marker>;` stays on the command line, which is how the process table recognises a suspended
/// placeholder.
pub fn herdr_launch_line(cwd: &str, command: &str, args: &[String], write_script: Option<WriteScript>, platform: &str) -> String {
    if platform == "win32" {
        return herdr_windows_launch_line(cwd, command, args, write_script);
    }
    let quote_all = |argv: Vec<&str>| argv.into_iter().map(shell_quote_arg).collect::<Vec<_>>().join(" ");
    if let Some(write) = write_script {
        if args.len() == 4 && args[2] == "-c" && args[3].encode_utf16().count() > HERDR_INLINE_MAX {
            let (marker, rest) = split_marker(&args[3], false);
            let file = write(rest, ScriptKind::Sh);
            let inner = format!("{marker}. {}", shell_quote_arg(&file));
            let argv: Vec<&str> = std::iter::once(command).chain(args[..3].iter().map(|s| s.as_str())).chain(std::iter::once(inner.as_str())).collect();
            return format!("cd {} && exec {}", shell_quote_arg(cwd), quote_all(argv));
        }
    }
    let argv: Vec<&str> = std::iter::once(command).chain(args.iter().map(|s| s.as_str())).collect();
    format!("cd {} && exec {}", shell_quote_arg(cwd), quote_all(argv))
}

/// PowerShell's literal string: single quotes, an inner one doubled.
pub fn ps_quote(arg: &str) -> String {
    format!("'{}'", arg.replace('\'', "''"))
}

/// The launch line for a Herdr pane on Windows, where panes run PowerShell (`pwsh` when installed, else Windows
/// PowerShell 5.1; Herdr 0.9.5): `cd … && exec …` means nothing there. `Set-Location`, then the call operator with
/// every argument a PowerShell literal string. The launch body goes into a script (Git Bash: `-c ". 'launch.sh'"`,
/// the suspended marker kept on the line; cmd.exe: `/k launch.cmd`), so no argument carries a double quote: the two
/// PowerShells pass an inner `"` to a native program differently (5.1 drops it, 7 escapes it, and `--%` is re-quoted
/// by 7), measured on windows-latest with Herdr 0.9.5 under both. No `exec`: the program runs as the pane shell's
/// child, which the ancestor walk that finds a tab's pane already allows for.
pub fn herdr_windows_launch_line(cwd: &str, command: &str, args: &[String], write_script: Option<WriteScript>) -> String {
    static BASH: OnceLock<Regex> = OnceLock::new();
    let bash = BASH.get_or_init(|| Regex::new(r"(?i)(^|[\\/])bash(\.exe)?$").unwrap());
    let mut argv: Vec<String> = args.to_vec();
    if let Some(write) = write_script {
        if bash.is_match(command) && args.len() == 4 && args[2] == "-c" {
            let (marker, rest) = split_marker(&args[3], true);
            let file = write(rest, ScriptKind::Sh).replace('\\', "/");
            argv = args[..3].to_vec();
            argv.push(format!("{marker}. {}", shell_quote_arg(&file)));
        } else if args.len() == 2 && args[0].eq_ignore_ascii_case("/k") {
            argv = vec!["/k".into(), write(&args[1], ScriptKind::Cmd)];
        }
    }
    let quoted: Vec<String> = std::iter::once(command.to_string()).chain(argv).map(|a| ps_quote(&a)).collect();
    format!("Set-Location -LiteralPath {}; & {}", ps_quote(cwd), quoted.join(" "))
}

/// A script for one launch body, in the temp folder; a shell one deletes itself as it starts.
fn write_launch_script(body: &str, kind: ScriptKind) -> Result<String> {
    let dir = make_temp_dir("cctabs-launch-")?;
    if kind == ScriptKind::Cmd {
        let file = dir.join("launch.cmd");
        std::fs::write(&file, format!("{body}\r\n"))?;
        return Ok(file.to_string_lossy().into_owned());
    }
    let file = dir.join("launch.sh");
    // Git Bash reads the folder with forward slashes (C:/Users/…/Temp/…).
    let dir_fwd = dir.to_string_lossy().replace('\\', "/");
    std::fs::write(&file, format!("rm -rf {}\n{body}\n", shell_quote_arg(&dir_fwd)))?;
    Ok(file.to_string_lossy().into_owned())
}

/// What `agent prompt --wait` reported.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PromptOutcome {
    Ok,
    Failed { code: Option<String>, message: String },
}

/// What `agent prompt --wait --timeout` said, as a PromptDelivery. Herdr waits up to five seconds for the agent to
/// start working and answers `agent_prompt_stalled` when it doesn't; a timeout after that means it was working. Pure.
pub fn delivery_from_prompt(outcome: &PromptOutcome) -> PromptDelivery {
    let d = |accepted, submitted, detail: String| PromptDelivery { accepted, submitted, observed: true, detail };
    match outcome {
        PromptOutcome::Ok => d(true, true, "Herdr: turn started".into()),
        PromptOutcome::Failed { code, message } => match code.as_deref() {
            Some("timeout") => d(true, true, "Herdr: turn started (still working)".into()),
            Some("agent_prompt_stalled") => d(true, false, "Herdr: no turn started".into()),
            c => d(false, false, format!("Herdr: {} ({message})", c.unwrap_or("error"))),
        },
    }
}

/// How many times `text` stands on screen as a sent message: a row `❯ <its first line>`. Pure.
fn times_sent(rows: &[ScreenRow], text: &str) -> usize {
    let first: String = text.trim_start().lines().next().unwrap_or("").trim_end().chars().take(30).collect();
    if first.is_empty() {
        return 0;
    }
    rows.iter().filter(|r| r.text.trim_start().strip_prefix('❯').is_some_and(|t| t.trim_start().starts_with(&first))).count()
}

/// Herdr can report `agent_prompt_stalled` for a turn it did not notice: the first message of a new tab, seen on
/// every tab on macOS 2026-12-23, with the answers already on screen. The message counts as sent only when the screen
/// proves it: the input box is empty again, and the message stands in the conversation once more than before. Pure.
fn sent_unnoticed(before: usize, rows: &[ScreenRow], text: &str) -> bool {
    matches!(read_input_draft(rows), DraftState::Empty { .. }) && times_sent(rows, text) > before
}

// ---- the adapter ----

#[derive(Default)]
struct HerdrState {
    last_panes: Vec<HerdrPane>,
    last_tabs: Vec<HerdrTab>,
    /// terminal id → shell pid. A shell's pid survives its execs, so this never goes stale.
    pid_by_terminal: HashMap<String, u32>,
    agents: Option<(Instant, HashMap<String, HerdrAgent>)>,
    self_id: Option<String>,
}

#[derive(Default)]
pub struct HerdrAdapter {
    state: Mutex<HerdrState>,
}

fn shell_pid_of(info: &Value) -> Option<u32> {
    info.get("process_info").and_then(|p| p.get("shell_pid")).and_then(|p| p.as_f64()).map(|p| p as u32)
}

impl HerdrAdapter {
    pub fn new() -> HerdrAdapter {
        HerdrAdapter::default()
    }

    fn st(&self) -> std::sync::MutexGuard<'_, HerdrState> {
        self.state.lock().unwrap_or_else(|e| e.into_inner())
    }

    fn panes(&self) -> Result<Vec<HerdrPane>> {
        let r = herdr_sync("Reading Herdr panes", &["pane", "list"], TIMEOUT_MS)?;
        let Some(list) = r.get("panes").filter(|p| p.is_array()) else {
            return Err(HerdrCommandError::new("Reading Herdr panes", None, "the answer has no `panes` list").into());
        };
        let panes: Vec<HerdrPane> = serde_json::from_value(list.clone()).map_err(|e| HerdrCommandError::new("Reading Herdr panes", None, e.to_string()))?;
        let tabs: Vec<HerdrTab> = herdr_sync("Reading Herdr tabs", &["tab", "list"], TIMEOUT_MS)
            .ok()
            .and_then(|t| serde_json::from_value(t.get("tabs").cloned().unwrap_or(Value::Null)).ok())
            .unwrap_or_default();
        {
            let mut st = self.st();
            st.last_panes = panes.clone();
            st.last_tabs = tabs;
        }
        for p in &panes {
            if self.st().pid_by_terminal.contains_key(&p.terminal_id) {
                continue;
            }
            // Without a pid cctabs falls back to argv matching.
            if let Ok(info) = herdr_sync("Reading a Herdr pane", &["pane", "process-info", "--pane", &p.pane_id], 10_000) {
                if let Some(pid) = shell_pid_of(&info) {
                    self.st().pid_by_terminal.insert(p.terminal_id.clone(), pid);
                }
            }
        }
        Ok(panes)
    }

    fn pane_of(&self, block_id: &str) -> Result<Option<HerdrPane>> {
        let tid = terminal_id_of(block_id);
        if let Some(p) = self.st().last_panes.iter().find(|p| p.terminal_id == tid) {
            return Ok(Some(p.clone()));
        }
        Ok(self.panes()?.into_iter().find(|p| p.terminal_id == tid))
    }

    fn pane_id_of(&self, block_id: &str) -> Result<String> {
        match self.pane_of(block_id)? {
            Some(p) => Ok(p.pane_id),
            None => Err(HerdrCommandError::new("Finding a Herdr pane", Some("not_found".into()), format!("no pane has terminal {}", terminal_id_of(block_id))).into()),
        }
    }

    fn panes_in_tab(&self, tab_id: &str) -> usize {
        self.st().last_panes.iter().filter(|x| x.tab_id == tab_id).count()
    }

    fn to_blocks(&self, panes: &[HerdrPane]) -> Vec<Block> {
        let pids = self.st().pid_by_terminal.clone();
        panes
            .iter()
            .filter(|p| pids.get(&p.terminal_id).map(|&pid| pid_alive(pid)).unwrap_or(true))
            .map(|p| {
                let pid = pids.get(&p.terminal_id).copied();
                let mut meta = HashMap::from([("herdr:paneId".to_string(), p.pane_id.clone()), ("herdr:tabId".to_string(), p.tab_id.clone())]);
                let cwd = p.foreground_cwd.as_deref().filter(|c| !c.is_empty()).or(p.cwd.as_deref().filter(|c| !c.is_empty()));
                if let Some(c) = cwd {
                    meta.insert("cmd:cwd".into(), c.into());
                }
                let id = block_id_of(&p.terminal_id);
                Block { blockid: id.clone(), tabid: id, view: "term".into(), meta: Some(meta), pid, shell_pid: pid, runs_here: None, color: None }
            })
            .collect()
    }

    fn read_screen(&self, block_id: &str, ansi: bool) -> Result<String> {
        let pane = self.pane_id_of(block_id)?;
        let mut args = vec!["pane", "read", pane.as_str(), "--source", "visible"];
        if ansi {
            args.extend(["--format", "ansi"]);
        }
        herdr_text("Reading a Herdr pane", &args, 15_000)
    }

    fn agent_of(&self, block_id: &str) -> Option<HerdrAgent> {
        let stale = self.st().agents.as_ref().map(|(at, _)| at.elapsed() > Duration::from_millis(2000)).unwrap_or(true);
        if stale {
            let mut by_terminal = HashMap::new();
            // On failure, fall back to the buffer.
            if let Ok(r) = herdr_sync("Reading Herdr agents", &["agent", "list"], TIMEOUT_MS) {
                for a in r.get("agents").and_then(|a| a.as_array()).into_iter().flatten() {
                    if let Ok(a) = serde_json::from_value::<HerdrAgent>(a.clone()) {
                        if let Some(t) = a.terminal_id.clone().filter(|t| !t.is_empty()) {
                            by_terminal.insert(t, a);
                        }
                    }
                }
            }
            self.st().agents = Some((Instant::now(), by_terminal));
        }
        self.st().agents.as_ref().and_then(|(_, m)| m.get(&terminal_id_of(block_id)).cloned())
    }

    /// The workspace a new tab for `dir` goes into: the one cctabs runs in, else one already holding panes at or above
    /// `dir`, else a new one named after the folder — whose own first tab then becomes the new tab, so it isn't left
    /// beside it as an empty shell.
    fn workspace_for(&self, dir: &str, wanted: Option<&str>) -> Result<(String, Option<(HerdrTab, HerdrPane)>)> {
        if let Some(name) = wanted.filter(|w| !w.is_empty()) {
            let r = herdr_sync("Reading Herdr workspaces", &["workspace", "list"], TIMEOUT_MS)?;
            let all: Vec<HerdrWorkspace> = serde_json::from_value(r.get("workspaces").cloned().unwrap_or(Value::Null)).unwrap_or_default();
            return match all.into_iter().find(|w| w.workspace_id == name || w.label.as_deref() == Some(name)) {
                Some(w) => Ok((w.workspace_id, None)),
                None => self.new_workspace(dir, name),
            };
        }
        let own = self.current_workspace_id()?;
        if !own.is_empty() {
            return Ok((own, None));
        }
        let last = self.st().last_panes.clone();
        let panes = if last.is_empty() { self.panes()? } else { last };
        if let Some(found) = workspace_for_dir(dir, &panes, platform_name()) {
            return Ok((found, None));
        }
        let base = Path::new(dir).file_name().map(|n| n.to_string_lossy().into_owned()).filter(|n| !n.is_empty()).unwrap_or_else(|| dir.to_string());
        self.new_workspace(dir, &base)
    }

    /// A new workspace, with the first tab Herdr puts in it.
    fn new_workspace(&self, dir: &str, label: &str) -> Result<(String, Option<(HerdrTab, HerdrPane)>)> {
        let r = herdr_sync("Opening a Herdr workspace", &["workspace", "create", "--cwd", dir, "--label", label, "--no-focus"], TIMEOUT_MS)?;
        let ws = r.get("workspace").and_then(|w| w.get("workspace_id")).and_then(|w| w.as_str()).unwrap_or("").to_string();
        let tab = r.get("tab").filter(|t| t.is_object()).and_then(|t| serde_json::from_value::<HerdrTab>(t.clone()).ok());
        let pane = r.get("root_pane").filter(|t| t.is_object()).and_then(|t| serde_json::from_value::<HerdrPane>(t.clone()).ok());
        Ok((ws, tab.zip(pane)))
    }

    /// Bring a pane's tab to the front.
    pub fn focus(&self, block_id: &str) -> Result<()> {
        if let Some(p) = self.pane_of(block_id)? {
            herdr_async("Switching Herdr tab", &["tab", "focus", &p.tab_id], TIMEOUT_MS)?;
        }
        Ok(())
    }
}

impl TerminalAdapter for HerdrAdapter {
    fn implements(&self, m: AdapterMethod) -> bool {
        // No tab colours or tab reordering in Herdr's CLI, and no second look at a draft: its screen shows dimming.
        !matches!(m, AdapterMethod::ReorderTabs | AdapterMethod::SetTabColor | AdapterMethod::ConfirmDraft)
    }

    fn close_socket(&self) {}

    fn blocks_list(&self) -> Result<Vec<Block>> {
        let p = self.panes()?;
        Ok(self.to_blocks(&p))
    }

    fn scrollback(&self, block_id: &str, last_n: usize) -> String {
        let read = || -> Result<String> {
            let pane = self.pane_id_of(block_id)?;
            let n = last_n.to_string();
            let out = herdr_text("Reading a Herdr pane", &["pane", "read", &pane, "--source", "recent", "--lines", &n], 15_000)?;
            let mut rows: Vec<&str> = out.strip_suffix('\n').unwrap_or(&out).split('\n').collect();
            while rows.last().map(|r| r.trim().is_empty()).unwrap_or(false) {
                rows.pop();
            }
            let from = if last_n == 0 { 0 } else { rows.len().saturating_sub(last_n) };
            Ok(rows[from..].join("\n"))
        };
        read().unwrap_or_default()
    }

    fn confirm_scrollback_empty(&self, block_id: &str, attempts: u32, interval_ms: u64) -> bool {
        for i in 0..attempts {
            if !self.scrollback(block_id, 10).trim().is_empty() {
                return false;
            }
            if i + 1 < attempts {
                std::thread::sleep(Duration::from_millis(interval_ms));
            }
        }
        true
    }

    fn detect_session_status(&self, block_id: &str) -> Result<SessionStatus> {
        let buffer = classify_terminal_buffer(&self.scrollback(block_id, 200));
        let native = status_from_agent_status(self.agent_of(block_id).and_then(|a| a.agent_status).as_deref());
        match native {
            Some(n) if !matches!(buffer, SessionStatus::Terminal | SessionStatus::Unreadable | SessionStatus::Suspended) => Ok(n),
            _ => Ok(buffer),
        }
    }

    fn delete_block(&self, block_id: &str) -> Result<()> {
        let Some(p) = self.pane_of(block_id)? else { return Ok(()) };
        let alone = self.panes_in_tab(&p.tab_id) <= 1;
        let args: Vec<&str> = if alone { vec!["tab", "close", &p.tab_id] } else { vec!["pane", "close", &p.pane_id] };
        match herdr_sync("Closing a Herdr pane", &args, TIMEOUT_MS) {
            Ok(_) => Ok(()),
            Err(err) => {
                static GONE: OnceLock<Regex> = OnceLock::new();
                let gone = GONE.get_or_init(|| Regex::new("not_found|unknown").unwrap());
                if err.downcast_ref::<HerdrCommandError>().and_then(|e| e.code.as_deref()).map(|c| !c.is_empty() && gone.is_match(c)).unwrap_or(false) {
                    return Ok(());
                }
                Err(err)
            }
        }
    }

    fn new_tab(&self, _focus_window_id: Option<&str>) -> Result<bool> {
        let ws = self.current_workspace_id()?;
        let mut args = vec!["tab", "create"];
        if !ws.is_empty() {
            args.extend(["--workspace", ws.as_str()]);
        }
        args.push("--focus");
        herdr_async("Opening a Herdr tab", &args, TIMEOUT_MS)?;
        Ok(true)
    }

    fn wait_for_new_block(&self, before_ids: &HashSet<String>, timeout_ms: u64) -> Result<Option<NewBlock>> {
        let deadline = Instant::now() + Duration::from_millis(timeout_ms);
        while Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(250));
            for b in self.blocks_list()? {
                if !before_ids.contains(&b.blockid) {
                    return Ok(Some(NewBlock { block_id: b.blockid, tab_id: b.tabid }));
                }
            }
        }
        Ok(None)
    }

    fn rename_tab(&self, tab_id: &str, name: &str) -> Result<()> {
        let Some(p) = self.pane_of(tab_id)? else {
            return Err(HerdrCommandError::new("Renaming a Herdr tab", Some("not_found".into()), format!("no pane has terminal {}", terminal_id_of(tab_id))).into());
        };
        let split = self.panes_in_tab(&p.tab_id) > 1;
        let args: Vec<&str> = if split { vec!["pane", "rename", &p.pane_id, name] } else { vec!["tab", "rename", &p.tab_id, name] };
        herdr_async("Renaming a Herdr tab", &args, TIMEOUT_MS)?;
        Ok(())
    }

    fn open_tab_direct(&self, opts: &OpenTabOpts) -> Option<Result<NewBlock>> {
        Some((|| {
            let cwd = real_or(&opts.cwd);
            let (ws, fresh) = self.workspace_for(&cwd, opts.workspace.as_deref())?;
            let pane = match fresh {
                Some((tab, pane)) => {
                    herdr_async("Naming a Herdr tab", &["tab", "rename", &tab.tab_id, &opts.title], TIMEOUT_MS)?;
                    if !opts.background {
                        let _ = herdr_async("Switching Herdr tab", &["tab", "focus", &tab.tab_id], TIMEOUT_MS);
                    }
                    Some(pane)
                }
                None => {
                    let r = herdr_async(
                        "Opening a Herdr tab",
                        &["tab", "create", "--workspace", &ws, "--cwd", &cwd, "--label", &opts.title, if opts.background { "--no-focus" } else { "--focus" }],
                        TIMEOUT_MS,
                    )?;
                    r.get("root_pane").filter(|p| p.is_object()).and_then(|p| serde_json::from_value::<HerdrPane>(p.clone()).ok())
                }
            };
            let Some(pane) = pane.filter(|p| !p.terminal_id.is_empty()) else {
                return Err(HerdrCommandError::new("Opening a Herdr tab", None, "Herdr returned no pane").into());
            };
            // Found by argv instead when this fails.
            if let Ok(info) = herdr_sync("Reading a Herdr pane", &["pane", "process-info", "--pane", &pane.pane_id], 10_000) {
                if let Some(pid) = shell_pid_of(&info) {
                    self.st().pid_by_terminal.insert(pane.terminal_id.clone(), pid);
                }
            }
            // The pane starts the user's shell; `exec` the launch from it, so the shell process BECOMES the launch
            // (see herdr_launch_line).
            let mut script_err: Option<anyhow::Error> = None;
            let mut write = |body: &str, kind: ScriptKind| match write_launch_script(body, kind) {
                Ok(f) => f,
                Err(e) => {
                    script_err = Some(e);
                    String::new()
                }
            };
            let line = herdr_launch_line(&cwd, &opts.command, &opts.args, Some(&mut write), platform_name());
            if let Some(e) = script_err {
                return Err(e);
            }
            herdr_quiet("Starting the tab", &["pane", "run", &pane.pane_id, &line], TIMEOUT_MS)?;
            let id = block_id_of(&pane.terminal_id);
            Ok(NewBlock { block_id: id.clone(), tab_id: id })
        })())
    }

    fn backend_capabilities(&self) -> Option<Vec<String>> {
        // No tab colours or tab reordering in Herdr's CLI.
        Some(["stable-pid", "screen", "spawn-waits-for-pty", "tab-focus", "native-prompt"].map(String::from).to_vec())
    }

    fn screen_text(&self, block_id: &str) -> Option<Option<String>> {
        Some(self.read_screen(block_id, false).ok().map(|s| s.strip_suffix('\n').map(String::from).unwrap_or(s)))
    }

    fn input_draft(&self, block_id: &str) -> Option<DraftState> {
        Some(match self.read_screen(block_id, true) {
            Ok(s) => read_input_draft(&rows_from_ansi(&s)),
            Err(e) => DraftState::Unknown { why: format!("could not read the screen: {e}") },
        })
    }

    fn submit_prompt(&self, block_id: &str, text: &str, _wait_sec: Option<u64>) -> Option<Result<Option<PromptDelivery>>> {
        Some((|| {
            // Only for a pane Herdr recognises as an agent; anything else goes the ordinary way (typed, then Enter).
            if self.agent_of(block_id).is_none() {
                return Ok(None);
            }
            let pane = self.pane_id_of(block_id)?;
            let rows = || self.read_screen(block_id, true).map(|s| rows_from_ansi(&s));
            // Unreadable now: nothing on screen later can count as proof.
            let before = rows().map_or(usize::MAX, |r| times_sent(&r, text));
            // Herdr gives the agent five seconds to start working before it calls the prompt stalled; a timeout just
            // after that means it is working.
            let outcome = match herdr_async("Sending to a Herdr agent", &["agent", "prompt", &pane, text, "--wait", "--timeout", "7000"], 30_000) {
                Ok(_) => PromptOutcome::Ok,
                Err(err) => match err.downcast_ref::<HerdrCommandError>() {
                    Some(e) => PromptOutcome::Failed { code: e.code.clone(), message: e.to_string() },
                    None => PromptOutcome::Failed { code: None, message: err.to_string() },
                },
            };
            let mut delivery = delivery_from_prompt(&outcome);
            if delivery.accepted && !delivery.submitted && rows().is_ok_and(|r| sent_unnoticed(before, &r, text)) {
                delivery.submitted = true;
                delivery.detail = "Herdr: sent, seen on screen".into();
            }
            Ok(Some(delivery))
        })())
    }

    fn send_input(&self, block_id: &str, text: &str) -> Result<Value> {
        // Verbatim to the PTY: control bytes and `\r` pass through.
        let pane = self.pane_id_of(block_id)?;
        herdr_quiet("Sending to a Herdr pane", &["pane", "send-text", &pane, text], TIMEOUT_MS)?;
        Ok(Value::Null)
    }

    fn get_all_data(&self) -> Result<AllData> {
        let panes = self.panes()?;
        let blocks = self.to_blocks(&panes);
        let mut tabs_by_id: HashMap<String, Vec<Block>> = HashMap::new();
        let mut tab_order = vec![];
        for b in &blocks {
            if !tabs_by_id.contains_key(&b.tabid) {
                tab_order.push(b.tabid.clone());
            }
            tabs_by_id.insert(b.tabid.clone(), vec![b.clone()]);
        }
        let tabs = self.st().last_tabs.clone();
        let tab_names: HashMap<String, String> = pane_names(&panes, &tabs).into_iter().filter(|(id, _)| tabs_by_id.contains_key(id)).collect();
        // Ids only when the labels can't be read.
        let ws_labels: HashMap<String, String> = herdr_sync("Reading Herdr workspaces", &["workspace", "list"], TIMEOUT_MS)
            .ok()
            .and_then(|r| serde_json::from_value::<Vec<HerdrWorkspace>>(r.get("workspaces").cloned().unwrap_or(Value::Null)).ok())
            .unwrap_or_default()
            .into_iter()
            .map(|w| {
                let label = w.label.clone().unwrap_or_else(|| w.workspace_id.clone());
                (w.workspace_id, label)
            })
            .collect();
        let mut by_ws: Vec<WorkspaceData> = vec![];
        for p in &panes {
            let id = block_id_of(&p.terminal_id);
            if !tabs_by_id.contains_key(&id) {
                continue;
            }
            match by_ws.iter_mut().find(|w| w.oid == p.workspace_id) {
                Some(w) => w.tabids.push(id),
                None => by_ws.push(WorkspaceData {
                    oid: p.workspace_id.clone(),
                    name: ws_labels.get(&p.workspace_id).cloned().unwrap_or_else(|| p.workspace_id.clone()),
                    tabids: vec![id],
                }),
            }
        }
        let workspaces = by_ws.into_iter().map(|w| Workspace { windowid: w.oid.clone(), workspacedata: w }).collect();
        Ok(AllData { blocks, tabs_by_id, tab_order, workspaces, tab_names })
    }

    fn resolve_tab(&self, query: &str, tab_ids: &[String], tab_names: &HashMap<String, String>, exact: bool) -> Result<Vec<String>> {
        if query == "." || query == "self" {
            let me = self.current_tab_id()?;
            return Ok(if me.is_empty() { vec![] } else { vec![me] });
        }
        if tab_ids.iter().any(|t| t == query) {
            return Ok(vec![query.to_string()]);
        }
        Ok(match_tabs_by_name(query, tab_ids, tab_names, exact))
    }

    fn resolve_block(&self, query: &str, blocks: &[Block]) -> Vec<Block> {
        let q = block_id_of(query);
        blocks.iter().filter(|b| b.blockid.starts_with(&q)).cloned().collect()
    }

    fn resolve_workspace(&self, workspaces: &[Workspace], query: &str) -> Vec<WorkspaceMatch> {
        let q = query.to_lowercase();
        workspaces
            .iter()
            .filter(|w| w.workspacedata.oid == query || w.workspacedata.name.to_lowercase() == q)
            .map(|w| WorkspaceMatch { data: w.workspacedata.clone(), window_id: w.windowid.clone() })
            .collect()
    }

    /// The pane cctabs runs in: by pid first (the pane whose shell is one of our ancestors), then HERDR_PANE_ID, which
    /// Herdr exports into every pane.
    fn current_tab_id(&self) -> Result<String> {
        if let Some(s) = self.st().self_id.clone() {
            return Ok(s);
        }
        let ancestors: HashSet<u32> = walk_ancestor_pids(std::process::id(), 32).into_iter().collect();
        let blocks = self.blocks_list()?;
        let by_pid = blocks.iter().find(|b| b.shell_pid.map(|p| ancestors.contains(&p)).unwrap_or(false)).map(|b| b.blockid.clone());
        let env_pane = std::env::var("HERDR_PANE_ID").ok().filter(|e| !e.is_empty());
        let by_env = env_pane.and_then(|e| self.st().last_panes.iter().find(|p| p.pane_id == e).map(|p| block_id_of(&p.terminal_id)));
        let me = by_pid.or(by_env).unwrap_or_default();
        self.st().self_id = Some(me.clone());
        Ok(me)
    }

    fn current_block_id(&self) -> Result<String> {
        self.current_tab_id()
    }

    fn current_workspace_id(&self) -> Result<String> {
        if std::env::var("HERDR_ENV").ok().as_deref() != Some("1") {
            return Ok(String::new());
        }
        let me = self.current_tab_id()?;
        if !me.is_empty() {
            if let Some(w) = self.pane_of(&me)?.map(|p| p.workspace_id).filter(|w| !w.is_empty()) {
                return Ok(w);
            }
        }
        Ok(std::env::var("HERDR_WORKSPACE_ID").ok().filter(|w| !w.is_empty()).unwrap_or_default())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn env(pairs: &'static [(&'static str, &'static str)]) -> impl Fn(&str) -> Option<String> {
        move |k: &str| pairs.iter().find(|(a, _)| *a == k).map(|(_, v)| v.to_string())
    }
    fn strs(v: &[&str]) -> Vec<String> {
        v.iter().map(|s| s.to_string()).collect()
    }

    // parseReply
    #[test]
    fn returns_result() {
        assert_eq!(parse_reply("x", r#"{"id":"a","result":{"panes":[]}}"#, "", "0").unwrap(), serde_json::json!({ "panes": [] }));
    }
    #[test]
    fn throws_herdrs_own_error_with_its_code() {
        let e = parse_reply("x", "", r#"{"id":"a","error":{"code":"server_not_running","message":"no herdr server"}}"#, "1").unwrap_err();
        assert_eq!(e.code.as_deref(), Some("server_not_running"));
    }
    #[test]
    fn throws_on_no_json_at_all() {
        assert!(parse_reply("x", "unknown option: w1:p2", "", "2").unwrap_err().to_string().contains("unknown option"));
    }

    // ids
    #[test]
    fn drops_and_restores_the_term_prefix() {
        assert_eq!(block_id_of("term_661eeca6de5152"), "661eeca6de5152");
        assert_eq!(terminal_id_of("661eeca6de5152"), "term_661eeca6de5152");
        assert_eq!(terminal_id_of("term_661eeca6de5152"), "term_661eeca6de5152");
    }

    // herdrBin
    #[test]
    fn prefers_cctabs_herdr_bin_then_the_one_herdr_names_in_its_panes() {
        assert_eq!(herdr_bin(&env(&[("CCTABS_HERDR_BIN", "/x/herdr"), ("HERDR_BIN_PATH", "/y/herdr")])), "/x/herdr");
        assert_eq!(herdr_bin(&env(&[("HERDR_BIN_PATH", "/y/herdr")])), "/y/herdr");
        assert_eq!(herdr_bin(&env(&[])), "herdr");
    }

    // rowFromAnsi
    #[test]
    fn finds_dim_text_claudes_prompt_suggestion_as_herdr_renders_it() {
        // measured 2026-12-06, Herdr 0.9.5: `❯ ` then ESC[0m ESC[2m <suggestion> ESC[0m
        let row = row_from_ansi("\x1b[38;2;153;153;153m❯\x1b[0m \x1b[0m\x1b[2mReply with exactly RW-4\x1b[0m\r");
        assert_eq!(row.text, "❯ Reply with exactly RW-4");
        assert_eq!(row.dim, vec![(2, 25)]);
    }
    #[test]
    fn the_cursor_on_a_placeholders_first_letter_is_not_typed_text() {
        // measured 2026-12-23, Herdr 0.9.5 on Linux, Claude Code 2.1.357
        let rule = "─".repeat(40);
        let read = |line: &str| read_input_draft(&[row_from_ansi(&rule), row_from_ansi(line), row_from_ansi(&rule)]);
        assert_eq!(read("❯\u{a0}\x1b[0m\x1b[7mT\x1b[0m\x1b[2mry \"fix lint errors\"\x1b[0m\r"), DraftState::Empty { suggestion: None });
        assert_eq!(
            read("❯\u{a0}\x1b[0m\x1b[7mr\x1b[0m\x1b[2mun the tests\x1b[0m\r"),
            DraftState::Empty { suggestion: Some("run the tests".into()) }
        );
    }
    #[test]
    fn typed_text_before_the_cursor_is_still_a_draft() {
        let rule = "─".repeat(40);
        let read = |line: &str| read_input_draft(&[row_from_ansi(&rule), row_from_ansi(line), row_from_ansi(&rule)]);
        for line in [
            "❯ T\x1b[7mr\x1b[0m\x1b[2my this\x1b[0m", // one letter typed, the cursor on a completion after it
            "❯ T\x1b[7m \x1b[0m",
            "❯ \x1b[7mT\x1b[0mry this",                // cursor moved back to the start of a typed line
            "❯ T",
        ] {
            assert!(matches!(read(line), DraftState::Draft { .. }), "{line:?}");
        }
    }
    #[test]
    fn typed_text_is_not_dim() {
        assert_eq!(row_from_ansi("❯ typed draft\r"), ScreenRow { text: "❯ typed draft".into(), dim: vec![] });
    }
    #[test]
    fn skips_colour_arguments_so_38_2_2_is_not_dim() {
        assert!(row_from_ansi("\x1b[38;2;2;2;2mhi\x1b[0m").dim.is_empty());
        assert!(row_from_ansi("\x1b[38;5;2mhi\x1b[0m").dim.is_empty());
    }
    #[test]
    fn sgr_22_ends_dim_osc_is_dropped() {
        assert_eq!(row_from_ansi("\x1b]0;title\x07a\x1b[2mb\x1b[22mc"), ScreenRow { text: "abc".into(), dim: vec![(1, 2)] });
    }

    // input box from an ANSI screen
    #[test]
    fn a_suggestion_reads_as_an_empty_box() {
        let rule = "─".repeat(20);
        let rows = rows_from_ansi(&[rule.as_str(), "❯ \x1b[2mReply with exactly RW-4\x1b[0m", &rule].join("\n"));
        assert_eq!(read_input_draft(&rows), DraftState::Empty { suggestion: Some("Reply with exactly RW-4".into()) });
    }
    #[test]
    fn typed_text_reads_as_a_draft() {
        let rule = "─".repeat(20);
        let rows = rows_from_ansi(&[rule.as_str(), "❯ my half-typed note", &rule].join("\n"));
        assert!(matches!(read_input_draft(&rows), DraftState::Draft { ref text, .. } if text == "my half-typed note"));
    }

    // statusFromAgentStatus
    #[test]
    fn maps_herdr_states() {
        assert_eq!(status_from_agent_status(Some("working")), Some(SessionStatus::Active));
        assert_eq!(status_from_agent_status(Some("idle")), Some(SessionStatus::Idle));
        assert_eq!(status_from_agent_status(Some("done")), Some(SessionStatus::Idle));
        assert_eq!(status_from_agent_status(Some("blocked")), Some(SessionStatus::Idle));
        assert_eq!(status_from_agent_status(Some("unknown")), None);
        assert_eq!(status_from_agent_status(None), None);
    }

    // paneNames
    fn pane(id: &str, tab: &str, label: Option<&str>) -> HerdrPane {
        HerdrPane { pane_id: format!("w1:{id}"), tab_id: tab.into(), workspace_id: "w1".into(), terminal_id: format!("term_{id}aaaaaaaaaa"), label: label.map(String::from), ..Default::default() }
    }
    fn htab(label: &str) -> HerdrTab {
        HerdrTab { tab_id: "t1".into(), workspace_id: "w1".into(), label: Some(label.into()), pane_count: None }
    }
    #[test]
    fn a_pane_alone_in_its_tab_is_called_by_the_tab_label() {
        assert_eq!(pane_names(&[pane("p1", "t1", None)], &[htab("api")])["p1aaaaaaaaaa"], "api");
    }
    #[test]
    fn split_panes_own_label_else_the_tab_label_plus_short_id() {
        let n = pane_names(&[pane("p1", "t1", Some("left")), pane("p2", "t1", None)], &[htab("api")]);
        assert_eq!(n["p1aaaaaaaaaa"], "left");
        assert_eq!(n["p2aaaaaaaaaa"], "api [p2aaaaaa]");
    }

    // workspaceForDir
    fn p(ws: &str, cwd: &str) -> HerdrPane {
        HerdrPane { pane_id: format!("{ws}:p1"), tab_id: format!("{ws}:t1"), workspace_id: ws.into(), terminal_id: format!("term_{ws}"), cwd: Some(cwd.into()), ..Default::default() }
    }
    #[test]
    fn the_deepest_workspace_at_or_above_the_folder() {
        assert_eq!(workspace_for_dir("/src/app/pkg", &[p("w1", "/src"), p("w2", "/src/app"), p("w3", "/other")], "darwin").as_deref(), Some("w2"));
        assert_eq!(workspace_for_dir("/src/appx", &[p("w2", "/src/app")], "darwin"), None);
    }

    // herdrLaunchLine
    #[test]
    fn cd_then_exec_the_argv() {
        assert_eq!(herdr_launch_line("/a b", "/bin/zsh", &strs(&["-l", "-i", "-c", "claude"]), None, "darwin"), "cd '/a b' && exec '/bin/zsh' '-l' '-i' '-c' 'claude'");
    }
    #[test]
    fn a_long_body_goes_into_a_script_keeping_the_suspended_marker_on_the_line() {
        let body = format!("true cctabs-suspended abc; {}", "x".repeat(HERDR_INLINE_MAX));
        let mut written = String::new();
        let mut w = |b: &str, _: ScriptKind| {
            written = b.to_string();
            "/tmp/s.sh".to_string()
        };
        let line = herdr_launch_line("/d", "/bin/zsh", &strs(&["-l", "-i", "-c", &body]), Some(&mut w), "darwin");
        assert_eq!(line, "cd '/d' && exec '/bin/zsh' '-l' '-i' '-c' 'true cctabs-suspended abc; . '\\''/tmp/s.sh'\\'''");
        assert_eq!(written, "x".repeat(HERDR_INLINE_MAX));
    }

    // herdrLaunchLine on Windows (PowerShell panes)
    const BASH: &str = "C:\\Program Files\\Git\\bin\\bash.exe";
    #[test]
    fn set_location_the_call_operator_and_the_body_in_a_script_no_double_quote_on_the_line() {
        let mut written = String::new();
        let mut w = |b: &str, _: ScriptKind| {
            written = b.to_string();
            "C:\\Users\\dev x\\s.sh".to_string()
        };
        let line = herdr_launch_line("C:\\Users\\dev\\it's", BASH, &strs(&["-l", "-i", "-c", "claude --name \"a b\""]), Some(&mut w), "win32");
        assert_eq!(line, "Set-Location -LiteralPath 'C:\\Users\\dev\\it''s'; & 'C:\\Program Files\\Git\\bin\\bash.exe' '-l' '-i' '-c' '. ''C:/Users/dev x/s.sh'''");
        assert!(!line.contains('"'));
        assert_eq!(written, "claude --name \"a b\"");
    }
    #[test]
    fn keeps_the_suspended_marker_on_the_line() {
        let mut w = |_: &str, _: ScriptKind| "C:\\T\\s.sh".to_string();
        let line = herdr_windows_launch_line("C:\\d", BASH, &strs(&["-l", "-i", "-c", "true cctabs-suspended abc; sleep 1"]), Some(&mut w));
        assert_eq!(line, "Set-Location -LiteralPath 'C:\\d'; & 'C:\\Program Files\\Git\\bin\\bash.exe' '-l' '-i' '-c' 'true cctabs-suspended abc; . ''C:/T/s.sh'''");
    }
    #[test]
    fn cmd_exe_runs_its_body_from_a_cmd_script() {
        let mut kind = None;
        let mut w = |_: &str, k: ScriptKind| {
            kind = Some(k);
            "C:\\T\\launch.cmd".to_string()
        };
        let line = herdr_windows_launch_line("C:\\d", "C:\\Windows\\System32\\cmd.exe", &strs(&["/k", "set \"A=1\" && claude"]), Some(&mut w));
        assert_eq!(line, "Set-Location -LiteralPath 'C:\\d'; & 'C:\\Windows\\System32\\cmd.exe' '/k' 'C:\\T\\launch.cmd'");
        assert_eq!(kind, Some(ScriptKind::Cmd));
    }
    #[test]
    fn ps_quote_doubles_a_single_quote() {
        assert_eq!(ps_quote("a'b"), "'a''b'");
    }
    #[test]
    fn workspace_for_dir_compares_windows_paths_case_and_slash_blind() {
        assert_eq!(workspace_for_dir("c:/users/dev/src/app", &[p("w1", "C:\\Users\\dev\\src"), p("w2", "C:\\Users\\dev\\src\\app\\")], "win32").as_deref(), Some("w2"));
        assert_eq!(workspace_for_dir("C:\\Users\\dev\\srcx", &[p("w1", "C:\\Users\\dev\\src")], "win32"), None);
    }

    // deliveryFromPrompt
    #[test]
    fn reads_herdrs_outcomes() {
        let f = |code: &str, message: &str| PromptOutcome::Failed { code: Some(code.into()), message: message.into() };
        assert!(delivery_from_prompt(&PromptOutcome::Ok).submitted);
        assert!(delivery_from_prompt(&f("timeout", "")).submitted);
        let s = delivery_from_prompt(&f("agent_prompt_stalled", ""));
        assert_eq!((s.accepted, s.submitted), (true, false));
        let b = delivery_from_prompt(&f("agent_blocked", "a dialog"));
        assert_eq!((b.accepted, b.submitted), (false, false));
    }
    #[test]
    fn a_message_in_the_conversation_counts_as_sent_and_one_left_in_the_box_does_not() {
        let rule = "─".repeat(40);
        let screen = |conversation: &str, input: &str| rows_from_ansi(&format!("{conversation}\n{rule}\n❯ {input}\n{rule}\n  ⏵⏵ auto mode on"));
        let msg = "We picked teal as the button colour. Just confirm.\nSecond line.";
        let sent = "❯ We picked teal as the button colour. Just confirm.\n  Second line.\n\n⏺ Got it.";
        assert!(sent_unnoticed(0, &screen(sent, ""), msg));
        // Still in the box, or gone without a trace.
        assert!(!sent_unnoticed(0, &screen("", "We picked teal as the button colour. Just confirm."), msg));
        assert!(!sent_unnoticed(0, &screen("", ""), msg));
        // The same words sent earlier prove nothing, nor does a screen that could not be read before.
        assert!(!sent_unnoticed(1, &screen(sent, ""), msg));
        assert!(!sent_unnoticed(usize::MAX, &screen(sent, ""), msg));
    }
}
