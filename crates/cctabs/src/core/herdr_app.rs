//! The cctabs adapter for the Herdr app (https://herdr.dev), the desktop app beside Herdr TUI. Two programs of its own
//! are driven, and nothing of ours runs inside the app:
//!   - herdr-core (`hc`), which runs the terminals and keeps them alive without a window. `hc connect` speaks its
//!     JSON-RPC over stdin/stdout: the terminal list, status, screens, typing, sending.
//!   - `herdr-app do <command>`, which talks to the open window: spaces, tabs, names, order.
//!
//! Model mapping:
//!   - a cctabs block/tab is one hc terminal shown in a tab of the app, addressed `t7-<created>`. hc numbers terminals
//!     from t1 in every core, so the number alone would confuse two cores' tabs in cctabs' own records.
//!   - its name is the app tab's name, or the pane's own name in a split tab.
//!   - a cctabs workspace is a space.
//!
//! The layout (spaces, tabs, names) is a document the core keeps, so reading works with the window closed. Opening,
//! renaming and reordering tabs need it open, and say so.
//!
//! Which core: the one `hc` picks (HC_SESSION, else the default), so inside a terminal of the app it is that one's.

use std::collections::{HashMap, HashSet};
use std::io::{BufRead, BufReader, Read, Write};
use std::path::{Path, PathBuf};
use std::process::{Child, ChildStdin, Command, Stdio};
use std::sync::mpsc::{channel, Receiver};
use std::sync::{Mutex, OnceLock};
use std::time::{Duration, Instant};

use anyhow::{anyhow, bail, Result};
use serde_json::{json, Value};

use crate::core::adapter::{AdapterMethod, NewBlock, OpenTabOpts, PromptDelivery, TerminalAdapter, WorkspaceMatch};
use crate::core::config::home_dir;
use crate::core::herdr::{row_from_ansi, status_from_agent_status};
use crate::core::input_draft::{read_input_draft, DraftState, ScreenRow};
use crate::core::orca::{path_key, real_or};
use crate::core::session_status::classify_terminal_buffer;
use crate::core::shell::platform_name;
use crate::core::tab_exit::pid_alive;
use crate::core::tab_match::{match_tabs_by_name, normalize_tab_name};
use crate::core::tabby::walk_ancestor_pids;
use crate::core::terminal::run_captured;
use crate::types::{AllData, Block, SessionStatus, Workspace, WorkspaceData};

/// Backend capability: a program in the tab can report the command that resumes it (OSC 7577), and the terminal runs
/// that command when it comes back after a restart. See core/resume_report.rs.
pub const CAP_RESUME_REPORT: &str = "resume-report";

const TIMEOUT: Duration = Duration::from_secs(30);

fn env_set(k: &str) -> Option<String> {
    std::env::var(k).ok().filter(|v| !v.is_empty())
}

// ---- finding the two programs ----

/// The app's own folder: HERDR_APP_HOME, else `herdr-app` in the config folder.
fn app_home() -> PathBuf {
    if let Some(h) = env_set("HERDR_APP_HOME") {
        return h.into();
    }
    env_set("XDG_CONFIG_HOME").map(PathBuf::from).unwrap_or_else(|| home_dir().join(".config")).join("herdr-app")
}

fn exe(name: &str) -> String {
    if cfg!(windows) { format!("{name}.exe") } else { name.to_string() }
}

fn on_path(name: &str) -> Option<PathBuf> {
    std::env::split_paths(&std::env::var_os("PATH")?).map(|d| d.join(exe(name))).find(|p| p.is_file())
}

/// Some window managers ship an unrelated `hc`: only one that calls itself `hc <version>` is herdr-core.
fn is_core(p: &Path) -> bool {
    let r = run_captured(&p.to_string_lossy(), &["--version"], None, Some(Duration::from_secs(5)));
    r.status == Some(0) && r.stdout.starts_with("hc ")
}

/// herdr-core, looked for where the app looks: CCTABS_HC_BIN, the app's `core` setting, PATH, the usual folders.
pub fn hc_bin() -> Option<String> {
    static FOUND: OnceLock<Option<String>> = OnceLock::new();
    FOUND
        .get_or_init(|| {
            if let Some(b) = env_set("CCTABS_HC_BIN") {
                return Some(b);
            }
            let setting = std::fs::read_to_string(app_home().join("settings.json"))
                .ok()
                .and_then(|s| serde_json::from_str::<Value>(&s).ok())
                .and_then(|v| v.get("core").and_then(Value::as_str).map(PathBuf::from));
            let home = home_dir();
            let mut c: Vec<PathBuf> = setting.into_iter().collect();
            c.extend(on_path("herdr-core"));
            c.extend(on_path("hc"));
            if cfg!(windows) {
                if let Some(l) = env_set("LOCALAPPDATA") {
                    c.push(Path::new(&l).join("Programs").join("herdr-core").join("herdr-core.exe"));
                }
            } else {
                for d in [home.join(".local/bin"), "/opt/homebrew/bin".into(), "/usr/local/bin".into(), home.join(".cargo/bin")] {
                    c.push(d.join("herdr-core"));
                    c.push(d.join("hc"));
                }
                c.push(home.join(".local/share/herdr-core/current/Contents/MacOS/herdr-core"));
            }
            c.into_iter().find(|p| p.is_file() && is_core(p)).map(|p| p.to_string_lossy().into_owned())
        })
        .clone()
}

/// The app's command line: CCTABS_HERDR_APP_BIN, PATH, the usual folders.
pub fn app_bin() -> Option<String> {
    if let Some(b) = env_set("CCTABS_HERDR_APP_BIN") {
        return Some(b);
    }
    let home = home_dir();
    let mut c: Vec<PathBuf> = on_path("herdr-app").into_iter().collect();
    if cfg!(target_os = "macos") {
        c.push(home.join(".local/bin/herdr-app"));
        c.push("/Applications/Herdr.app/Contents/MacOS/Herdr".into());
        c.push(home.join("Applications/Herdr.app/Contents/MacOS/Herdr"));
    } else if cfg!(windows) {
        if let Some(l) = env_set("LOCALAPPDATA") {
            c.push(Path::new(&l).join("Programs").join("herdr-app").join("herdr-app.exe"));
        }
    } else {
        c.push(home.join(".local/bin/herdr-app"));
    }
    c.into_iter().find(|p| p.is_file()).map(|p| p.to_string_lossy().into_owned())
}

/// `herdr-app <args>`, its JSON answer. The window answers; without one this fails.
fn app_call(what: &str, args: &[&str]) -> Result<Value> {
    let bin = app_bin().ok_or_else(|| anyhow!("{what}: the `herdr-app` command was not found. Install the Herdr app from https://herdr.dev"))?;
    let r = run_captured(&bin, args, None, Some(TIMEOUT));
    if let Some(e) = r.error {
        bail!("{what}: {e}");
    }
    let text = if r.stdout.trim().is_empty() { r.stderr.trim() } else { r.stdout.trim() };
    match serde_json::from_str::<Value>(text) {
        Ok(v) => match v.get("error").filter(|e| !e.is_null()) {
            Some(e) => bail!("{what}: {}", e.as_str().map(String::from).unwrap_or_else(|| e.to_string())),
            None => Ok(v),
        },
        Err(_) if r.status == Some(0) => Ok(Value::Null),
        Err(_) => bail!("{what}: {}", if text.is_empty() { "the Herdr app did not answer. Open its window and try again" } else { text }),
    }
}

fn app_do(what: &str, command: &str, args: Value) -> Result<Value> {
    app_call(what, &["do", command, &args.to_string()])
}

/// True when the app's window answers.
pub fn herdr_app_responds() -> bool {
    app_bin().is_some_and(|bin| {
        let r = run_captured(&bin, &["status"], None, Some(Duration::from_secs(5)));
        r.status == Some(0) && serde_json::from_str::<Value>(r.stdout.trim()).is_ok_and(|v| v.get("error").is_none() && v.get("layout").is_some())
    })
}

// ---- herdr-core's API ----

const DATA: u8 = 0;
const CLOSE: u8 = 2;

struct Frame {
    channel: u32,
    kind: u8,
    payload: Vec<u8>,
}

fn encode(channel: u32, kind: u8, payload: &[u8]) -> Vec<u8> {
    let mut b = Vec::with_capacity(9 + payload.len());
    b.extend(channel.to_le_bytes());
    b.push(kind);
    b.extend((payload.len() as u32).to_le_bytes());
    b.extend(payload);
    b
}

fn read_frame(r: &mut impl Read) -> std::io::Result<Frame> {
    let mut h = [0u8; 9];
    r.read_exact(&mut h)?;
    let len = u32::from_le_bytes([h[5], h[6], h[7], h[8]]) as usize;
    let mut payload = vec![0; len];
    r.read_exact(&mut payload)?;
    Ok(Frame { channel: u32::from_le_bytes([h[0], h[1], h[2], h[3]]), kind: h[4], payload })
}

/// One framed connection to the core, over `hc connect`.
struct Core {
    child: Child,
    stdin: ChildStdin,
    frames: Receiver<Frame>,
    next: u64,
}

impl Drop for Core {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

impl Core {
    fn open() -> Result<Core> {
        let bin = hc_bin().ok_or_else(|| anyhow!("herdr-core (`hc`) was not found. The Herdr app installs it: https://herdr.dev"))?;
        let mut child = Command::new(&bin)
            .arg("connect")
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .spawn()
            .map_err(|e| anyhow!("Starting `{bin} connect`: {e}"))?;
        let mut stdin = child.stdin.take().ok_or_else(|| anyhow!("no stdin to `hc connect`"))?;
        let stdout = child.stdout.take().ok_or_else(|| anyhow!("no stdout from `hc connect`"))?;
        let hello = json!({ "jsonrpc": "2.0", "id": 0, "method": "hello", "params": { "framed": true } });
        stdin.write_all(format!("{hello}\n").as_bytes())?;
        stdin.flush()?;
        let (tx, rx) = channel();
        let (greet_tx, greet_rx) = channel();
        std::thread::spawn(move || {
            let mut r = BufReader::new(stdout);
            // The answer to `hello` is still one line; frames follow it.
            let mut line = String::new();
            let ok = r.read_line(&mut line).is_ok_and(|n| n > 0);
            if greet_tx.send(if ok { Some(line) } else { None }).is_err() || !ok {
                return;
            }
            while let Ok(f) = read_frame(&mut r) {
                if tx.send(f).is_err() {
                    return;
                }
            }
        });
        let core = Core { child, stdin, frames: rx, next: 0 };
        let greeting = greet_rx.recv_timeout(TIMEOUT).ok().flatten().ok_or_else(|| anyhow!("herdr-core did not answer"))?;
        let v: Value = serde_json::from_str(&greeting).map_err(|_| anyhow!("herdr-core answered: {}", greeting.trim()))?;
        reply(&v, "Connecting to herdr-core")?;
        Ok(core)
    }

    /// Call a method; frames of other channels that arrive meanwhile go to `other`.
    fn call_with(&mut self, method: &str, params: Value, other: &mut Vec<Frame>) -> Result<Value> {
        self.next += 1;
        let id = self.next;
        let msg = json!({ "jsonrpc": "2.0", "id": id, "method": method, "params": params });
        self.stdin.write_all(&encode(0, DATA, msg.to_string().as_bytes()))?;
        self.stdin.flush()?;
        let deadline = Instant::now() + Duration::from_secs(60);
        loop {
            let left = deadline.saturating_duration_since(Instant::now());
            let f = self.frames.recv_timeout(left).map_err(|_| anyhow!("herdr-core did not answer `{method}`"))?;
            if f.channel != 0 {
                other.push(f);
                continue;
            }
            let v: Value = serde_json::from_slice(&f.payload)?;
            if v.get("id").and_then(Value::as_u64) == Some(id) {
                return reply(&v, method);
            }
        }
    }

    fn call(&mut self, method: &str, params: Value) -> Result<Value> {
        self.call_with(method, params, &mut Vec::new())
    }

    /// Join a terminal's stream at the size it has, so nothing is resized.
    fn attach(&mut self, address: &str, observe: bool, other: &mut Vec<Frame>) -> Result<(u32, usize)> {
        let t = self.call("terminal.get", json!({ "terminal": address }))?;
        let n = |k: &str, or: u64| t.get(k).and_then(Value::as_u64).filter(|n| *n > 0).unwrap_or(or);
        let (cols, rows) = (n("cols", 80), n("rows", 24));
        let r = self.call_with(
            "terminal.attach",
            json!({ "terminal": address, "observe": observe, "resumed": true, "history": 0, "cols": cols, "rows": rows }),
            other,
        )?;
        let ch = r.get("channel").and_then(Value::as_u64).ok_or_else(|| anyhow!("herdr-core gave no channel for {address}"))?;
        Ok((ch as u32, cols as usize))
    }
}

/// `error.data.code` or the message, for a failed call.
#[derive(Debug)]
struct CoreError {
    what: String,
    code: String,
    message: String,
}
impl std::fmt::Display for CoreError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}: {}", self.what, self.message)
    }
}
impl std::error::Error for CoreError {}

fn reply(v: &Value, what: &str) -> Result<Value> {
    if let Some(e) = v.get("error").filter(|e| !e.is_null()) {
        let code = e.pointer("/data/code").or_else(|| e.pointer("/data/kind")).and_then(Value::as_str).unwrap_or("").to_string();
        let message = e.get("message").and_then(Value::as_str).unwrap_or("failed").to_string();
        return Err(CoreError { what: what.into(), code, message }.into());
    }
    Ok(v.get("result").cloned().unwrap_or(Value::Null))
}

fn core_code(e: &anyhow::Error) -> &str {
    e.downcast_ref::<CoreError>().map(|c| c.code.as_str()).unwrap_or("")
}

// ---- pure helpers (unit-tested) ----

/// What cctabs keeps of an hc terminal record.
#[derive(Debug, Clone, Default, PartialEq)]
struct Term {
    address: String,
    id: String,
    pid: Option<u32>,
    cwd: String,
    status: Option<String>,
}

fn base36(mut n: u64) -> String {
    let mut out = vec![];
    loop {
        out.push(char::from_digit((n % 36) as u32, 36).unwrap_or('0'));
        n /= 36;
        if n == 0 {
            break;
        }
    }
    out.iter().rev().collect()
}

/// `t7-<created>`: the created time is the same after the core brings a terminal back, so the id is too.
fn id_of(address: &str, created_ms: u64) -> String {
    format!("{address}-{}", base36(created_ms))
}

fn address_of(block_id: &str) -> &str {
    block_id.split('-').next().unwrap_or(block_id)
}

fn term_of(v: &Value) -> Option<Term> {
    let s = |k: &str| v.get(k).and_then(Value::as_str).map(String::from);
    if v.get("state").and_then(Value::as_str) != Some("live") {
        return None;
    }
    let address = s("address")?;
    let fg = v.pointer("/foreground/cwd").and_then(Value::as_str).filter(|c| !c.is_empty()).map(String::from);
    Some(Term {
        id: id_of(&address, v.get("created_ms").and_then(Value::as_u64).unwrap_or(0)),
        pid: v.get("pid").and_then(Value::as_u64).map(|p| p as u32),
        cwd: fg.or_else(|| s("cwd")).unwrap_or_default(),
        status: s("status"),
        address,
    })
}

/// One terminal's place in the app's layout.
#[derive(Debug, Clone, Default, PartialEq)]
struct Place {
    address: String,
    pane: String,
    /// The pane's own name.
    pane_name: String,
    tab: String,
    tab_name: String,
    space: String,
    space_name: String,
    /// Terminals in the same tab.
    in_tab: usize,
}

#[derive(Debug, Clone, Default, PartialEq)]
struct Space {
    id: String,
    name: String,
    folder: String,
    /// On another machine: cctabs works with this computer's sessions only.
    remote: bool,
}

/// The app's layout document as places, in the order the app shows them.
fn read_layout(doc: &Value) -> (Vec<Space>, Vec<Place>) {
    let s = |v: &Value, k: &str| v.get(k).and_then(Value::as_str).unwrap_or("").to_string();
    fn panes(v: &Value, out: &mut Vec<(String, String, String)>) {
        if let Some(t) = v.pointer("/content/terminal").and_then(Value::as_str) {
            let g = |k: &str| v.get(k).and_then(Value::as_str).unwrap_or("").to_string();
            out.push((t.to_string(), g("id"), g("name")));
        }
        for c in v.get("children").and_then(Value::as_array).into_iter().flatten() {
            panes(c, out);
        }
    }
    let mut spaces = vec![];
    let mut places = vec![];
    for sp in doc.get("spaces").and_then(Value::as_array).into_iter().flatten() {
        let folder = s(sp, "folder");
        let base = Path::new(&folder).file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default();
        let name = Some(s(sp, "name")).filter(|n| !n.is_empty()).unwrap_or(base);
        let space = Space { id: s(sp, "id"), name, folder, remote: sp.get("machine").is_some_and(|m| m.as_str().is_some_and(|m| !m.is_empty())) };
        for tab in sp.get("tabs").and_then(Value::as_array).into_iter().flatten() {
            let mut found = vec![];
            panes(tab.get("root").unwrap_or(&Value::Null), &mut found);
            for (address, pane, pane_name) in found.iter().cloned() {
                places.push(Place {
                    address,
                    pane,
                    pane_name,
                    tab: s(tab, "id"),
                    tab_name: s(tab, "name"),
                    space: space.id.clone(),
                    space_name: space.name.clone(),
                    in_tab: found.len(),
                });
            }
        }
        spaces.push(space);
    }
    (spaces, places)
}

/// The name a place goes by: the tab's, or in a split tab the pane's own when it has one.
fn place_name(p: &Place) -> String {
    let tab = normalize_tab_name(&p.tab_name);
    let own = normalize_tab_name(&p.pane_name);
    match (p.in_tab > 1, own.is_empty(), tab.is_empty()) {
        (true, false, _) => own,
        (true, true, false) => format!("{tab} [{}]", p.address),
        (false, _, false) => tab,
        _ => p.address.clone(),
    }
}

/// The space whose folder sits deepest at or above `dir`.
fn space_for_dir(dir: &str, spaces: &[Space], platform: &str) -> Option<String> {
    let d = path_key(dir, platform);
    spaces
        .iter()
        .filter(|s| !s.remote && !s.folder.is_empty())
        .filter_map(|s| {
            let f = path_key(&s.folder, platform);
            let under = if f.ends_with('/') { f.clone() } else { format!("{f}/") };
            (d == f || d.starts_with(&under)).then_some((f.len(), &s.id))
        })
        .max_by_key(|(n, _)| *n)
        .map(|(_, id)| id.clone())
}

/// The paint herdr-core sends a new viewer, as screen rows with their dim ranges: what `herdr pane read --format ansi`
/// gives for Herdr TUI, but as one stream that draws the screen. Follows the cursor over it: rows end at a newline or
/// wrap at `cols`; attributes carry over from row to row.
fn rows_from_paint(paint: &str, cols: usize) -> Vec<ScreenRow> {
    // One cell: what was drawn, and the attribute state it was drawn in.
    type Cell = (char, bool, bool);
    let blank: Cell = (' ', false, false);
    let mut grid: Vec<Vec<Cell>> = vec![vec![]];
    let (mut r, mut c) = (0usize, 0usize);
    let (mut dim, mut inv) = (false, false);
    let chars: Vec<char> = paint.chars().collect();
    let mut i = 0;
    let row_at = |grid: &mut Vec<Vec<Cell>>, r: usize| {
        while grid.len() <= r {
            grid.push(vec![]);
        }
    };
    while i < chars.len() {
        let ch = chars[i];
        i += 1;
        match ch {
            '\x1b' => match chars.get(i) {
                Some('[') => {
                    let start = i + 1;
                    let mut j = start;
                    while j < chars.len() && !('@'..='~').contains(&chars[j]) {
                        j += 1;
                    }
                    let raw: String = chars[start..j.min(chars.len())].iter().collect();
                    let end = chars.get(j).copied().unwrap_or(' ');
                    i = j + 1;
                    let n = |k: usize, or: usize| raw.split(';').nth(k).and_then(|v| v.parse::<usize>().ok()).filter(|v| *v > 0).unwrap_or(or);
                    match end {
                        'H' | 'f' => (r, c) = (n(0, 1) - 1, n(1, 1) - 1),
                        'A' => r = r.saturating_sub(n(0, 1)),
                        'B' => r += n(0, 1),
                        'C' => c += n(0, 1),
                        'D' => c = c.saturating_sub(n(0, 1)),
                        'G' => c = n(0, 1) - 1,
                        'd' => r = n(0, 1) - 1,
                        'J' if raw == "2" => grid = vec![vec![]],
                        'K' if raw.is_empty() || raw == "0" => {
                            row_at(&mut grid, r);
                            grid[r].truncate(c);
                        }
                        'm' => {
                            let p: Vec<&str> = raw.split(';').collect();
                            let mut k = 0;
                            while k < p.len() {
                                match p[k] {
                                    "" | "0" => (dim, inv) = (false, false),
                                    "2" => dim = true,
                                    "22" => dim = false,
                                    "7" => inv = true,
                                    "27" => inv = false,
                                    "38" | "48" | "58" => k += match p.get(k + 1) {
                                        Some(&"5") => 2,
                                        Some(&"2") => 4,
                                        _ => 0,
                                    },
                                    _ => {}
                                }
                                k += 1;
                            }
                        }
                        _ => {}
                    }
                }
                Some(']') | Some('P') | Some('_') | Some('^') => {
                    while i < chars.len() && chars[i] != '\x07' && !(chars[i] == '\x1b' && chars.get(i + 1) == Some(&'\\')) {
                        i += 1;
                    }
                    i += if chars.get(i) == Some(&'\x07') { 1 } else { 2 };
                }
                // A charset choice carries one more byte.
                Some('(') | Some(')') => i += 2,
                _ => i += 1,
            },
            '\r' => c = 0,
            '\n' => r += 1,
            '\x08' => c = c.saturating_sub(1),
            _ if ch < ' ' => {}
            _ => {
                if c >= cols.max(1) {
                    (r, c) = (r + 1, 0);
                }
                row_at(&mut grid, r);
                while grid[r].len() <= c {
                    grid[r].push(blank);
                }
                grid[r][c] = (ch, dim, inv);
                c += 1;
            }
        }
    }
    // Back through the reader Herdr TUI's screens use, so the drawn cursor is judged by the same rule.
    grid.iter()
        .map(|row| {
            let mut s = String::new();
            let mut was = (false, false);
            for &(ch, d, v) in row {
                if (d, v) != was {
                    s.push_str("\x1b[0m");
                    s.push_str(if d { "\x1b[2m" } else { "" });
                    s.push_str(if v { "\x1b[7m" } else { "" });
                    was = (d, v);
                }
                s.push(ch);
            }
            row_from_ansi(&s)
        })
        .collect()
}

/// `terminal.send`'s answer as a delivery.
fn delivery_from_send(r: &Value) -> PromptDelivery {
    let started = r.get("started").and_then(Value::as_bool);
    PromptDelivery {
        accepted: true,
        submitted: started != Some(false),
        observed: started.is_some(),
        detail: match started {
            Some(true) => "Herdr: turn started".into(),
            Some(false) => "Herdr: no turn started".into(),
            None => "Herdr: sent; the program doesn't report its status".into(),
        },
    }
}

// ---- the adapter ----

#[derive(Default, Clone)]
struct Snapshot {
    spaces: Vec<Space>,
    /// Shown terminals that are alive on this computer, in the app's order.
    tabs: Vec<(Place, Term)>,
}

#[derive(Default)]
pub struct HerdrAppAdapter {
    last: Mutex<Option<Snapshot>>,
    self_id: Mutex<Option<String>>,
}

impl HerdrAppAdapter {
    pub fn new() -> HerdrAppAdapter {
        HerdrAppAdapter::default()
    }

    fn snapshot(&self) -> Result<Snapshot> {
        let mut core = Core::open()?;
        let list = core.call("terminal.list", json!({}))?;
        let terms: Vec<Term> = list
            .get("terminals")
            .and_then(Value::as_array)
            .ok_or_else(|| anyhow!("Reading Herdr terminals: the answer has no `terminals` list"))?
            .iter()
            .filter_map(term_of)
            .collect();
        let doc = core.call("doc.get", json!({ "name": "herdr-app" }))?;
        let (spaces, places) = read_layout(doc.get("value").unwrap_or(&Value::Null));
        let tabs = places
            .into_iter()
            .filter_map(|p| terms.iter().find(|t| t.address == p.address).map(|t| (p, t.clone())))
            .filter(|(_, t)| t.pid.is_none_or(pid_alive))
            .collect();
        let s = Snapshot { spaces, tabs };
        *self.last.lock().unwrap_or_else(|e| e.into_inner()) = Some(s.clone());
        Ok(s)
    }

    /// From the last read when it is there, else a fresh one: a tab moves within the app without its id changing.
    fn find(&self, block_id: &str) -> Result<Option<(Place, Term)>> {
        let hit = |s: &Snapshot| s.tabs.iter().find(|(_, t)| t.id == block_id || t.address == block_id).cloned();
        if let Some(f) = self.last.lock().unwrap_or_else(|e| e.into_inner()).as_ref().and_then(hit) {
            return Ok(Some(f));
        }
        Ok(hit(&self.snapshot()?))
    }

    fn blocks_of(s: &Snapshot) -> Vec<Block> {
        s.tabs
            .iter()
            .map(|(p, t)| {
                let mut meta = HashMap::from([("herdr:paneId".to_string(), p.pane.clone()), ("herdr:tabId".to_string(), p.tab.clone())]);
                if !t.cwd.is_empty() {
                    meta.insert("cmd:cwd".into(), t.cwd.clone());
                }
                Block { blockid: t.id.clone(), tabid: t.id.clone(), view: "term".into(), meta: Some(meta), pid: t.pid, shell_pid: t.pid, runs_here: None, color: None }
            })
            .collect()
    }

    fn read(&self, block_id: &str, lines: usize) -> Result<String> {
        let r = Core::open()?.call("terminal.read", json!({ "terminal": address_of(block_id), "lines": lines }))?;
        Ok(r.get("text").and_then(Value::as_str).unwrap_or("").to_string())
    }

    /// The screen with its attributes, from the paint a new viewer gets.
    fn paint(&self, block_id: &str) -> Result<Vec<ScreenRow>> {
        let mut core = Core::open()?;
        let mut early = vec![];
        let (ch, cols) = core.attach(address_of(block_id), true, &mut early)?;
        let mut paint = Vec::new();
        for f in early {
            if f.channel == ch && f.kind == DATA {
                paint.extend(f.payload);
            }
        }
        // The paint is one frame, or a few in a row. The program may go on drawing: stop at the first gap.
        let deadline = Instant::now() + Duration::from_secs(5);
        while Instant::now() < deadline {
            let wait = Duration::from_millis(if paint.is_empty() { 5000 } else { 60 });
            match core.frames.recv_timeout(wait) {
                Ok(f) if f.channel == ch && f.kind == DATA => paint.extend(f.payload),
                Ok(f) if f.channel == ch && f.kind == CLOSE => break,
                Ok(_) => {}
                Err(_) => break,
            }
        }
        if paint.is_empty() {
            bail!("herdr-core sent no screen for {}", address_of(block_id));
        }
        Ok(rows_from_paint(&String::from_utf8_lossy(&paint), cols))
    }

    /// The space a new tab goes into: the named one, else the one cctabs runs in, else one whose folder holds `dir`.
    /// `Err(name)`: none, make one called that.
    fn space_for(&self, dir: &str, wanted: Option<&str>, s: &Snapshot) -> std::result::Result<String, String> {
        if let Some(w) = wanted.filter(|w| !w.is_empty()) {
            return s.spaces.iter().find(|x| !x.remote && (x.id == w || x.name.eq_ignore_ascii_case(w))).map(|x| x.id.clone()).ok_or_else(|| w.to_string());
        }
        if let Some(own) = self.current_workspace_id().ok().filter(|w| !w.is_empty()) {
            return Ok(own);
        }
        space_for_dir(dir, &s.spaces, platform_name())
            .ok_or_else(|| Path::new(dir).file_name().map(|n| n.to_string_lossy().into_owned()).filter(|n| !n.is_empty()).unwrap_or_else(|| dir.to_string()))
    }
}

impl TerminalAdapter for HerdrAppAdapter {
    fn implements(&self, m: AdapterMethod) -> bool {
        // No tab colours in the app, and no second look at a draft: the screen shows dimming.
        !matches!(m, AdapterMethod::SetTabColor | AdapterMethod::ConfirmDraft)
    }

    fn close_socket(&self) {}

    fn blocks_list(&self) -> Result<Vec<Block>> {
        Ok(Self::blocks_of(&self.snapshot()?))
    }

    fn get_all_data(&self) -> Result<AllData> {
        let s = self.snapshot()?;
        let blocks = Self::blocks_of(&s);
        let tab_order: Vec<String> = blocks.iter().map(|b| b.tabid.clone()).collect();
        let tabs_by_id = blocks.iter().map(|b| (b.tabid.clone(), vec![b.clone()])).collect();
        let tab_names = s.tabs.iter().map(|(p, t)| (t.id.clone(), place_name(p))).collect();
        let mut by_space: Vec<WorkspaceData> = vec![];
        for (p, t) in &s.tabs {
            match by_space.iter_mut().find(|w| w.oid == p.space) {
                Some(w) => w.tabids.push(t.id.clone()),
                None => by_space.push(WorkspaceData { oid: p.space.clone(), name: p.space_name.clone(), tabids: vec![t.id.clone()] }),
            }
        }
        let workspaces = by_space.into_iter().map(|w| Workspace { windowid: w.oid.clone(), workspacedata: w }).collect();
        Ok(AllData { blocks, tabs_by_id, tab_order, workspaces, tab_names })
    }

    fn scrollback(&self, block_id: &str, last_n: usize) -> String {
        // Reading history of a full-screen program makes hc scroll it. The screen is enough for most of what cctabs
        // asks, so history is asked for only beyond it.
        let text = self.read(block_id, 0).unwrap_or_default();
        let count = |t: &str| t.trim_end().lines().count();
        let text = if last_n == 0 || last_n > count(&text).max(60) { self.read(block_id, if last_n == 0 { 10_000 } else { last_n }).unwrap_or(text) } else { text };
        let rows: Vec<&str> = text.trim_end().lines().collect();
        let from = if last_n == 0 { 0 } else { rows.len().saturating_sub(last_n) };
        rows[from..].join("\n")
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
        let buffer = classify_terminal_buffer(&self.read(block_id, 0).unwrap_or_default());
        if matches!(buffer, SessionStatus::Terminal | SessionStatus::Unreadable | SessionStatus::Suspended) {
            return Ok(buffer);
        }
        // Claude Code reports its own status to hc.
        let native = self.snapshot().ok().and_then(|s| s.tabs.into_iter().find(|(_, t)| t.id == block_id)).and_then(|(_, t)| t.status);
        Ok(status_from_agent_status(native.as_deref()).unwrap_or(buffer))
    }

    fn delete_block(&self, block_id: &str) -> Result<()> {
        let Some((p, t)) = self.find(block_id)? else { return Ok(()) };
        let closed = if p.in_tab > 1 {
            app_do("Closing a Herdr pane", "pane.close", json!({ "pane": p.pane }))
        } else {
            app_do("Closing a Herdr tab", "tab.close", json!({ "id": p.tab, "confirmed": true }))
        };
        if closed.is_ok() {
            return Ok(());
        }
        // No window open: end the program itself; the app drops the tab.
        match Core::open()?.call("terminal.kill", json!({ "terminal": t.address })) {
            Ok(_) => Ok(()),
            Err(e) if core_code(&e) == "not_found" => Ok(()),
            Err(e) => Err(e),
        }
    }

    fn new_tab(&self, _focus_window_id: Option<&str>) -> Result<bool> {
        app_do("Opening a Herdr tab", "tab.new", json!({}))?;
        Ok(true)
    }

    fn wait_for_new_block(&self, before_ids: &HashSet<String>, timeout_ms: u64) -> Result<Option<NewBlock>> {
        let deadline = Instant::now() + Duration::from_millis(timeout_ms);
        while Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(250));
            if let Some(b) = self.blocks_list()?.into_iter().find(|b| !before_ids.contains(&b.blockid)) {
                return Ok(Some(NewBlock { block_id: b.blockid, tab_id: b.tabid }));
            }
        }
        Ok(None)
    }

    fn rename_tab(&self, tab_id: &str, name: &str) -> Result<()> {
        let (p, _) = self.find(tab_id)?.ok_or_else(|| anyhow!("Renaming a Herdr tab: no tab has terminal {}", address_of(tab_id)))?;
        if p.in_tab > 1 {
            app_do("Renaming a Herdr pane", "pane.rename", json!({ "pane": p.pane, "name": name }))?;
        } else {
            app_do("Renaming a Herdr tab", "tab.rename", json!({ "id": p.tab, "name": name }))?;
        }
        *self.last.lock().unwrap_or_else(|e| e.into_inner()) = None;
        Ok(())
    }

    fn send_input(&self, block_id: &str, text: &str) -> Result<Value> {
        // Verbatim to the program, as keys typed in the window are: control bytes and `\r` pass through.
        let mut core = Core::open()?;
        let mut other = vec![];
        let (ch, _) = core.attach(address_of(block_id), false, &mut other)?;
        for part in text.as_bytes().chunks(32 * 1024) {
            core.stdin.write_all(&encode(ch, DATA, part))?;
        }
        core.stdin.flush()?;
        // One connection is handled in order: an answer to this means the typing before it was taken.
        core.call_with("terminal.get", json!({ "terminal": address_of(block_id) }), &mut other)?;
        core.stdin.write_all(&encode(ch, CLOSE, b""))?;
        core.stdin.flush()?;
        core.call_with("terminal.get", json!({ "terminal": address_of(block_id) }), &mut other)?;
        Ok(Value::Null)
    }

    fn open_tab_direct(&self, opts: &OpenTabOpts) -> Option<Result<NewBlock>> {
        Some((|| {
            let cwd = real_or(&opts.cwd);
            let s = self.snapshot()?;
            let argv: Vec<&str> = std::iter::once(opts.command.as_str()).chain(opts.args.iter().map(String::as_str)).collect();
            let r = match self.space_for(&cwd, opts.workspace.as_deref(), &s) {
                Ok(space) => app_do(
                    "Opening a Herdr tab",
                    "tab.new",
                    json!({ "space": space, "name": opts.title, "folder": cwd, "argv": argv, "focus": !opts.background }),
                )?,
                Err(name) => app_do(
                    "Opening a Herdr space",
                    "space.new",
                    json!({ "name": name, "tab": opts.title, "folder": cwd, "argv": argv, "focus": !opts.background }),
                )?,
            };
            let address = r.get("terminal").and_then(Value::as_str).ok_or_else(|| anyhow!("Opening a Herdr tab: the app returned no terminal"))?;
            let rec = Core::open()?.call("terminal.get", json!({ "terminal": address }))?;
            let id = id_of(address, rec.get("created_ms").and_then(Value::as_u64).unwrap_or(0));
            Ok(NewBlock { block_id: id.clone(), tab_id: id })
        })())
    }

    fn reorder_tabs(&self, order: &[String]) -> Option<Result<()>> {
        Some((|| {
            let s = self.snapshot()?;
            for space in &s.spaces {
                // Whole tabs, in the order asked for; the rest keep theirs, after.
                let mut now: Vec<&str> = vec![];
                for (p, _) in s.tabs.iter().filter(|(p, _)| p.space == space.id) {
                    if !now.contains(&p.tab.as_str()) {
                        now.push(&p.tab);
                    }
                }
                let mut want: Vec<&str> = vec![];
                for id in order {
                    if let Some((p, _)) = s.tabs.iter().find(|(p, t)| &t.id == id && p.space == space.id) {
                        if !want.contains(&p.tab.as_str()) {
                            want.push(&p.tab);
                        }
                    }
                }
                want.extend(now.iter().copied().filter(|t| !want.contains(t)).collect::<Vec<_>>());
                for (i, tab) in want.iter().enumerate() {
                    if now[i] == *tab {
                        continue;
                    }
                    app_do("Ordering Herdr tabs", "tab.move", json!({ "id": tab, "index": i + 1 }))?;
                    let from = now.iter().position(|t| t == tab).unwrap_or(i);
                    let t = now.remove(from);
                    now.insert(i, t);
                }
            }
            Ok(())
        })())
    }

    fn backend_capabilities(&self) -> Option<Vec<String>> {
        Some(["stable-pid", "screen", "spawn-waits-for-pty", "tab-focus", "native-prompt", CAP_RESUME_REPORT].map(String::from).to_vec())
    }

    fn screen_text(&self, block_id: &str) -> Option<Option<String>> {
        Some(self.read(block_id, 0).ok())
    }

    fn input_draft(&self, block_id: &str) -> Option<DraftState> {
        Some(match self.paint(block_id) {
            Ok(rows) => read_input_draft(&rows),
            Err(e) => DraftState::Unknown { why: format!("could not read the screen: {e}") },
        })
    }

    fn submit_prompt(&self, block_id: &str, text: &str, _wait_sec: Option<u64>) -> Option<Result<Option<PromptDelivery>>> {
        Some((|| {
            // Only for a program that tells hc its status, as Claude Code does; anything else is typed the ordinary way.
            let mut core = Core::open()?;
            let t = core.call("terminal.get", json!({ "terminal": address_of(block_id) }))?;
            if t.get("status").and_then(Value::as_str).is_none() {
                return Ok(None);
            }
            match core.call("terminal.send", json!({ "terminal": address_of(block_id), "text": text })) {
                Ok(r) => Ok(Some(delivery_from_send(&r))),
                Err(e) if core_code(&e).is_empty() => Err(e),
                Err(e) => Ok(Some(PromptDelivery { accepted: false, submitted: false, observed: true, detail: format!("Herdr: {} ({e})", core_code(&e)) })),
            }
        })())
    }

    fn resolve_tab(&self, query: &str, tab_ids: &[String], tab_names: &HashMap<String, String>, exact: bool) -> Result<Vec<String>> {
        if query == "." || query == "self" {
            let me = self.current_tab_id()?;
            return Ok(if me.is_empty() { vec![] } else { vec![me] });
        }
        // `t7` as the app and hc write it, or the whole id.
        let by_id: Vec<String> = tab_ids.iter().filter(|t| *t == query || address_of(t) == query).cloned().collect();
        let by_name = match_tabs_by_name(query, tab_ids, tab_names, exact);
        Ok(if by_id.is_empty() { by_name } else { by_id })
    }

    fn resolve_block(&self, query: &str, blocks: &[Block]) -> Vec<Block> {
        blocks.iter().filter(|b| b.blockid == query || address_of(&b.blockid) == query || (query.contains('-') && b.blockid.starts_with(query))).cloned().collect()
    }

    fn resolve_workspace(&self, workspaces: &[Workspace], query: &str) -> Vec<WorkspaceMatch> {
        let q = query.to_lowercase();
        workspaces
            .iter()
            .filter(|w| w.workspacedata.oid == query || w.workspacedata.name.to_lowercase() == q)
            .map(|w| WorkspaceMatch { data: w.workspacedata.clone(), window_id: w.windowid.clone() })
            .collect()
    }

    /// The terminal cctabs runs in: by pid first, then HC_TERMINAL_ID, which hc exports into every terminal. Both only
    /// among this core's own tabs, since the variable leaks into programs started from one.
    fn current_tab_id(&self) -> Result<String> {
        if let Some(s) = self.self_id.lock().unwrap_or_else(|e| e.into_inner()).clone() {
            return Ok(s);
        }
        let ancestors: HashSet<u32> = walk_ancestor_pids(std::process::id(), 32).into_iter().collect();
        let blocks = self.blocks_list()?;
        let mine = blocks.iter().find(|b| b.shell_pid.is_some_and(|p| ancestors.contains(&p))).map(|b| b.blockid.clone());
        // Windows has no reliable walk through a console's processes.
        let by_env = || env_set("HC_TERMINAL_ID").filter(|_| cfg!(windows)).and_then(|a| blocks.iter().find(|b| address_of(&b.blockid) == a).map(|b| b.blockid.clone()));
        let me = mine.or_else(by_env).unwrap_or_default();
        *self.self_id.lock().unwrap_or_else(|e| e.into_inner()) = Some(me.clone());
        Ok(me)
    }

    fn current_block_id(&self) -> Result<String> {
        self.current_tab_id()
    }

    fn current_workspace_id(&self) -> Result<String> {
        let me = self.current_tab_id()?;
        if me.is_empty() {
            return Ok(String::new());
        }
        Ok(self.find(&me)?.map(|(p, _)| p.space).unwrap_or_default())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn layout() -> Value {
        json!({ "spaces": [
            { "id": "sp1", "name": "shop", "folder": "/w/shop", "tabs": [
                { "id": "tb1", "name": "api", "root": { "type": "row", "children": [{ "id": "p1", "type": "block", "content": { "terminal": "t1" } }] } },
                { "id": "tb2", "name": "web", "root": { "type": "row", "children": [
                    { "id": "p2", "content": { "terminal": "t2" }, "name": "tests" },
                    { "type": "column", "children": [{ "id": "p3", "content": { "terminal": "t10" } }] } ] } },
                { "id": "tb3", "root": { "children": [{ "id": "p4", "content": { "terminal": "t4" } }] } },
                { "id": "tb4", "name": "board", "root": { "children": [{ "id": "p5", "content": { "mod": "files" } }] } }
            ] },
            { "id": "sp2", "folder": "/w/docs", "machine": "vps", "tabs": [] },
            { "id": "sp3", "folder": "/w", "tabs": [] }
        ] })
    }

    #[test]
    fn reads_names_and_order_from_the_layout() {
        let (spaces, places) = read_layout(&layout());
        let names: Vec<(String, String)> = places.iter().map(|p| (p.address.clone(), place_name(p))).collect();
        let s = |a: &str, b: &str| (a.to_string(), b.to_string());
        // A split tab's panes: their own name, else the tab's with the address. An unnamed tab goes by its address.
        assert_eq!(names, [s("t1", "api"), s("t2", "tests"), s("t10", "web [t10]"), s("t4", "t4")]);
        assert_eq!(spaces.iter().map(|s| (s.name.as_str(), s.remote)).collect::<Vec<_>>(), [("shop", false), ("docs", true), ("w", false)]);
        assert_eq!(read_layout(&Value::Null), (vec![], vec![]));
    }

    #[test]
    fn a_new_tab_goes_to_the_deepest_space_on_this_computer() {
        let (spaces, _) = read_layout(&layout());
        assert_eq!(space_for_dir("/w/shop/api", &spaces, "linux").as_deref(), Some("sp1"));
        assert_eq!(space_for_dir("/w/docs/a", &spaces, "linux").as_deref(), Some("sp3"), "docs is on another machine");
        assert_eq!(space_for_dir("/w/shopping", &spaces, "linux").as_deref(), Some("sp3"));
        assert_eq!(space_for_dir("/x", &spaces, "linux"), None);
    }

    #[test]
    fn ids_keep_their_address_and_tell_two_cores_apart() {
        let id = id_of("t7", 1798017840851);
        assert_eq!(address_of(&id), "t7");
        assert_ne!(id, id_of("t7", 1798017840852));
        let a = HerdrAppAdapter::new();
        let ids = vec![id_of("t1", 5), id_of("t10", 6)];
        let names = HashMap::from([(ids[0].clone(), "api".to_string()), (ids[1].clone(), "web".to_string())]);
        assert_eq!(a.resolve_tab("t1", &ids, &names, false).unwrap(), [ids[0].clone()]);
        assert_eq!(a.resolve_tab("web", &ids, &names, false).unwrap(), [ids[1].clone()]);
        let b = |id: &str| Block { blockid: id.into(), tabid: id.into(), view: "term".into(), ..Default::default() };
        assert_eq!(a.resolve_block("t1", &[b(&ids[0]), b(&ids[1])]).len(), 1);
    }

    #[test]
    fn finished_terminals_are_not_tabs() {
        let live = json!({ "address": "t1", "state": "live", "pid": 42, "created_ms": 7, "cwd": "/w", "foreground": { "cwd": "/w/shop" }, "status": "idle" });
        let t = term_of(&live).unwrap();
        assert_eq!((t.pid, t.cwd.as_str(), t.status.as_deref()), (Some(42), "/w/shop", Some("idle")));
        assert_eq!(term_of(&json!({ "address": "t1", "state": "finished" })), None);
    }

    #[test]
    fn frames_round_trip() {
        let f = read_frame(&mut encode(3, CLOSE, b"xy").as_slice()).unwrap();
        assert_eq!((f.channel, f.kind, f.payload.as_slice()), (3, CLOSE, b"xy".as_slice()));
        assert!(read_frame(&mut [0u8; 4].as_slice()).is_err());
    }

    #[test]
    fn a_paint_becomes_rows() {
        // Reset, clear, two rows, the cursor put back at the end; a row as wide as the screen wraps without a newline.
        let rows = rows_from_paint("\x18\x1b[!p\x1b[?2004l\x1b[H\x1b[2J\x1b[3g\x1b[9G\x1bH\x1b[Hab\r\n\x1b[1mcdef\x1b[0mgh\r\n\x1b[2;3H", 4);
        let text: Vec<&str> = rows.iter().map(|r| r.text.as_str()).collect();
        assert_eq!(text, ["ab", "cdef", "gh"]);
    }

    #[test]
    fn a_paint_tells_a_dim_suggestion_from_typed_text() {
        let line = "─".repeat(30);
        let screen = |typed: &str| format!("\x1b[H\x1b[2J{line}\r\n❯ {typed}\r\n{line}\r\n  ? for shortcuts\x1b[2;3H");
        let state = |typed: &str| read_input_draft(&rows_from_paint(&screen(typed), 80));
        assert_eq!(state("half a thought").state(), "draft");
        assert_ne!(state("\x1b[7mT\x1b[0m\x1b[2mry \"fix lint errors\"\x1b[0m").state(), "draft");
    }

    #[test]
    fn a_send_reports_whether_the_turn_started() {
        assert!(delivery_from_send(&json!({ "started": true })).submitted);
        let no = delivery_from_send(&json!({ "started": false }));
        assert!(no.accepted && no.observed && !no.submitted);
        assert!(!delivery_from_send(&json!({ "started": null })).observed);
    }
}
