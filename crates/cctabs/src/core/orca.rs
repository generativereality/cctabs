//! Port of `src/core/orca.ts`: the cctabs adapter for Orca (https://onorca.dev), driven entirely through its own
//! `orca` CLI and the JSON envelope every command returns with `--json`. Nothing of ours runs inside Orca: unlike Tabby
//! there is no plugin to install, and no capability here depends on one.
//!
//! Model mapping:
//!   - a cctabs block/tab is one Orca terminal PANE, addressed by its runtime handle (`term_…`). Orca tabs can be
//!     split, and each pane runs its own agent, so the pane is the unit a Claude session lives in.
//!   - a cctabs workspace is an Orca workspace (worktree or folder). Orca only opens terminals inside one, so a new tab
//!     goes into the workspace that contains its directory and `cd`s the rest of the way.
//!
//! Where Orca knows more than the screen does, it is asked instead:
//!   - the shell pid comes from `terminal create` / `diagnostics memory`, which is what makes `stable-pid` true here
//!     without any plugin;
//!   - session status comes from Orca's agent hooks (`worktree ps`), with the buffer heuristics only as a fallback;
//!   - a prompt is delivered with Orca's agent-aware `terminal send --enter`, which bracket-pastes it and reports
//!     whether the turn started;
//!   - "which tab am I in" is `ORCA_TERMINAL_HANDLE`, checked against our own ancestry so an inherited variable can't
//!     mislead.
//!
//! The TS `capabilities` test imported `CAP_SUSPEND_BY_NEW_TAB` from suspend-ops; here it checks the literal token,
//! which is what the adapter advertises.

use std::collections::{HashMap, HashSet};
use std::fmt;
use std::path::PathBuf;
use std::sync::{Mutex, OnceLock};
use std::time::{Duration, Instant};

use anyhow::Result;
use regex::Regex;
use serde::Deserialize;
use serde_json::Value;

use crate::core::adapter::{AdapterMethod, NewBlock, OpenTabOpts, PromptDelivery, TerminalAdapter, WorkspaceMatch};
use crate::core::input_draft::{read_input_draft, DraftState, ScreenRow};
use crate::core::session_status::classify_terminal_buffer;
use crate::core::shell::{platform_name, shell_quote_arg};
use crate::core::tab_exit::pid_alive;
use crate::core::tab_match::{match_tabs_by_name, normalize_tab_name};
use crate::core::tabby::walk_ancestor_pids;
use crate::core::claude_procs::run_ps;
use crate::core::terminal::{js_truthy, run_captured, RunOutput};
use crate::types::{AllData, Block, SessionStatus, Workspace, WorkspaceData};

/// An `orca` command that failed. `to_string()` is `"<what>: <reason>"`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct OrcaCommandError {
    pub what: String,
    pub code: Option<String>,
    pub reason: String,
}

impl OrcaCommandError {
    pub fn new(what: impl Into<String>, code: Option<String>, reason: impl Into<String>) -> Self {
        OrcaCommandError { what: what.into(), code, reason: reason.into() }
    }
}

impl fmt::Display for OrcaCommandError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}: {}", self.what, self.reason)
    }
}

impl std::error::Error for OrcaCommandError {}

fn str_at<'a>(v: &'a Value, k: &str) -> Option<&'a str> {
    v.get(k).and_then(|x| x.as_str())
}

/// Parse an `orca --json` reply (the `{ok, result, error}` envelope), failing on `ok: false` or on no JSON at all.
/// `exit` is how the exit is printed when there is nothing else to say (`1`, `null`, `ENOENT`).
pub fn parse_envelope(what: &str, stdout: &str, stderr: &str, exit: &str) -> Result<Value, OrcaCommandError> {
    let env: Value = match serde_json::from_str(stdout) {
        Ok(v) => v,
        Err(_) => {
            let src = if stderr.is_empty() { stdout } else { stderr };
            let mut reason = src.trim().split('\n').take(3).collect::<Vec<_>>().join(" ");
            if reason.is_empty() {
                reason = format!("orca exited {exit}");
            }
            return Err(OrcaCommandError::new(what, None, reason));
        }
    };
    if !env.get("ok").map(js_truthy).unwrap_or(false) {
        let e = env.get("error").cloned().unwrap_or(Value::Null);
        let next = e.get("data").and_then(|d| d.get("nextSteps")).and_then(|n| n.get(0)).and_then(|n| n.as_str()).filter(|n| !n.is_empty());
        let code = str_at(&e, "code").map(String::from);
        let msg = str_at(&e, "message").or(code.as_deref()).unwrap_or("failed").to_string();
        let reason = match next {
            Some(n) => format!("{msg} — {n}"),
            None => msg,
        };
        return Err(OrcaCommandError::new(what, code, reason));
    }
    Ok(env.get("result").cloned().unwrap_or(Value::Null))
}

/// The `orca` CLI candidates, in order. Read per call, so a test can point it elsewhere.
///
/// PATH comes last, not first. Orca puts its CLI on PATH only inside its own terminals (`ORCA_CLI_BIN_DIR` says
/// where), so from anywhere else — an SSH session, a script, the restart worker after Orca was relaunched — a bare
/// `orca` is not found; and on Linux a bare `orca` is as likely to be GNOME's screen reader. The app's own copy is the
/// one that talks to its runtime. `platform` is Node's name (`darwin`, `win32`, `linux`).
pub fn orca_bin_candidates(env: &dyn Fn(&str) -> Option<String>, platform: &str) -> Vec<String> {
    let set = |k: &str| env(k).filter(|v| !v.is_empty());
    let exe = if platform == "win32" { "orca.exe" } else { "orca" };
    let sep = if platform == "win32" { "\\" } else { "/" };
    let mut out = vec![];
    if let Some(b) = set("CCTABS_ORCA_BIN") {
        out.push(b);
    }
    if let Some(d) = set("ORCA_CLI_BIN_DIR") {
        out.push(format!("{}{sep}{exe}", d.trim_end_matches(['\\', '/'])));
    }
    // Where the installers put it (Windows measured 2026-11-04, Orca 1.4.248, per-user NSIS install).
    if platform == "win32" {
        if let Some(l) = set("LOCALAPPDATA") {
            out.push(format!("{l}\\Programs\\orca\\resources\\bin\\orca.exe"));
        }
    }
    if platform == "darwin" {
        out.push("/Applications/Orca.app/Contents/Resources/bin/orca".into());
    }
    out
}

/// The `orca` this process runs (see [`orca_bin_candidates`]).
pub fn orca_bin_path() -> String {
    static RESOLVED: Mutex<Option<(String, String)>> = Mutex::new(None);
    let over = std::env::var("CCTABS_ORCA_BIN").ok();
    let key = format!("{over:?}|{:?}", std::env::var("ORCA_CLI_BIN_DIR").ok());
    let mut r = RESOLVED.lock().unwrap_or_else(|e| e.into_inner());
    if let Some((k, b)) = r.as_ref() {
        if *k == key {
            return b.clone();
        }
    }
    let over_set = over.map(|v| !v.is_empty()).unwrap_or(false);
    let found = orca_bin_candidates(&|k| std::env::var(k).ok(), platform_name())
        .into_iter()
        .enumerate()
        .find(|(i, p)| if *i == 0 && over_set { true } else { PathBuf::from(p).exists() })
        .map(|(_, p)| p);
    let bin = found.unwrap_or_else(|| "orca".into());
    *r = Some((key, bin.clone()));
    bin
}

const TIMEOUT_MS: u64 = 60_000;

/// What `terminal list` answers while a terminal of the same workspace is still being started, which is most of the
/// time right after a restart (measured 2026-12-24, Orca 1.4.321). It clears by itself.
const STILL_STARTING: &str = "terminal_surface_ownership_unavailable";
const STILL_STARTING_WAIT: Duration = Duration::from_secs(15);

/// Ask again while Orca says a terminal is still starting. Any other answer, or that one after `wait`, is returned.
fn once_started<T>(wait: Duration, pause: Duration, mut ask: impl FnMut() -> Result<T>) -> Result<T> {
    let deadline = Instant::now() + wait;
    loop {
        let r = ask();
        let starting = matches!(&r, Err(e) if e.downcast_ref::<OrcaCommandError>()
            .is_some_and(|e| e.code.as_deref() == Some(STILL_STARTING) || e.reason.starts_with(STILL_STARTING)));
        if !starting || Instant::now() >= deadline {
            return r;
        }
        std::thread::sleep(pause);
    }
}

fn run_orca(args: &[&str], timeout_ms: u64) -> RunOutput {
    let mut all: Vec<&str> = args.to_vec();
    all.push("--json");
    run_captured(&orca_bin_path(), &all, None, Some(Duration::from_millis(timeout_ms)))
}

/// `spawnSync`: a process that never ran (or timed out) is its own error.
fn orca_sync(what: &str, args: &[&str], timeout_ms: u64) -> Result<Value> {
    let r = run_orca(args, timeout_ms);
    if let Some(e) = r.error {
        return Err(OrcaCommandError::new(what, None, e).into());
    }
    let exit = r.status.map(|c| c.to_string()).unwrap_or_else(|| "null".into());
    Ok(parse_envelope(what, &r.stdout, &r.stderr, &exit)?)
}

/// How Node's `execFile` callback reported an exit: `err ? err.code ?? 1 : 0`.
pub(crate) fn exec_file_exit(r: &RunOutput) -> String {
    match (&r.error_code, r.status) {
        (Some(c), _) if c != "ETIMEDOUT" => c.clone(),
        (None, Some(c)) => c.to_string(),
        _ => "1".into(),
    }
}

/// `execFile`: a non-zero exit still prints the envelope, and its error is the useful one.
fn orca_async(what: &str, args: &[&str], timeout_ms: u64) -> Result<Value> {
    let r = run_orca(args, timeout_ms);
    Ok(parse_envelope(what, &r.stdout, &r.stderr, &exec_file_exit(&r))?)
}

/// True when an Orca runtime answers on this machine. Cheap enough for detection fallbacks.
pub fn orca_runtime_responds() -> bool {
    match orca_sync("Checking Orca", &["status"], 5000) {
        Ok(r) => r.get("runtime").and_then(|x| x.get("reachable")).map(js_truthy).unwrap_or(false),
        Err(_) => false,
    }
}

/// Orca is up enough to take a new tab: the runtime answers AND the desktop window exists. The runtime alone is not
/// enough after a relaunch — without a window, `terminal create` "falls back to a background handle" (its own help),
/// a terminal no tab bar shows.
pub fn orca_app_up() -> bool {
    match orca_sync("Checking Orca", &["status"], 5000) {
        Ok(r) => {
            let t = |a: &str, b: &str| r.get(a).and_then(|x| x.get(b)).map(js_truthy).unwrap_or(false);
            t("runtime", "reachable") && t("app", "running") && r.get("app").and_then(|a| str_at(a, "desktopWindowStatus")) == Some("available")
        }
        Err(_) => false,
    }
}

// ---- wire shapes (only the fields cctabs reads) ----

#[derive(Debug, Clone, Default, PartialEq, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct OrcaTerminal {
    pub handle: String,
    pub pty_id: Option<String>,
    pub tab_id: String,
    pub leaf_id: Option<String>,
    pub worktree_id: Option<String>,
    pub worktree_path: Option<String>,
    pub title: Option<String>,
    /// A title set on this pane alone (`set-pane-title`), when one is. `title` keeps the inherited one.
    pub pane_title: Option<String>,
    pub connected: Option<bool>,
    pub orphaned: Option<bool>,
    pub agent_identity: Option<String>,
}

#[derive(Debug, Clone, Default, PartialEq, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct OrcaWorktree {
    pub id: String,
    pub path: String,
    pub display_name: Option<String>,
    pub is_archived: Option<bool>,
}

#[derive(Debug, Clone, Default, PartialEq, Deserialize)]
#[serde(rename_all = "camelCase", default)]
struct OrcaAgentRow {
    pane_key: String,
    state: Option<String>,
    agent_type: Option<String>,
    has_live_pty: Option<bool>,
}

fn non_empty(s: &Option<String>) -> Option<&str> {
    s.as_deref().filter(|s| !s.is_empty())
}

// ---- pure helpers (unit-tested) ----

/// cctabs ids are the handle's uuid, without Orca's `term_` prefix, so the 8-character short ids cctabs prints are
/// distinct (every handle starts `term_`). [`handle_of`] puts it back for each call into Orca.
pub fn block_id_of(handle: &str) -> String {
    handle.strip_prefix("term_").unwrap_or(handle).to_string()
}
pub fn handle_of(block_id: &str) -> String {
    if block_id.starts_with("term_") {
        block_id.to_string()
    } else {
        format!("term_{block_id}")
    }
}

/// `tabId:leafId`, the key Orca's agent rows and memory snapshot use for a pane.
pub fn pane_key_of(t: &OrcaTerminal) -> String {
    format!("{}:{}", t.tab_id, t.leaf_id.as_deref().unwrap_or(""))
}

/// Orca's pid for a pane is `/usr/bin/login`, which FORKS the shell and stays as its parent (it does not exec). The
/// shell is what cctabs means by a tab's shell pid — it is what a launch `exec`s into, so its argv is the launch's —
/// so map each login pid to its only child. A login with no child yet, or more than one, keeps its own pid: still an
/// ancestor of everything in the pane. `rows` are `(pid, ppid)`; the answer is `(login, shell)` in `logins` order.
pub fn shells_under_logins(logins: &[u32], rows: &[(u32, u32)]) -> Vec<(u32, u32)> {
    logins
        .iter()
        .map(|&login| {
            let kids: Vec<u32> = rows.iter().filter(|r| r.1 == login).map(|r| r.0).collect();
            (login, if kids.len() == 1 { kids[0] } else { login })
        })
        .collect()
}

pub fn blocks_from_terminals(terminals: &[OrcaTerminal], pid_by_pty: &HashMap<String, u32>, shell_of: &dyn Fn(u32) -> u32, alive: &dyn Fn(u32) -> bool) -> Vec<Block> {
    let pid_of = |t: &OrcaTerminal| -> Option<u32> { t.pty_id.as_ref().and_then(|p| pid_by_pty.get(p)).map(|&l| shell_of(l)) };
    terminals
        .iter()
        .filter(|t| t.connected != Some(false) && !t.orphaned.unwrap_or(false))
        // `terminal list` goes on listing a closed pane for a few seconds (seen after `cctabs close` reported it
        // closed). A pane whose shell is gone is closed whatever the list says. A pane with no known pid is kept.
        .filter(|t| pid_of(t).map(alive).unwrap_or(true))
        .map(|t| {
            let pid = pid_of(t);
            let mut meta = HashMap::from([("orca:tabId".to_string(), t.tab_id.clone()), ("orca:paneKey".to_string(), pane_key_of(t))]);
            if let Some(p) = non_empty(&t.worktree_path) {
                meta.insert("cmd:cwd".into(), p.into());
            }
            if let Some(w) = non_empty(&t.worktree_id) {
                meta.insert("orca:worktreeId".into(), w.into());
            }
            if let Some(a) = non_empty(&t.agent_identity) {
                meta.insert("orca:agent".into(), a.into());
            }
            Block {
                blockid: block_id_of(&t.handle),
                tabid: block_id_of(&t.handle),
                view: "term".into(),
                meta: Some(meta),
                // The pane's shell (see shells_under_logins), which lives exactly as long as the pane does — the
                // `stable-pid` semantics.
                pid,
                shell_pid: pid,
                runs_here: None,
                color: None,
            }
        })
        .collect()
}

/// tabId → the title on the tab bar, from `terminal list --include-visual-layouts`. The layout is a tree of groups and
/// splits whose exact nesting is Orca's business, so any node carrying `tabId` + `title` + `panes` is taken as a tab.
pub fn tab_titles_from_layouts(layouts: &Value) -> HashMap<String, String> {
    fn walk(n: &Value, out: &mut HashMap<String, String>) {
        match n {
            Value::Array(a) => a.iter().for_each(|x| walk(x, out)),
            Value::Object(o) => {
                if let (Some(Value::String(id)), Some(Value::String(title)), true) = (o.get("tabId"), o.get("title"), o.contains_key("panes")) {
                    out.insert(id.clone(), title.clone());
                }
                for v in o.values() {
                    if v.is_object() || v.is_array() {
                        walk(v, out);
                    }
                }
            }
            _ => {}
        }
    }
    let mut out = HashMap::new();
    walk(layouts, &mut out);
    out
}

/// The tabs Orca lists but has not started since it was opened: after a restart it starts a tab when it is first shown,
/// and until then the tab has no process. A closed tab that is still listed is not in the layouts. Pure.
pub fn unstarted_terminals<'a>(terminals: &'a [OrcaTerminal], tab_titles: &HashMap<String, String>) -> Vec<&'a OrcaTerminal> {
    terminals
        .iter()
        .filter(|t| t.connected == Some(false) && !t.orphaned.unwrap_or(false) && non_empty(&t.pty_id).is_none() && tab_titles.contains_key(&t.tab_id))
        .collect()
}

/// The `CLAUDE_CONFIG_DIR` of every Claude account Orca manages. Empty when there are none or this Orca can't say.
pub fn managed_claude_homes() -> Vec<String> {
    orca_sync("Reading Orca accounts", &["account", "list", "--agent", "claude"], TIMEOUT_MS).map(|r| homes_in(&r)).unwrap_or_default()
}

fn homes_in(r: &Value) -> Vec<String> {
    let accounts = r.get("accounts").and_then(Value::as_array).map(Vec::as_slice).unwrap_or(&[]);
    accounts.iter().filter_map(|a| a.get("home").and_then(Value::as_str)).filter(|h| !h.is_empty()).map(String::from).collect()
}

/// The name cctabs knows a pane by: its tab's title, which is what the tab bar shows and what `terminal rename` sets.
/// A terminal row's own `title` is the PANE title, which follows the program's OSC title (Claude writes its session
/// name there) — so after a rename it still shows the old name. In a split tab the panes share one tab title, and a
/// pane's own title is the only one that tells them apart: `pane_title` when one was set (`set-pane-title` writes that
/// field and leaves `title` as it was — measured), else `title`.
pub fn pane_name(t: &OrcaTerminal, tab_titles: &HashMap<String, String>, panes_in_tab: usize) -> String {
    let name = if panes_in_tab > 1 {
        non_empty(&t.pane_title).map(String::from).or_else(|| t.title.clone())
    } else {
        tab_titles.get(&t.tab_id).cloned().or_else(|| t.pane_title.clone()).or_else(|| t.title.clone())
    };
    name.unwrap_or_default()
}

/// Names for every pane, unique within each tab. A pane opened by a split starts with the tab's title as its own
/// (measured: both panes of a split `orca-split` tab read `orca-split`), which would make one name address two panes.
/// Within a tab, the pane running an agent keeps a shared name — it is the one cctabs opened and the one a name means
/// — and the others get their short id appended. Panes in DIFFERENT tabs sharing a name are left alone: that is a
/// real duplicate, and the usual ambiguity handling applies.
pub fn pane_names(terminals: &[OrcaTerminal], tab_titles: &HashMap<String, String>) -> HashMap<String, String> {
    let mut out = HashMap::new();
    for panes in group_by(terminals, |t| t.tab_id.clone()) {
        let named: Vec<(&OrcaTerminal, String)> = panes.iter().map(|t| (*t, normalize_tab_name(&pane_name(t, tab_titles, panes.len())))).collect();
        for group in group_by(&named, |n| n.1.clone()) {
            let keeper = group.iter().position(|n| non_empty(&n.0.agent_identity).is_some()).unwrap_or(0);
            for (i, (t, name)) in group.iter().map(|n| (n.0, &n.1)).enumerate() {
                let id = block_id_of(&t.handle);
                let short: String = id.chars().take(8).collect();
                let v = if name.is_empty() {
                    short
                } else if i == keeper {
                    name.clone()
                } else {
                    format!("{name} [{short}]")
                };
                out.insert(id, v);
            }
        }
    }
    out
}

/// Group `items` by `key`, groups in first-seen order (a TS `Map` of arrays).
pub(crate) fn group_by<'a, T, K: PartialEq>(items: &'a [T], key: impl Fn(&T) -> K) -> Vec<Vec<&'a T>> {
    let mut keys: Vec<K> = vec![];
    let mut groups: Vec<Vec<&T>> = vec![];
    for it in items {
        let k = key(it);
        match keys.iter().position(|x| *x == k) {
            Some(i) => groups[i].push(it),
            None => {
                keys.push(k);
                groups.push(vec![it]);
            }
        }
    }
    groups
}

/// ptyId → pid from `orca diagnostics memory`.
pub fn pids_from_memory(snap: &Value) -> HashMap<String, u32> {
    let mut out = HashMap::new();
    for w in snap.get("worktrees").and_then(|w| w.as_array()).into_iter().flatten() {
        for s in w.get("sessions").and_then(|s| s.as_array()).into_iter().flatten() {
            if let (Some(id), Some(pid)) = (str_at(s, "sessionId").filter(|x| !x.is_empty()), s.get("pid").and_then(|p| p.as_f64())) {
                out.insert(id.to_string(), pid as u32);
            }
        }
    }
    out
}

/// The Orca workspace a directory belongs to: the deepest live one whose path is the directory or an ancestor of it.
/// Paths are compared as given, so pass both through realpath (macOS `/tmp` is `/private/tmp`).
pub fn enclosing_workspace<'a>(dir: &str, worktrees: &'a [OrcaWorktree], platform: &str) -> Option<&'a OrcaWorktree> {
    let d = path_key(dir, platform);
    let mut best = None;
    let mut best_len: isize = -1;
    for w in worktrees {
        if w.is_archived.unwrap_or(false) {
            continue;
        }
        let p = path_key(&w.path, platform);
        if (d == p || d.starts_with(&format!("{p}/"))) && p.len() as isize > best_len {
            best = Some(w);
            best_len = p.len() as isize;
        }
    }
    best
}

/// A path in a form two spellings of the same folder agree on: forward slashes, no trailing slash, and on Windows
/// case-folded — `C:\Users\dev\x`, `c:/users/dev/x/` and git's `C:/Users/dev/x` are one folder there.
pub fn path_key(p: &str, platform: &str) -> String {
    let fwd = if platform == "win32" { p.replace('\\', "/") } else { p.to_string() };
    let trimmed = if fwd.encode_utf16().count() > 1 { fwd.trim_end_matches('/').to_string() } else { fwd };
    if platform == "win32" {
        trimmed.to_lowercase()
    } else {
        trimmed
    }
}

/// Orca's agent state for a pane, as a cctabs status. `None` when Orca's state isn't enough on its own and the buffer
/// should decide: no agent row, a pane whose pty is gone, or a state this code has not seen.
pub fn status_from_agent_state(state: Option<&str>) -> Option<SessionStatus> {
    match state {
        Some("working") => Some(SessionStatus::Active),
        Some("done" | "idle" | "waiting" | "blocked" | "permission") => Some(SessionStatus::Idle),
        _ => None,
    }
}

/// The empty-box placeholders, matched whole. Claude's welcome hint varies (`Try "how does index.ts work?"`); Codex
/// 0.164 has one fixed string (checked against its binary — no rotating examples in this build).
fn placeholders() -> &'static [Regex; 2] {
    static R: OnceLock<[Regex; 2]> = OnceLock::new();
    R.get_or_init(|| [Regex::new(r#"^Try ["“].*["”]$"#).unwrap(), Regex::new(r"^Ask Codex to do anything$").unwrap()])
}

/// Claude's or Codex's input box from an Orca screen read. Orca's rows are plain text — no dim attribute — so the
/// empty box's dim placeholder (`❯ Try "…"`) reads as text. It is recognised by shape here instead; a draft that
/// happens to look exactly like it is the cost of not having the attribute.
pub fn draft_from_screen(rows: &[String]) -> DraftState {
    let rows: Vec<ScreenRow> = rows.iter().map(|t| ScreenRow { text: t.clone(), dim: vec![] }).collect();
    let state = read_input_draft(&rows);
    if let DraftState::Draft { text, .. } = &state {
        if placeholders().iter().any(|re| re.is_match(text)) {
            return DraftState::Empty { suggestion: None };
        }
    }
    state
}

/// The screen's verdict on the input box, corrected by Orca's own `draft`.
///
/// Text typed into an agent's box does not show on Orca's screen read, on macOS (measured 2026-12-06, Orca 1.4.247:
/// `draft two` typed, screen `❯` and empty, `draft` = "draft two", and a later send was appended to it) as on Windows
/// (2026-11-04, Orca 1.4.248). Orca's `draft` holds it. The same field also holds Claude's prompt suggestion (`Reply
/// with exactly RW-4`, typed by nobody), so a `draft` from here is only a candidate: the draft guard asks
/// OrcaAdapter::confirm_draft before it waits on one. Passive views (`sessions`, `scrollback`) show it unconfirmed.
pub fn draft_with_orca(screen: DraftState, orca_draft: Option<&str>) -> DraftState {
    let d = orca_draft.map(str::trim).filter(|d| !d.is_empty());
    match (&screen, d) {
        (DraftState::Empty { .. }, Some(d)) => DraftState::Draft { text: d.to_string(), suggestion: None },
        _ => screen,
    }
}

/// The letter OrcaAdapter::confirm_draft types to test a draft.
pub const DRAFT_PROBE: &str = "x";

/// What the probe showed. Pure. The box read `draft` before the probe letter and `after` with it: only the letter
/// alone means the text before was not typed (a prompt suggestion, which typing replaces). Anything else — the letter
/// on the end, a box that didn't change (Windows, where typed text never renders on Orca's screen), an unreadable box
/// — keeps the draft, as the guard did before.
pub fn probe_verdict(draft: &DraftState, after: &DraftState) -> DraftState {
    if let (DraftState::Draft { text, .. }, DraftState::Draft { text: after_text, .. }) = (draft, after) {
        if after_text == DRAFT_PROBE {
            return DraftState::Empty { suggestion: Some(text.clone()) };
        }
    }
    draft.clone()
}

/// Turn a `terminal send --enter` receipt into a PromptDelivery.
pub fn delivery_from_receipt(r: &Value) -> PromptDelivery {
    let send = r.get("send");
    let prompt = send.and_then(|s| s.get("prompt"));
    let stages: Vec<String> = prompt
        .and_then(|p| p.get("stages"))
        .and_then(|s| s.as_array())
        .map(|a| a.iter().map(|x| x.as_str().map(String::from).unwrap_or_else(|| x.to_string())).collect())
        .unwrap_or_default();
    let observed = prompt.and_then(|p| str_at(p, "observation")) == Some("supported");
    let submitted = stages.iter().any(|s| s != "input_accepted");
    let warn = r.get("warnings").and_then(|w| w.get(0)).and_then(|w| w.as_str()).filter(|w| !w.is_empty());
    let joined = stages.join(" → ");
    PromptDelivery {
        accepted: send.and_then(|s| s.get("accepted")).map(js_truthy).unwrap_or(false),
        submitted,
        observed,
        detail: format!(
            "Orca: {}{}",
            if joined.is_empty() { "no stages" } else { &joined },
            warn.map(|w| format!(" ({w})")).unwrap_or_default()
        ),
    }
}

/// One `terminal read`.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct ScreenRead {
    pub status: Option<String>,
    pub tail: Vec<String>,
    pub source: Option<String>,
    pub draft: Option<String>,
}

/// JS `arr.slice(-n)` (with `slice(-0)` being the whole array).
fn last_n<T: Clone>(v: &[T], n: usize) -> Vec<T> {
    if n == 0 {
        return v.to_vec();
    }
    v[v.len().saturating_sub(n)..].to_vec()
}

/// See OrcaAdapter::scrollback. Pure, with the stream read injected.
pub fn compose_scrollback(screen: ScreenRead, last_n_lines: usize, read_stream: impl FnOnce() -> Result<Vec<String>>) -> Result<String> {
    if screen.source.as_deref() != Some("screen") {
        return Ok(last_n(&screen.tail, last_n_lines).join("\n"));
    }
    let mut rows = screen.tail;
    while rows.last().map(|r| r.trim().is_empty()).unwrap_or(false) {
        rows.pop();
    }
    if rows.len() >= last_n_lines {
        return Ok(last_n(&rows, last_n_lines).join("\n"));
    }
    let stream = read_stream()?;
    // `.slice(0, -rows.length || undefined)`: the stream without its own last screenful.
    let older = if rows.is_empty() { stream } else { stream[..stream.len().saturating_sub(rows.len())].to_vec() };
    let mut out = last_n(&older, last_n_lines - rows.len());
    out.extend(rows);
    Ok(out.join("\n"))
}

/// A Windows launch body longer than this is moved into a script (see orca_launch_line).
pub const ORCA_INLINE_MAX: usize = 120;

/// A fresh folder in the temp folder, as `mkdtemp(join(tmpdir(), prefix))` makes one.
pub(crate) fn make_temp_dir(prefix: &str) -> std::io::Result<PathBuf> {
    const CHARS: &[u8] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789";
    let base = std::env::temp_dir();
    loop {
        let mut bytes = [0u8; 6];
        getrandom::getrandom(&mut bytes).map_err(|e| std::io::Error::other(e.to_string()))?;
        let suffix: String = bytes.iter().map(|b| CHARS[*b as usize % CHARS.len()] as char).collect();
        let dir = base.join(format!("{prefix}{suffix}"));
        match std::fs::create_dir(&dir) {
            Ok(()) => return Ok(dir),
            Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => continue,
            Err(e) => return Err(e),
        }
    }
}

/// A script for one launch body, in the temp folder, that deletes itself as it starts — sourced, so the body runs in
/// the very shell the tab's process is. Returns its path with forward slashes.
fn write_launch_script(body: &str) -> Result<String> {
    let dir = make_temp_dir("cctabs-launch-")?;
    let file = dir.join("launch.sh").to_string_lossy().replace('\\', "/");
    let dir_fwd = dir.to_string_lossy().replace('\\', "/");
    std::fs::write(&file, format!("rm -rf {}\n{body}\n", shell_quote_arg(&dir_fwd)))?;
    Ok(file)
}

/// What [`orca_launch_line`] returns: the line to type, and which shell to ask Orca for.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct OrcaLaunch {
    pub line: String,
    pub shell: Option<&'static str>,
}

fn bash_re() -> &'static Regex {
    static R: OnceLock<Regex> = OnceLock::new();
    R.get_or_init(|| Regex::new(r"(?i)(^|[\\/])bash(\.exe)?$").unwrap())
}

/// What to type into a new Orca pane to run `command args` in `cwd`, and which shell to ask Orca for. Pure, but for
/// `write_script`, which writes a long Windows launch body somewhere and returns the path (forward slashes).
///
/// POSIX: `cd <dir> && exec <argv>`, so the pane's shell becomes the launch (see open_tab_direct). Windows: Orca's own
/// default is PowerShell, which speaks neither of cctabs' Windows launch lines, so it is asked for the shell the launch
/// was built for — Git Bash (`--shell git-bash`, which Orca maps to Git's `bin\bash.exe`) or cmd (`--shell cmd.exe`,
/// which Orca runs as `cmd.exe /K "chcp 65001 > nul & <command>"`, measured). Git Bash gets the directory with forward
/// slashes; cmd gets `cd /d`, which also changes drive.
pub fn orca_launch_line(cwd: &str, command: &str, args: &[String], platform: &str, write_script: Option<&mut dyn FnMut(&str) -> String>) -> OrcaLaunch {
    let quote_all = |argv: Vec<&str>| argv.into_iter().map(shell_quote_arg).collect::<Vec<_>>().join(" ");
    if platform != "win32" {
        let argv: Vec<&str> = std::iter::once(command).chain(args.iter().map(|s| s.as_str())).collect();
        return OrcaLaunch { line: format!("cd {} && exec {}", shell_quote_arg(cwd), quote_all(argv)), shell: None };
    }
    if bash_re().is_match(command) {
        let dir = cwd.replace('\\', "/");
        let bash = command.replace('\\', "/");
        // Orca types --command into the pane at a pace proportional to its length — on Windows slowly enough to
        // matter: ~5-10s for 250 characters, and a 1,100-character placeholder line started two minutes after it was
        // asked for (measured 2026-11-04, Orca 1.4.248, Windows 11 ARM64). So a long `-c` body goes into a script the
        // short line sources. A leading `true <marker>;` statement stays on the command line: that is how the process
        // table recognises a placeholder (`true cctabs-suspended <id>`).
        if let Some(write) = write_script {
            if args.len() == 4 && args[2] == "-c" && args[3].encode_utf16().count() > ORCA_INLINE_MAX {
                let (marker, rest) = split_marker(&args[3], false);
                let file = write(rest);
                let inner = format!("{marker}. {}", shell_quote_arg(&file));
                let argv: Vec<&str> = std::iter::once(bash.as_str()).chain(args[..3].iter().map(|s| s.as_str())).chain(std::iter::once(inner.as_str())).collect();
                return OrcaLaunch { line: format!("cd {} && exec {}", shell_quote_arg(&dir), quote_all(argv)), shell: Some("git-bash") };
            }
        }
        let argv: Vec<&str> = std::iter::once(bash.as_str()).chain(args.iter().map(|s| s.as_str())).collect();
        return OrcaLaunch { line: format!("cd {} && exec {}", shell_quote_arg(&dir), quote_all(argv)), shell: Some("git-bash") };
    }
    // cmd.exe: tab_launch_argv's cmd form is ['/k', body], body already in cmd syntax. A nested `cmd /k` keeps the
    // body on a process's own argv, which is what the process table is read for.
    let exe = if command.chars().any(char::is_whitespace) { format!("\"{command}\"") } else { command.to_string() };
    OrcaLaunch { line: format!("cd /d \"{cwd}\" && {exe} {}", args.join(" ")), shell: Some("cmd.exe") }
}

/// A body's leading `true <marker>;` statement, and the rest. `no_dquote` also stops the marker at a `"` (Herdr's
/// Windows form).
pub(crate) fn split_marker(body: &str, no_dquote: bool) -> (&str, &str) {
    static R: OnceLock<[Regex; 2]> = OnceLock::new();
    let res = R.get_or_init(|| [Regex::new(r"^(true [^;']*;\s*)").unwrap(), Regex::new(r#"^(true [^;'"]*;\s*)"#).unwrap()]);
    let re = &res[no_dquote as usize];
    match re.find(body) {
        Some(m) => (&body[..m.end()], &body[m.end()..]),
        None => ("", body),
    }
}

/// A path through realpath, as `realpathSync.native` gives it (no `\\?\` prefix on Windows); the path itself when it
/// can't be resolved.
pub(crate) fn real_or(p: &str) -> String {
    match std::fs::canonicalize(p) {
        Ok(r) => {
            let s = r.to_string_lossy().into_owned();
            if let Some(unc) = s.strip_prefix(r"\\?\UNC\") {
                format!(r"\\{unc}")
            } else if let Some(rest) = s.strip_prefix(r"\\?\") {
                rest.to_string()
            } else {
                s
            }
        }
        Err(_) => p.to_string(),
    }
}

// ---- the adapter ----

#[derive(Default)]
struct OrcaState {
    pid_by_pty: HashMap<String, u32>,
    last_terminals: Vec<OrcaTerminal>,
    tab_titles: HashMap<String, String>,
    /// login pid → shell pid. A shell's pid survives its execs, so this never goes stale.
    shell_by_login: HashMap<u32, u32>,
    agent_rows: Option<(Instant, HashMap<String, OrcaAgentRow>)>,
    self_handle: Option<String>,
}

#[derive(Default)]
pub struct OrcaAdapter {
    state: Mutex<OrcaState>,
}

impl OrcaAdapter {
    pub fn new() -> OrcaAdapter {
        OrcaAdapter::default()
    }

    fn st(&self) -> std::sync::MutexGuard<'_, OrcaState> {
        self.state.lock().unwrap_or_else(|e| e.into_inner())
    }

    fn terminals(&self) -> Result<Vec<OrcaTerminal>> {
        let r = once_started(STILL_STARTING_WAIT, Duration::from_millis(200), || {
            orca_sync("Reading Orca terminals", &["terminal", "list", "--limit", "10000", "--include-visual-layouts"], TIMEOUT_MS)
        })?;
        let Some(list) = r.get("terminals").filter(|t| t.is_array()) else {
            return Err(OrcaCommandError::new("Reading Orca terminals", None, "the answer has no `terminals` list").into());
        };
        let terminals: Vec<OrcaTerminal> = serde_json::from_value(list.clone()).map_err(|e| OrcaCommandError::new("Reading Orca terminals", None, e.to_string()))?;
        let need_pids = {
            let mut st = self.st();
            st.last_terminals = terminals.clone();
            st.tab_titles = tab_titles_from_layouts(r.get("visualLayouts").unwrap_or(&Value::Null));
            terminals.iter().any(|t| t.pty_id.as_ref().map(|p| !st.pid_by_pty.contains_key(p)).unwrap_or(false))
        };
        // Pids are fixed for a pane's life, so the memory snapshot is only re-read when a pane we have no pid for
        // shows up. Without pids cctabs falls back to argv matching, as on a stock Tabby.
        if need_pids {
            if let Ok(snap) = orca_sync("Reading Orca terminal pids", &["diagnostics", "memory"], TIMEOUT_MS) {
                self.st().pid_by_pty.extend(pids_from_memory(&snap));
            }
        }
        // On Windows the pid Orca reports IS the pane's shell, a direct child of Orca.exe (measured 2026-11-04:
        // powershell.exe / cmd.exe / Git's bash.exe launcher) — there is no login process to see past, and no `ps`.
        // On Linux too (measured 2026-12-24), and there the one child of the shell is the agent: taken for the shell,
        // it made a tab look closed the moment its Claude exited.
        let unmapped: Vec<u32> = if !cfg!(target_os = "macos") {
            vec![]
        } else {
            let st = self.st();
            st.pid_by_pty.values().copied().filter(|p| st.shell_by_login.get(p).map(|s| s == p).unwrap_or(true)).collect()
        };
        if !unmapped.is_empty() {
            let ps = run_ps(&["-axo", "pid=,ppid="]);
            if ps.status == Some(0) {
                let rows: Vec<(u32, u32)> = ps
                    .stdout
                    .trim()
                    .split('\n')
                    .filter_map(|l| {
                        let mut it = l.split_whitespace().map(|x| x.parse::<u32>().ok());
                        Some((it.next()??, it.next()??))
                    })
                    .collect();
                self.st().shell_by_login.extend(shells_under_logins(&unmapped, &rows));
            }
        }
        Ok(terminals)
    }

    fn blocks_of(&self, terminals: &[OrcaTerminal]) -> Vec<Block> {
        let (pids, shells) = {
            let st = self.st();
            (st.pid_by_pty.clone(), st.shell_by_login.clone())
        };
        blocks_from_terminals(terminals, &pids, &|l| shells.get(&l).copied().unwrap_or(l), &pid_alive)
    }

    fn terminal_of(&self, block_id: &str) -> Result<Option<OrcaTerminal>> {
        let h = handle_of(block_id);
        if let Some(t) = self.st().last_terminals.iter().find(|t| t.handle == h) {
            return Ok(Some(t.clone()));
        }
        Ok(self.terminals()?.into_iter().find(|t| t.handle == h))
    }

    fn panes_in_tab(&self, tab_id: &str) -> usize {
        self.st().last_terminals.iter().filter(|x| x.tab_id == tab_id).count()
    }

    fn read(&self, handle: &str, lines: Option<usize>, screen: bool) -> Result<ScreenRead> {
        let h = handle_of(handle);
        let n = lines.map(|l| l.to_string());
        let mut args = vec!["terminal", "read", "--terminal", h.as_str()];
        if screen {
            args.push("--screen");
        }
        if let Some(n) = n.as_deref().filter(|n| *n != "0") {
            args.extend(["--limit", n]);
        }
        let r = orca_sync("Reading an Orca terminal", &args, 15_000)?;
        let t = r.get("terminal").cloned().unwrap_or(Value::Null);
        Ok(ScreenRead {
            status: str_at(&t, "status").map(String::from),
            tail: t.get("tail").and_then(|x| x.as_array()).map(|a| a.iter().map(|l| l.as_str().unwrap_or("").to_string()).collect()).unwrap_or_default(),
            source: str_at(&t, "source").map(String::from),
            draft: str_at(&t, "draft").map(String::from),
        })
    }

    fn agent_row(&self, block_id: &str) -> Result<Option<OrcaAgentRow>> {
        // One `worktree ps` answers for every pane; a fleet command asks per tab.
        let stale = self.st().agent_rows.as_ref().map(|(at, _)| at.elapsed() > Duration::from_millis(2000)).unwrap_or(true);
        if stale {
            let mut by_pane = HashMap::new();
            // On failure, fall back to the buffer.
            if let Ok(r) = orca_sync("Reading Orca agent status", &["worktree", "ps", "--limit", "10000"], TIMEOUT_MS) {
                for w in r.get("worktrees").and_then(|w| w.as_array()).into_iter().flatten() {
                    for a in w.get("agents").and_then(|a| a.as_array()).into_iter().flatten() {
                        if let Ok(row) = serde_json::from_value::<OrcaAgentRow>(a.clone()) {
                            by_pane.insert(row.pane_key.clone(), row);
                        }
                    }
                }
            }
            self.st().agent_rows = Some((Instant::now(), by_pane));
        }
        let Some(t) = self.terminal_of(block_id)? else { return Ok(None) };
        Ok(self.st().agent_rows.as_ref().and_then(|(_, m)| m.get(&pane_key_of(&t)).cloned()))
    }

    /// See [`TerminalAdapter::load_tabs`]. Orca starts a tab when it is shown, so each is shown in turn, and the tab
    /// this runs in is put back in front.
    fn start_unstarted(&self, dry: bool) -> Result<Vec<String>> {
        let unstarted = |all: &[OrcaTerminal]| -> Vec<(String, String)> {
            let titles = self.st().tab_titles.clone();
            unstarted_terminals(all, &titles).into_iter().map(|t| (t.handle.clone(), pane_name(t, &titles, 1))).collect()
        };
        let waiting = unstarted(&self.terminals()?);
        let names = waiting.iter().map(|(_, n)| n.clone()).collect();
        if dry || waiting.is_empty() {
            return Ok(names);
        }
        crate::log::info(format!("Starting {} tab(s) Orca has not opened since it was restarted…", waiting.len()));
        let me = self.current_tab_id()?;
        // One at a time, waiting for each: shown in quick succession, Orca starts only some of them (7 of 14, measured).
        let mut left = Vec::new();
        for (handle, name) in &waiting {
            let started = self.focus(&block_id_of(handle)).is_ok() && {
                let deadline = Instant::now() + Duration::from_secs(5);
                loop {
                    if !unstarted(&self.terminals()?).iter().any(|(h, _)| h == handle) {
                        break true;
                    }
                    if Instant::now() > deadline {
                        break false;
                    }
                    std::thread::sleep(Duration::from_millis(150));
                }
            };
            if !started {
                left.push(name.clone());
            }
        }
        if !left.is_empty() {
            crate::log::warn(format!("Orca did not start: {}. Click each once, then run this again.", left.join(", ")));
        }
        if !me.is_empty() {
            let _ = self.focus(&me);
        }
        Ok(names)
    }

    /// Bring a pane's tab to the front.
    pub fn focus(&self, block_id: &str) -> Result<()> {
        orca_async("Switching Orca terminal", &["terminal", "switch", "--terminal", &handle_of(block_id)], TIMEOUT_MS)?;
        Ok(())
    }

    fn workspace_for(&self, dir: &str) -> Result<OrcaWorktree> {
        let real = real_or(dir);
        let list = || -> Result<Vec<OrcaWorktree>> {
            let r = orca_sync("Reading Orca workspaces", &["worktree", "list", "--limit", "10000"], TIMEOUT_MS)?;
            let ws: Vec<OrcaWorktree> = serde_json::from_value(r.get("worktrees").cloned().unwrap_or(Value::Null))
                .map_err(|e| OrcaCommandError::new("Reading Orca workspaces", None, e.to_string()))?;
            Ok(ws.into_iter().map(|w| OrcaWorktree { path: real_or(&w.path), ..w }).collect())
        };
        if let Some(ws) = enclosing_workspace(&real, &list()?, platform_name()) {
            return Ok(ws.clone());
        }
        // Orca opens terminals only inside a workspace it knows, so introduce the folder the way its own "Add project"
        // does: the git root if there is one.
        let top = run_captured("git", &["-C", &real, "rev-parse", "--show-toplevel"], None, None);
        let in_git = top.status == Some(0) && !top.stdout.trim().is_empty();
        let root = if in_git { real_or(top.stdout.trim()) } else { real.clone() };
        // Orca adds a git project by default and refuses a plain folder unless told `--kind folder` (measured
        // 2026-12-06, Orca 1.4.247).
        orca_sync("Adding the folder to Orca", &["repo", "add", "--path", &root, "--kind", if in_git { "git" } else { "folder" }], TIMEOUT_MS)?;
        let all = list()?;
        let Some(ws) = enclosing_workspace(&real, &all, platform_name()) else {
            return Err(OrcaCommandError::new("Opening an Orca terminal", None, format!("Orca has no workspace containing {real}, even after adding {root}")).into());
        };
        // A project's setup id is its repo id, the part of a workspace id before `::`. setup-delete refuses while the
        // project has saved workspace details (it always does once a tab has been opened), hence --force; it also
        // refuses while terminals are open, which --force does not override.
        crate::log::info(format!(
            "Added {root} to Orca as a project — Orca only opens terminals inside its projects. Undo, once its tabs are closed: orca project setup-delete --setup {} --force",
            ws.id.split("::").next().unwrap_or("")
        ));
        Ok(ws.clone())
    }
}

impl TerminalAdapter for OrcaAdapter {
    fn implements(&self, m: AdapterMethod) -> bool {
        // Orca has no tab colours and no tab reordering in its CLI.
        !matches!(m, AdapterMethod::ReorderTabs | AdapterMethod::SetTabColor)
    }

    fn close_socket(&self) {}

    fn load_tabs(&self, dry: bool) -> Option<Result<Vec<String>>> {
        Some(self.start_unstarted(dry))
    }

    fn blocks_list(&self) -> Result<Vec<Block>> {
        let t = self.terminals()?;
        Ok(self.blocks_of(&t))
    }

    /// The last `last_n` lines as they READ, which in Orca means the rendered screen. Orca's default read is the
    /// output stream with escapes stripped, and a TUI that repaints by cursor movement — Claude does — leaves that
    /// stream ending in blank rows and fragments (`Bine 114` for `line 114`, measured on a resumed tab), so every
    /// readiness check reading it waited out its timeout. Only when more than a screenful is asked for are older
    /// stream lines put in front, minus the stream's own last screenful, which is the same moment the screen shows.
    fn scrollback(&self, block_id: &str, last_n: usize) -> String {
        // '' on failure, as on Tabby: an empty capture means "unreadable", and liveness never comes from scrollback.
        let Ok(screen) = self.read(block_id, None, true) else { return String::new() };
        compose_scrollback(screen, last_n, || Ok(self.read(block_id, Some(last_n), false)?.tail)).unwrap_or_default()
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
        let row = self.agent_row(block_id)?;
        let native = row.filter(|r| r.has_live_pty != Some(false)).and_then(|r| status_from_agent_state(r.state.as_deref()));
        // Orca's hooks know whether a turn is running far better than a spinner glyph does — but its row outlives the
        // agent (a Claude that exited still reads `done`), so the buffer still decides "no agent here any more".
        match native {
            Some(n) if !matches!(buffer, SessionStatus::Terminal | SessionStatus::Unreadable | SessionStatus::Suspended) => Ok(n),
            _ => Ok(buffer),
        }
    }

    fn delete_block(&self, block_id: &str) -> Result<()> {
        let Some(t) = self.terminal_of(block_id)? else { return Ok(()) }; // already gone, which is what closing wanted
        // `--tab` closes every pane in the tab, so only for a pane that is alone in it.
        let alone = self.panes_in_tab(&t.tab_id) <= 1;
        let h = handle_of(block_id);
        let mut args = vec!["terminal", "close", "--terminal", h.as_str()];
        if alone {
            args.push("--tab");
        }
        match orca_sync("Closing an Orca terminal", &args, TIMEOUT_MS) {
            Ok(_) => Ok(()),
            Err(err) => {
                // A handle that went stale between the list and the close is a pane that closed on its own — what
                // closing wanted, like Tabby's 404.
                static GONE: OnceLock<Regex> = OnceLock::new();
                let gone = GONE.get_or_init(|| Regex::new("stale|not_found|unknown_terminal").unwrap());
                if err.downcast_ref::<OrcaCommandError>().and_then(|e| e.code.as_deref()).map(|c| !c.is_empty() && gone.is_match(c)).unwrap_or(false) {
                    return Ok(());
                }
                Err(err)
            }
        }
    }

    fn new_tab(&self, _focus_window_id: Option<&str>) -> Result<bool> {
        orca_async("Opening an Orca terminal", &["terminal", "create", "--worktree", "active", "--focus"], TIMEOUT_MS)?;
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
        let t = self.terminal_of(tab_id)?;
        // A split tab has one title for all its panes; name the pane instead.
        let split = t.map(|t| self.panes_in_tab(&t.tab_id) > 1).unwrap_or(false);
        let h = handle_of(tab_id);
        orca_async("Renaming an Orca terminal", &["terminal", if split { "set-pane-title" } else { "rename" }, "--terminal", &h, "--title", name], TIMEOUT_MS)?;
        Ok(())
    }

    fn open_tab_direct(&self, opts: &OpenTabOpts) -> Option<Result<NewBlock>> {
        Some((|| {
            let ws = self.workspace_for(&opts.cwd)?;
            // Orca types --command into the interactive shell it starts for the pane. `exec` the launch argv from
            // there, so the pane's shell process BECOMES the launch process — the same tree a Tabby tab has. That
            // matters beyond tidiness: a suspended tab is recognised by its shell's argv (`true cctabs-suspended
            // <id>`), and typed into the shell instead it runs inside zsh with no process carrying the tag — restore
            // then waited 20s for a placeholder that could never appear. tab_launch_argv's own trailing
            // `exec $SHELL -l -i` keeps the pane alive once Claude exits.
            let mut script_err: Option<anyhow::Error> = None;
            let mut write = |body: &str| match write_launch_script(body) {
                Ok(f) => f,
                Err(e) => {
                    script_err = Some(e);
                    String::new()
                }
            };
            let launch = orca_launch_line(&real_or(&opts.cwd), &opts.command, &opts.args, platform_name(), Some(&mut write));
            if let Some(e) = script_err {
                return Err(e);
            }
            let wid = format!("id:{}", ws.id);
            let mut args = vec!["terminal", "create", "--worktree", wid.as_str(), "--title", opts.title.as_str(), "--command", launch.line.as_str()];
            if let Some(shell) = launch.shell {
                args.extend(["--shell", shell]);
            }
            // Orca creates without switching by default; cctabs' default is to show the new tab.
            if !opts.background {
                args.push("--focus");
            }
            let r = orca_async("Opening an Orca terminal", &args, TIMEOUT_MS)?;
            let term = r.get("terminal").cloned().unwrap_or(Value::Null);
            let Some(handle) = str_at(&term, "handle").filter(|h| !h.is_empty()).map(String::from) else {
                return Err(OrcaCommandError::new("Opening an Orca terminal", None, "Orca returned no terminal handle").into());
            };
            if let (Some(pty), Some(pid)) = (str_at(&term, "ptyId").filter(|p| !p.is_empty()), term.get("processId").and_then(|p| p.as_f64())) {
                self.st().pid_by_pty.insert(pty.to_string(), pid as u32);
            }
            // Pin the title. `create --title` names the tab only until a program sets its own: on Windows the Git Bash
            // prompt's OSC title (`CLANGARM64:C:/…`) replaced it the moment Claude exited (measured 2026-11-04), and a
            // cctabs tab is found by its name. An explicit rename is the tab's own title. On failure the create's
            // title stands.
            let _ = orca_async("Naming an Orca terminal", &["terminal", "rename", "--terminal", &handle, "--title", &opts.title], TIMEOUT_MS);
            Ok(NewBlock { block_id: block_id_of(&handle), tab_id: block_id_of(&handle) })
        })())
    }

    fn backend_capabilities(&self) -> Option<Vec<String>> {
        // Orca has no tab colours and no tab reordering in its CLI, so `tab-color` is absent and
        // set_tab_color/reorder_tabs stay unimplemented. Everything else is native: pids from Orca itself, a rendered
        // screen, creates that return only once the process exists (and don't depend on focus to spawn), and
        // switching tabs.
        // On Windows, also `suspend-by-new-tab` (CAP_SUSPEND_BY_NEW_TAB in suspend_ops.rs; a literal here to keep this
        // module free of that import): typing into a pane while its processes change is not dependable there.
        let mut caps: Vec<String> = ["stable-pid", "screen", "spawn-waits-for-pty", "tab-focus", "native-prompt"].map(String::from).to_vec();
        if cfg!(windows) {
            caps.push("suspend-by-new-tab".into());
        }
        Some(caps)
    }

    fn screen_text(&self, block_id: &str) -> Option<Option<String>> {
        let Ok(r) = self.read(block_id, None, true) else { return Some(None) };
        if r.source.as_deref() != Some("screen") {
            return Some(None);
        }
        // Typed-but-unsent input that the screen does not show (see draft_with_orca), as one extra line so a check
        // for "did my text land" can find it. No `❯` on it: readiness checks look for that glyph.
        let mut lines = r.tail;
        if let Some(d) = r.draft.as_deref().map(str::trim).filter(|d| !d.is_empty()) {
            lines.push(format!("(typed, not yet sent: {d})"));
        }
        Some(Some(lines.join("\n")))
    }

    fn input_draft(&self, block_id: &str) -> Option<DraftState> {
        Some(match self.read(block_id, None, true) {
            Ok(r) if r.source.as_deref() != Some("screen") => DraftState::Unknown { why: "Orca could not render this terminal's screen".into() },
            // Typed text lives in Orca's own `draft`, not on the screen (see draft_with_orca); a prompt suggestion
            // lands there too, and the draft guard tells the two apart with confirm_draft.
            Ok(r) => draft_with_orca(draft_from_screen(&r.tail), r.draft.as_deref()),
            Err(e) => DraftState::Unknown { why: format!("could not read the screen: {e}") },
        })
    }

    /// Orca's screen has no dimming, so Claude's dim prompt suggestion reads as typed text. Type one probe letter and
    /// look: a suggestion is replaced by it, a draft keeps its text with the letter on the end. Then Backspace takes
    /// the letter back. See probe_verdict.
    fn confirm_draft(&self, block_id: &str, draft: &DraftState) -> Option<Result<DraftState>> {
        Some((|| {
            self.send_input(block_id, DRAFT_PROBE)?;
            std::thread::sleep(Duration::from_millis(400));
            let after = self.input_draft(block_id).unwrap_or(DraftState::Unknown { why: String::new() });
            self.send_input(block_id, "\x7f")?;
            Ok(probe_verdict(draft, &after))
        })())
    }

    fn submit_prompt(&self, block_id: &str, text: &str, wait_sec: Option<u64>) -> Option<Result<Option<PromptDelivery>>> {
        Some((|| {
            // Only for a pane Orca knows runs an agent: for anything else `--enter` is a raw write with no
            // observation, and cctabs' own path is better.
            let h = handle_of(block_id);
            let t = orca_sync("Reading an Orca terminal", &["terminal", "show", "--terminal", &h], TIMEOUT_MS)?;
            if t.get("terminal").and_then(|x| str_at(x, "agentIdentity")).filter(|a| !a.is_empty()).is_none() {
                return Ok(None);
            }
            let wait = wait_sec.unwrap_or(20);
            let r = orca_async(
                "Sending to an Orca terminal",
                &["terminal", "send", "--terminal", &h, "--text", text, "--enter", "--wait-submit", &wait.to_string()],
                (wait + 30) * 1000,
            )?;
            Ok(Some(delivery_from_receipt(&r)))
        })())
    }

    fn send_input(&self, block_id: &str, text: &str) -> Result<Value> {
        // Verbatim to the PTY (no --enter): control bytes and `\r` pass through.
        orca_async("Sending to an Orca terminal", &["terminal", "send", "--terminal", &handle_of(block_id), "--text", text], TIMEOUT_MS)
    }

    fn get_all_data(&self) -> Result<AllData> {
        let terminals = self.terminals()?;
        let blocks = self.blocks_of(&terminals);
        let mut tabs_by_id: HashMap<String, Vec<Block>> = HashMap::new();
        let mut tab_order = vec![];
        for b in &blocks {
            if !tabs_by_id.contains_key(&b.tabid) {
                tab_order.push(b.tabid.clone());
            }
            tabs_by_id.insert(b.tabid.clone(), vec![b.clone()]);
        }
        let titles = self.st().tab_titles.clone();
        let tab_names: HashMap<String, String> = pane_names(&terminals, &titles).into_iter().filter(|(id, _)| tabs_by_id.contains_key(id)).collect();
        let mut by_ws: Vec<WorkspaceData> = vec![];
        for t in &terminals {
            let bid = block_id_of(&t.handle);
            if !tabs_by_id.contains_key(&bid) {
                continue;
            }
            let id = t.worktree_id.clone().unwrap_or_else(|| "orca".into());
            match by_ws.iter_mut().find(|w| w.oid == id) {
                Some(w) => w.tabids.push(bid),
                None => {
                    let src = t.worktree_path.clone().unwrap_or_else(|| id.clone());
                    let last = src.split('/').next_back().unwrap_or("");
                    let name = if last.is_empty() { id.clone() } else { last.to_string() };
                    by_ws.push(WorkspaceData { oid: id, name, tabids: vec![bid] });
                }
            }
        }
        // windowid is the workspace id: Orca has one window, and the field only has to be non-empty for a workspace to
        // count as open.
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
            .filter(|w| {
                let d = &w.workspacedata;
                let oid = d.oid.to_lowercase();
                d.oid == query || d.name.to_lowercase() == q || oid.ends_with(&format!("::{q}")) || oid.ends_with(&format!("/{q}"))
            })
            .map(|w| WorkspaceMatch { data: w.workspacedata.clone(), window_id: w.windowid.clone() })
            .collect()
    }

    /// The pane cctabs runs in.
    ///
    /// By pid first: the pane whose shell is one of our ancestors. An environment variable is inherited by anything
    /// started from a pane — another terminal app launched from one included — while ancestry cannot be.
    ///
    /// Then `ORCA_TERMINAL_HANDLE`, which Orca exports into every pane, when that pane is in Orca's own list. On
    /// Windows this is the route that answers: Git Bash's fork-then-exec leaves a process whose Windows parent has
    /// already exited (measured 2026-11-04: `sh.exe` running a shim reported a ppid that was in no process table), so
    /// a walk up from cctabs stops a few levels short of the pane. The handle is not a guess either — Orca set it for
    /// this pane, and nothing cctabs starts re-exports it into another.
    fn current_tab_id(&self) -> Result<String> {
        if let Some(s) = self.st().self_handle.clone() {
            return Ok(s);
        }
        let ancestors: HashSet<u32> = walk_ancestor_pids(std::process::id(), 32).into_iter().collect();
        let blocks = self.blocks_list()?;
        let env = std::env::var("ORCA_TERMINAL_HANDLE").ok().filter(|e| !e.is_empty());
        let by_env = env.and_then(|e| blocks.iter().find(|b| b.blockid == block_id_of(&e)).map(|b| b.blockid.clone()));
        let by_pid = blocks.iter().find(|b| b.shell_pid.map(|p| ancestors.contains(&p)).unwrap_or(false)).map(|b| b.blockid.clone());
        let me = by_pid.or(by_env).unwrap_or_default();
        self.st().self_handle = Some(me.clone());
        Ok(me)
    }

    fn current_block_id(&self) -> Result<String> {
        self.current_tab_id()
    }

    fn current_workspace_id(&self) -> Result<String> {
        let me = self.current_tab_id()?;
        if !me.is_empty() {
            if let Some(w) = self.terminal_of(&me)?.and_then(|t| t.worktree_id).filter(|w| !w.is_empty()) {
                return Ok(w);
            }
        }
        Ok(std::env::var("ORCA_WORKTREE_ID").ok().filter(|w| !w.is_empty()).unwrap_or_default())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn d(t: &str) -> DraftState {
        DraftState::Draft { text: t.into(), suggestion: None }
    }
    fn empty() -> DraftState {
        DraftState::Empty { suggestion: None }
    }
    fn strs(v: &[&str]) -> Vec<String> {
        v.iter().map(|s| s.to_string()).collect()
    }

    // once_started
    fn refusal(code: Option<&str>, reason: &str) -> anyhow::Error {
        OrcaCommandError::new("Reading Orca terminals", code.map(String::from), reason).into()
    }
    #[test]
    fn asks_again_while_orca_is_still_starting_a_terminal() {
        let mut n = 0;
        let r = once_started(Duration::from_secs(5), Duration::ZERO, || {
            n += 1;
            match n {
                1 => Err(refusal(Some("runtime_error"), STILL_STARTING)),
                2 => Err(refusal(Some(STILL_STARTING), "not yet")),
                _ => Ok(n),
            }
        });
        assert_eq!(r.unwrap(), 3);
    }
    #[test]
    fn any_other_refusal_is_returned_at_once() {
        let mut n = 0;
        let r: Result<()> = once_started(Duration::from_secs(5), Duration::ZERO, || {
            n += 1;
            Err(refusal(Some("selector_not_found"), "selector_not_found"))
        });
        assert!(r.is_err());
        assert_eq!(n, 1);
    }
    #[test]
    fn gives_up_with_orcas_own_words_when_it_never_starts() {
        let r: Result<()> = once_started(Duration::ZERO, Duration::ZERO, || Err(refusal(None, STILL_STARTING)));
        assert!(r.unwrap_err().to_string().contains(STILL_STARTING));
    }

    // parseEnvelope
    #[test]
    fn returns_result_on_ok() {
        assert_eq!(parse_envelope("x", r#"{"ok":true,"result":{"a":1}}"#, "", "0").unwrap(), json!({"a": 1}));
    }
    #[test]
    fn throws_the_error_code_and_first_next_step_on_ok_false() {
        let out = r#"{"ok":false,"error":{"code":"selector_not_found","message":"selector_not_found","data":{"nextSteps":["Run orca worktree list"]}}}"#;
        let e = parse_envelope("Opening", out, "", "0").unwrap_err();
        assert_eq!(e.code.as_deref(), Some("selector_not_found"));
        assert!(e.to_string().contains("Run orca worktree list"));
    }
    #[test]
    fn throws_never_returns_empty_when_there_is_no_json() {
        let e = parse_envelope("Reading", "", "orca: runtime not running", "1").unwrap_err();
        assert!(e.to_string().contains("runtime not running"));
    }

    // blocksFromTerminals
    fn t(over: Value) -> OrcaTerminal {
        let mut base = json!({ "handle": "term_a", "ptyId": "p1", "tabId": "T", "leafId": "L", "worktreeId": "r::/w", "worktreePath": "/w", "connected": true });
        for (k, v) in over.as_object().unwrap() {
            base[k] = v.clone();
        }
        serde_json::from_value(base).unwrap()
    }
    fn pids(v: &[(&str, u32)]) -> HashMap<String, u32> {
        v.iter().map(|(k, p)| (k.to_string(), *p)).collect()
    }
    fn same(p: u32) -> u32 {
        p
    }
    fn always(_: u32) -> bool {
        true
    }

    #[test]
    fn maps_a_pane_to_a_block_keyed_by_handle_with_its_shell_pid() {
        let b = &blocks_from_terminals(&[t(json!({ "agentIdentity": "claude" }))], &pids(&[("p1", 42)]), &same, &always)[0];
        assert_eq!(b.blockid, "a"); // the uuid, without Orca's term_ prefix
        assert_eq!(b.tabid, "a");
        assert_eq!(b.shell_pid, Some(42));
        assert_eq!(b.meta_get("cmd:cwd"), Some("/w"));
        assert_eq!(b.meta_get("orca:paneKey"), Some("T:L"));
        assert_eq!(b.meta_get("orca:agent"), Some("claude"));
    }
    #[test]
    fn drops_closed_orphaned_disconnected_handles() {
        assert!(blocks_from_terminals(&[t(json!({ "orphaned": true })), t(json!({ "handle": "b", "connected": false }))], &HashMap::new(), &same, &always).is_empty());
    }
    #[test]
    fn an_unstarted_tab_is_one_still_in_the_layout_with_no_process() {
        let all = [
            t(json!({ "handle": "new", "tabId": "t1", "ptyId": null, "connected": false })),
            t(json!({ "handle": "live", "tabId": "t2" })),
            t(json!({ "handle": "closed", "tabId": "gone", "ptyId": null, "connected": false })),
            t(json!({ "handle": "orphan", "tabId": "t1", "ptyId": null, "connected": false, "orphaned": true })),
        ];
        let titles = HashMap::from([("t1".to_string(), "blog".to_string()), ("t2".to_string(), "shop".to_string())]);
        assert_eq!(unstarted_terminals(&all, &titles).iter().map(|t| t.handle.as_str()).collect::<Vec<_>>(), vec!["new"]);
    }
    #[test]
    fn reads_the_homes_of_the_accounts_orca_manages() {
        assert_eq!(homes_in(&json!({ "accounts": [{ "home": "/a" }, { "id": "x" }, { "home": "" }], "activeAccountId": "1" })), vec!["/a"]);
        assert!(homes_in(&json!({})).is_empty());
    }
    #[test]
    fn drops_a_pane_whose_shell_has_exited_even_while_orca_still_lists_it() {
        let blocks = blocks_from_terminals(&[t(json!({})), t(json!({ "handle": "term_b", "ptyId": "p2" }))], &pids(&[("p1", 42), ("p2", 43)]), &same, &|p| p != 43);
        assert_eq!(blocks.iter().map(|b| b.blockid.as_str()).collect::<Vec<_>>(), vec!["a"]);
    }
    #[test]
    fn leaves_shell_pid_undefined_when_orca_reported_no_pid() {
        assert_eq!(blocks_from_terminals(&[t(json!({}))], &HashMap::new(), &same, &always)[0].shell_pid, None);
    }

    // pidsFromMemory
    #[test]
    fn keys_pids_by_pty_session_id() {
        let m = pids_from_memory(&json!({ "worktrees": [{ "sessions": [{ "sessionId": "p1", "pid": 7 }, { "sessionId": "p2" }] }] }));
        assert_eq!(m.into_iter().collect::<Vec<_>>(), vec![("p1".to_string(), 7)]);
    }

    // enclosingWorkspace
    fn wt(id: &str, path: &str, archived: bool) -> OrcaWorktree {
        OrcaWorktree { id: id.into(), path: path.into(), is_archived: archived.then_some(true), ..Default::default() }
    }
    fn ws() -> Vec<OrcaWorktree> {
        vec![wt("a", "/r", false), wt("b", "/r/wt/feature", false), wt("c", "/rx", false), wt("d", "/r/old", true)]
    }
    fn enc(dir: &str, w: &[OrcaWorktree], platform: &str) -> Option<String> {
        enclosing_workspace(dir, w, platform).map(|w| w.id.clone())
    }
    #[test]
    fn picks_the_deepest_workspace_containing_the_directory() {
        assert_eq!(enc("/r/wt/feature/src", &ws(), "darwin").as_deref(), Some("b"));
        assert_eq!(enc("/r/src", &ws(), "darwin").as_deref(), Some("a"));
        assert_eq!(enc("/r", &ws(), "darwin").as_deref(), Some("a"));
    }
    #[test]
    fn does_not_treat_a_shared_name_prefix_as_containment() {
        assert_eq!(enc("/rx/y", &ws(), "darwin").as_deref(), Some("c"));
        assert_eq!(enc("/rxy", &ws(), "darwin"), None);
    }
    #[test]
    fn skips_archived_workspaces() {
        assert_eq!(enc("/r/old/x", &ws(), "darwin").as_deref(), Some("a"));
    }

    // statusFromAgentState
    #[test]
    fn working_is_active_settled_states_are_idle_the_rest_defer_to_the_buffer() {
        assert_eq!(status_from_agent_state(Some("working")), Some(SessionStatus::Active));
        assert_eq!(status_from_agent_state(Some("done")), Some(SessionStatus::Idle));
        assert_eq!(status_from_agent_state(None), None);
        assert_eq!(status_from_agent_state(Some("something-new")), None);
    }

    // draftFromScreen
    fn rule() -> String {
        "─".repeat(40)
    }
    fn bx(line: &str) -> Vec<String> {
        strs(&["header", &rule(), line, &rule(), "  footer"])
    }
    #[test]
    fn reads_an_empty_box() {
        assert_eq!(draft_from_screen(&bx("❯")), empty());
    }
    #[test]
    fn treats_the_welcome_placeholder_as_empty_orca_rows_carry_no_dim_attribute() {
        assert_eq!(draft_from_screen(&bx("❯ Try \"how does index.ts work?\"")), empty());
    }
    #[test]
    fn treats_codexs_placeholder_as_empty() {
        assert_eq!(draft_from_screen(&strs(&[">_ OpenAI Codex (v0.164.0)", "› Ask Codex to do anything", "  ? for shortcuts"])), empty());
        assert_eq!(draft_from_screen(&strs(&[">_ OpenAI Codex (v0.164.0)", "› fix the tests", "  ? for shortcuts"])), d("fix the tests"));
    }
    #[test]
    fn reads_a_typed_draft_orca_renders_an_nbsp_after_the_glyph() {
        assert_eq!(draft_from_screen(&bx("❯ half typed draft")), d("half typed draft"));
    }

    // deliveryFromReceipt
    #[test]
    fn a_turn_that_started_is_submitted_and_observed() {
        let r = delivery_from_receipt(&json!({ "send": { "accepted": true, "prompt": { "stages": ["input_accepted", "turn_started"], "observation": "supported", "provider": "claude" } } }));
        assert_eq!((r.accepted, r.submitted, r.observed), (true, true, true));
        assert!(r.detail.contains("turn_started"));
    }
    #[test]
    fn a_plain_shell_is_accepted_but_unobserved() {
        let r = delivery_from_receipt(&json!({ "send": { "accepted": true, "prompt": { "stages": ["input_accepted"], "observation": "unsupported" } }, "warnings": ["cannot report delivery"] }));
        assert_eq!((r.accepted, r.submitted, r.observed), (true, false, false));
        assert!(r.detail.contains("cannot report delivery"));
    }

    // composeScrollback
    fn screen(tail: &[&str]) -> ScreenRead {
        ScreenRead { tail: strs(tail), source: Some("screen".into()), ..Default::default() }
    }
    #[test]
    fn is_the_screen_alone_when_it_covers_the_request_trailing_blank_rows_dropped() {
        assert_eq!(compose_scrollback(screen(&["a", "b", "c", "", ""]), 2, || -> Result<Vec<String>> { panic!("no stream read") }).unwrap(), "b\nc");
    }
    #[test]
    fn puts_older_stream_lines_in_front_without_the_streams_own_last_screenful() {
        let stream = strs(&["h1", "h2", "h3", "x-frag", "Bine 2"]);
        assert_eq!(compose_scrollback(screen(&["s1", "s2"]), 4, || Ok(stream)).unwrap(), "h2\nh3\ns1\ns2");
    }
    #[test]
    fn falls_back_to_whatever_came_back_when_no_screen_could_be_rendered() {
        let r = ScreenRead { tail: strs(&["1", "2", "3"]), source: Some("screen-unavailable".into()), ..Default::default() };
        assert_eq!(compose_scrollback(r, 2, || Ok(vec![])).unwrap(), "2\n3");
    }

    // shellsUnderLogins
    #[test]
    fn maps_a_login_to_its_only_child_and_keeps_its_own_pid_otherwise() {
        let rows = [(11, 10), (21, 20), (22, 20), (99, 11)];
        assert_eq!(shells_under_logins(&[10, 20, 30], &rows), vec![(10, 11), (20, 20), (30, 30)]);
    }

    // paneNames
    fn term(handle: &str, tab_id: &str, title: &str, agent: Option<&str>) -> OrcaTerminal {
        OrcaTerminal { handle: format!("term_{handle}"), tab_id: tab_id.into(), title: Some(title.into()), agent_identity: agent.map(String::from), ..Default::default() }
    }
    fn titles(v: &[(&str, &str)]) -> HashMap<String, String> {
        v.iter().map(|(a, b)| (a.to_string(), b.to_string())).collect()
    }
    #[test]
    fn names_a_single_pane_tab_by_its_tab_title_not_the_pane_title() {
        let n = pane_names(&[term("aaaaaaaa1", "T", "old-osc-title", Some("claude"))], &titles(&[("T", "renamed")]));
        assert_eq!(n["aaaaaaaa1"], "renamed");
    }
    #[test]
    fn keeps_split_panes_apart_when_a_new_pane_inherited_the_tab_title_the_agent_pane_keeps_the_name() {
        let n = pane_names(&[term("bbbbbbbb1", "T", "orca-split", None), term("aaaaaaaa1", "T", "orca-split", Some("claude"))], &titles(&[("T", "orca-split")]));
        assert_eq!(n["aaaaaaaa1"], "orca-split");
        assert_eq!(n["bbbbbbbb1"], "orca-split [bbbbbbbb]");
    }
    #[test]
    fn a_split_pane_renamed_with_set_pane_title_goes_by_its_pane_title() {
        let b = OrcaTerminal { pane_title: Some("split-shell".into()), ..term("bbbbbbbb1", "T", "orca-split", None) };
        let n = pane_names(&[term("aaaaaaaa1", "T", "orca-split", Some("claude")), b], &titles(&[("T", "orca-split")]));
        assert_eq!((n["aaaaaaaa1"].as_str(), n["bbbbbbbb1"].as_str()), ("orca-split", "split-shell"));
    }
    #[test]
    fn uses_pane_titles_in_a_split_tab_when_they_differ() {
        let n = pane_names(&[term("a1", "T", "api", None), term("b1", "T", "web", None)], &titles(&[("T", "shared")]));
        assert_eq!((n["a1"].as_str(), n["b1"].as_str()), ("api", "web"));
    }

    // Windows paths
    #[test]
    fn treats_slash_direction_and_case_as_the_same_folder_on_win32_only() {
        assert_eq!(path_key("C:\\Users\\dev\\X\\", "win32"), "c:/users/dev/x");
        assert_eq!(path_key("/Users/Dev/X/", "darwin"), "/Users/Dev/X");
    }
    #[test]
    fn finds_the_workspace_containing_a_directory_across_spellings() {
        let w = vec![wt("a", "C:\\Users\\dev\\proj", false), wt("b", "C:/Users/dev/proj2", false)];
        assert_eq!(enc("c:/users/dev/proj/src", &w, "win32").as_deref(), Some("a"));
        assert_eq!(enc("C:\\Users\\dev\\proj2", &w, "win32").as_deref(), Some("b"));
        assert_eq!(enc("C:\\Users\\dev\\proj22", &w, "win32"), None);
    }

    // orcaLaunchLine
    #[test]
    fn posix_cd_then_exec_the_launch_argv() {
        assert_eq!(
            orca_launch_line("/r/x", "/bin/zsh", &strs(&["-l", "-i", "-c", "claude"]), "darwin", None),
            OrcaLaunch { line: "cd '/r/x' && exec '/bin/zsh' '-l' '-i' '-c' 'claude'".into(), shell: None }
        );
    }
    #[test]
    fn windows_git_bash_asks_orca_for_git_bash_and_uses_forward_slashes() {
        assert_eq!(
            orca_launch_line("C:\\Users\\dev\\p", "C:\\Program Files\\Git\\bin\\bash.exe", &strs(&["-l", "-i", "-c", "claude"]), "win32", None),
            OrcaLaunch { line: "cd 'C:/Users/dev/p' && exec 'C:/Program Files/Git/bin/bash.exe' '-l' '-i' '-c' 'claude'".into(), shell: Some("git-bash") }
        );
    }
    #[test]
    fn windows_cmd_asks_orca_for_cmd_exe_and_nests_cmd_k() {
        assert_eq!(
            orca_launch_line("C:\\Users\\dev\\p", "C:\\Windows\\System32\\cmd.exe", &strs(&["/k", "claude --name \"x\""]), "win32", None),
            OrcaLaunch { line: "cd /d \"C:\\Users\\dev\\p\" && C:\\Windows\\System32\\cmd.exe /k claude --name \"x\"".into(), shell: Some("cmd.exe") }
        );
    }

    // orcaLaunchLine on Windows: long bodies go into a script
    const BASH: &str = "C:\\Program Files\\Git\\bin\\bash.exe";
    #[test]
    fn keeps_a_placeholder_marker_on_the_command_line_and_sources_the_rest() {
        let body = format!("true cctabs-suspended 11111111-2222-3333-4444-555555555555; {}read w", "printf x; ".repeat(40));
        let mut written = String::new();
        let mut w = |b: &str| {
            written = b.to_string();
            "C:/T/launch.sh".to_string()
        };
        let r = orca_launch_line("C:\\p", BASH, &strs(&["-l", "-i", "-c", &body]), "win32", Some(&mut w));
        assert!(r.line.contains("true cctabs-suspended 11111111-2222-3333-4444-555555555555; . '\\''C:/T/launch.sh'\\''"), "{}", r.line);
        assert!(written.starts_with("printf x;"));
        assert!(r.line.len() < ORCA_INLINE_MAX * 2);
    }
    #[test]
    fn a_long_claude_body_without_a_marker_is_sourced_whole() {
        let body = format!("claude {}--name \"x\"; exec bash -l -i", "--flag ".repeat(30));
        let mut written = String::new();
        let mut w = |b: &str| {
            written = b.to_string();
            "C:/T/l.sh".to_string()
        };
        let r = orca_launch_line("C:\\p", BASH, &strs(&["-l", "-i", "-c", &body]), "win32", Some(&mut w));
        assert_eq!(written, body);
        assert_eq!(r.line, "cd 'C:/p' && exec 'C:/Program Files/Git/bin/bash.exe' '-l' '-i' '-c' '. '\\''C:/T/l.sh'\\'''");
    }
    #[test]
    fn a_short_body_stays_inline() {
        let mut w = |_: &str| -> String { panic!("no script for a short body") };
        assert!(orca_launch_line("C:\\p", BASH, &strs(&["-l", "-i", "-c", "claude"]), "win32", Some(&mut w)).line.contains("'-c' 'claude'"));
    }

    // orcaBinCandidates
    #[test]
    fn prefers_the_override_then_orcas_own_bin_dir_then_the_install_location() {
        let env = |pairs: &'static [(&'static str, &'static str)]| move |k: &str| pairs.iter().find(|(a, _)| *a == k).map(|(_, v)| v.to_string());
        assert_eq!(
            orca_bin_candidates(&env(&[("ORCA_CLI_BIN_DIR", "C:\\o\\bin\\"), ("LOCALAPPDATA", "C:\\L")]), "win32"),
            strs(&["C:\\o\\bin\\orca.exe", "C:\\L\\Programs\\orca\\resources\\bin\\orca.exe"])
        );
        assert_eq!(orca_bin_candidates(&env(&[("CCTABS_ORCA_BIN", "/x/orca")]), "darwin")[0], "/x/orca");
        assert!(orca_bin_candidates(&env(&[]), "linux").is_empty());
    }

    // draftWithOrca
    #[test]
    fn a_box_the_screen_shows_empty_but_orca_says_holds_text_is_a_draft_windows() {
        assert_eq!(draft_with_orca(empty(), Some(" half typed ")), d("half typed"));
    }
    #[test]
    fn otherwise_the_screen_stands() {
        assert_eq!(draft_with_orca(empty(), None), empty());
        assert_eq!(draft_with_orca(d("x"), Some("y")), d("x"));
        let u = DraftState::Unknown { why: "w".into() };
        assert_eq!(draft_with_orca(u.clone(), Some("y")), u);
    }

    // capabilities
    #[test]
    fn advertises_suspend_by_new_tab_only_on_windows_with_the_token_suspend_ops_reads() {
        let caps = OrcaAdapter::new().backend_capabilities().unwrap();
        assert_eq!(caps.iter().any(|c| c == "suspend-by-new-tab"), cfg!(windows));
    }

    // probeVerdict
    #[test]
    fn probe_a_suggestion_the_probe_letter_replaced_it() {
        let dr = d("Reply with exactly RW-4");
        assert_eq!(probe_verdict(&dr, &d(DRAFT_PROBE)), DraftState::Empty { suggestion: Some("Reply with exactly RW-4".into()) });
    }
    #[test]
    fn probe_a_draft_the_letter_went_on_the_end() {
        let dr = d("Reply with exactly RW-4");
        assert_eq!(probe_verdict(&dr, &d(&format!("Reply with exactly RW-4{DRAFT_PROBE}"))), dr);
    }
    #[test]
    fn probe_a_box_that_did_not_change_keeps_the_draft() {
        let dr = d("Reply with exactly RW-4");
        assert_eq!(probe_verdict(&dr, &dr), dr);
    }
    #[test]
    fn probe_an_unreadable_box_keeps_the_draft() {
        let dr = d("Reply with exactly RW-4");
        assert_eq!(probe_verdict(&dr, &DraftState::Unknown { why: "x".into() }), dr);
    }

    #[test]
    fn exec_file_exit_reads_as_node_reported_it() {
        let r = |status, code: Option<&str>| RunOutput { status, error_code: code.map(String::from), ..Default::default() };
        assert_eq!(exec_file_exit(&r(Some(0), None)), "0");
        assert_eq!(exec_file_exit(&r(Some(2), None)), "2");
        assert_eq!(exec_file_exit(&r(None, Some("ENOENT"))), "ENOENT");
        assert_eq!(exec_file_exit(&r(None, Some("ETIMEDOUT"))), "1");
    }
}
