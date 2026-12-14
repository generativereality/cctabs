//! Port of `src/core/harness-transcript.ts`.
//!
//! `cctabs transcript` for tabs running another harness (`cctabs new --engine`): find which harness the tab's shell is
//! running, then read what it has said from that harness's own session store.
//!
//! ```text
//!   pi        one JSONL file per session under `<agent dir>/sessions/--<cwd>--/`,
//!             agent dir `$PI_CODING_AGENT_DIR` or `~/.pi/agent`, the cwd encoded
//!             as pi's session-manager does (leading separator dropped, `/ \ :`
//!             to `-`). Line 1 is the session header (`cwd`, `id`); a
//!             `session_info` line carries the `--name` cctabs launched it with.
//!             Assistant turns are `type: message`, `message.role: assistant`.
//!   opencode  sessions live in its SQLite store; read through the tab's own
//!             opencode binary: `opencode session list --format json` (each
//!             with `directory`), then `opencode export <id>` on 1.x or
//!             `opencode session export <id>` on 2.x. 1.x and 2.x share the
//!             binary name, and 1.x cannot see 2.x's sessions, so the binary
//!             is the one the tab's process runs, not the first on PATH.
//!
//!   omp       oh-my-pi writes pi's JSONL format (a `session` line with `cwd` and
//!             `id`, then `message` lines) under `<sessions root>/<folder>/`, the
//!             root `--session-dir` from its argv, else `$PI_CODING_AGENT_DIR/sessions`
//!             or `~/.omp/agent/sessions`. The folder is named from the cwd
//!             relative to the temp folder (`-tmp-a-b`), else to home (`-a-b`),
//!             else the whole path (`--a-b--`) (src/session/session-paths.ts,
//!             18.18.0). It records no tab name, so the session is the file the
//!             tab's process holds open (lsof), else the one on `--resume`, else
//!             the newest whose `cwd` is the tab's folder. The open file comes
//!             first because omp forks a resumed session into a new file when
//!             another omp still has it open.
//! ```
//!
//! Hermes and Grok Build are not read yet: they say so instead of guessing.
//!
//! Where the TS returned `HarnessTranscript | string`, these return `Result<HarnessTranscript, String>`. A failed
//! `opencode` run is described the way Node's `execFileSync` error message starts (`Command failed: …`,
//! `spawnSync opencode ENOENT`); a JSON parse failure carries serde's wording, not V8's.

use std::collections::HashSet;
use std::fs;
use std::io::Read;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::LazyLock;
use std::time::{Duration, Instant};

use regex::Regex;
use serde::Serialize;
use serde_json::Value;

use crate::core::claude_procs::{descendants_of, ProcRow};
use crate::core::config::home_dir;
use crate::core::config_dirs::resolve_path;
use crate::core::session::{mtime_ms, pjoin};
use crate::core::transcript::AssistantTurn;
use crate::core::harness::{harness_of_command, Harness};

/// A harness found under a tab's shell, and its process.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HarnessProc {
    pub harness: Harness,
    pub proc: ProcRow,
}

/// The harness running under a tab's shell, nearest first. Pure.
pub fn harness_in_shell(shell_pid: Option<u32>, rows: &[ProcRow]) -> Option<HarnessProc> {
    let shell_pid = shell_pid.filter(|p| *p != 0)?;
    descendants_of(shell_pid, rows).into_iter().find_map(|proc| harness_of_command(&proc.command).map(|harness| HarnessProc { harness, proc }))
}

/// How the session was chosen, so a guess is never shown as a certainty.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "kebab-case")]
pub enum MatchedBy {
    Name,
    SessionArg,
    OpenFile,
    NewestInDir,
}

impl MatchedBy {
    pub fn as_str(&self) -> &'static str {
        match self {
            MatchedBy::Name => "name",
            MatchedBy::SessionArg => "session-arg",
            MatchedBy::OpenFile => "open-file",
            MatchedBy::NewestInDir => "newest-in-dir",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct HarnessTranscript {
    pub engine: Harness,
    pub session_id: String,
    /// Where it was read from: a file, or the harness command that printed it.
    pub source: String,
    pub matched_by: MatchedBy,
    pub turns: Vec<AssistantTurn>,
}

// ── shared ──────────────────────────────────────────────────────────────────

/// `join(homedir(), dir.slice(1))` for a `~`-prefixed dir, else the dir.
fn expand_home(dir: &str) -> String {
    match dir.strip_prefix('~') {
        Some(rest) => {
            let rest = rest.trim_start_matches(['/', '\\']);
            let home = home_dir();
            if rest.is_empty() {
                home.to_string_lossy().to_string()
            } else {
                resolve_path(&home.join(rest).to_string_lossy())
            }
        }
        None => dir.to_string(),
    }
}

fn agent_dir_env() -> Option<String> {
    std::env::var("PI_CODING_AGENT_DIR").ok().filter(|s| !s.is_empty())
}

fn realpath(p: &str) -> Option<String> {
    fs::canonicalize(p).ok().map(|r| {
        let s = r.to_string_lossy().to_string();
        // Node's realpathSync gives a plain drive path on Windows, not the `\\?\` form canonicalize returns.
        s.strip_prefix(r"\\?\").map(str::to_string).unwrap_or(s)
    })
}

/// `[resolve(cwd), realpath(cwd)]`, without duplicates.
fn cwds_of(cwd: &str) -> Vec<String> {
    let mut cwds = vec![resolve_path(cwd)];
    if let Some(real) = realpath(cwd) {
        if !cwds.contains(&real) {
            cwds.push(real);
        }
    }
    cwds
}

/// The `.jsonl` files in a folder with their modification times. A folder that is missing is empty.
fn jsonl_files(dir: &str, out: &mut Vec<(String, f64)>) {
    let Ok(entries) = fs::read_dir(dir) else { return };
    for e in entries.flatten() {
        let name = e.file_name().to_string_lossy().to_string();
        if !name.ends_with(".jsonl") {
            continue;
        }
        let file = pjoin(dir, &name);
        if let Ok(meta) = fs::metadata(&file) {
            out.push((file, mtime_ms(&meta)));
        }
    }
}

/// Newest first, each with its text.
fn read_newest_first(mut files: Vec<(String, f64)>) -> Vec<(String, String)> {
    files.sort_by(|a, b| b.1.partial_cmp(&a.1).unwrap_or(std::cmp::Ordering::Equal));
    files
        .into_iter()
        .filter_map(|(file, _)| fs::read(&file).ok().map(|b| (file, String::from_utf8_lossy(&b).to_string())))
        .collect()
}

// ── pi ───────────────────────────────────────────────────────────────────────

pub fn pi_agent_dir() -> String {
    match agent_dir_env() {
        Some(dir) => expand_home(&dir),
        None => home_dir().join(".pi").join("agent").to_string_lossy().to_string(),
    }
}

static LEADING_SEP: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"^[/\\]").unwrap());
static SEPS: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"[/\\:]").unwrap());

/// pi's folder name for a cwd. Pure.
pub fn pi_session_dir_name(cwd: &str) -> String {
    format!("--{}--", SEPS.replace_all(&LEADING_SEP.replace(cwd, ""), "-"))
}

/// The assistant's text turns in a pi session file. Pure.
pub fn parse_pi_turns(jsonl: &str) -> Vec<AssistantTurn> {
    let mut turns = Vec::new();
    for line in jsonl.split('\n') {
        if line.trim().is_empty() {
            continue;
        }
        let Ok(e) = serde_json::from_str::<Value>(line) else { continue };
        if e.get("type").and_then(Value::as_str) != Some("message") {
            continue;
        }
        let Some(msg) = e.get("message").filter(|m| m.get("role").and_then(Value::as_str) == Some("assistant")) else { continue };
        let text = match msg.get("content") {
            Some(Value::String(s)) => s.clone(),
            Some(Value::Array(parts)) => parts
                .iter()
                .filter(|p| p.get("type").and_then(Value::as_str) == Some("text"))
                .filter_map(|p| p.get("text").and_then(Value::as_str))
                .collect::<Vec<_>>()
                .join("\n"),
            _ => String::new(),
        };
        if !text.trim().is_empty() {
            turns.push(AssistantTurn { text, timestamp: e.get("timestamp").and_then(Value::as_str).map(str::to_string) });
        }
    }
    turns
}

/// A pi session's id and name.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct PiSessionMeta {
    pub id: Option<String>,
    pub name: Option<String>,
}

/// A pi session's id and the name it was given (the last `session_info` wins). Pure.
pub fn pi_session_meta(jsonl: &str) -> PiSessionMeta {
    let mut out = PiSessionMeta::default();
    for line in jsonl.split('\n') {
        if !line.contains("\"session") {
            continue;
        }
        // A torn last line while pi writes is skipped.
        let Ok(e) = serde_json::from_str::<Value>(line) else { continue };
        let ty = e.get("type").and_then(Value::as_str);
        if ty == Some("session") {
            if let Some(id) = e.get("id").and_then(Value::as_str) {
                out.id = Some(id.to_string());
            }
        }
        if ty == Some("session_info") {
            if let Some(name) = e.get("name").and_then(Value::as_str) {
                out.name = Some(name.to_string());
            }
        }
    }
    out
}

/// A pi tab's transcript: the session named after the tab, else the newest in its folder. `agent_dir` defaults to
/// [`pi_agent_dir`].
pub fn read_pi_transcript(cwd: &str, tab_name: &str, agent_dir: Option<&str>) -> Result<HarnessTranscript, String> {
    let agent_dir = agent_dir.map(str::to_string).unwrap_or_else(pi_agent_dir);
    let mut files = Vec::new();
    for c in cwds_of(cwd) {
        jsonl_files(&pjoin(&pjoin(&agent_dir, "sessions"), &pi_session_dir_name(&c)), &mut files);
    }
    let read = read_newest_first(files);
    if read.is_empty() {
        return Err(format!("No pi session for {cwd} under {}.", pjoin(&agent_dir, "sessions")));
    }
    let named = read.iter().find(|(_, text)| pi_session_meta(text).name.as_deref() == Some(tab_name));
    let (file, text) = named.unwrap_or(&read[0]);
    Ok(HarnessTranscript {
        engine: Harness::Pi,
        session_id: pi_session_meta(text).id.unwrap_or_else(|| file.clone()),
        source: file.clone(),
        matched_by: if named.is_some() { MatchedBy::Name } else { MatchedBy::NewestInDir },
        turns: parse_pi_turns(text),
    })
}

// ── oh-my-pi ─────────────────────────────────────────────────────────────────

pub fn omp_sessions_root() -> String {
    match agent_dir_env() {
        Some(dir) => pjoin(&expand_home(&dir), "sessions"),
        None => home_dir().join(".omp").join("agent").join("sessions").to_string_lossy().to_string(),
    }
}

static SESSION_DIR_ARG: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"(?:^|\s)--session-dir(?:=|\s+)(\S+)").unwrap());
static OMP_RESUME_ARG: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"(?:^|\s)(?:-r|--resume|--session)(?:=|\s+)([^\s-]\S*)").unwrap());

/// `--session-dir DIR` or `--session-dir=DIR` on an omp command line. Pure.
pub fn omp_session_dir_arg(command: &str) -> Option<String> {
    SESSION_DIR_ARG.captures(command).map(|m| m[1].to_string())
}

/// `--resume ID`, `-r ID` or `--session ID` on an omp command line. Pure.
pub fn omp_resume_arg(command: &str) -> Option<String> {
    OMP_RESUME_ARG.captures(command).map(|m| m[1].to_string())
}

/// Node's `path.relative(from, to)`: both resolved, `..` for each step up, then the rest of `to`. Case-insensitive on
/// Windows, and the absolute `to` when they share no root.
fn node_relative(from: &str, to: &str) -> String {
    let parts = |p: &str| -> Vec<String> {
        PathBuf::from(resolve_path(p)).components().map(|c| c.as_os_str().to_string_lossy().to_string()).collect()
    };
    let (f, t) = (parts(from), parts(to));
    let eq = |a: &String, b: &String| if cfg!(windows) { a.eq_ignore_ascii_case(b) } else { a == b };
    let common = f.iter().zip(&t).take_while(|(a, b)| eq(a, b)).count();
    // Only Windows paths on different drives share nothing.
    if common == 0 {
        return resolve_path(to);
    }
    let sep = std::path::MAIN_SEPARATOR_STR;
    let mut out: Vec<String> = vec!["..".to_string(); f.len() - common];
    out.extend(t[common..].iter().cloned());
    out.join(sep)
}

/// The folder names omp may file a cwd's sessions under, most likely first. Pure.
pub fn omp_session_dir_names(cwd: &str, home: &str, tmp: &str) -> Vec<String> {
    let within = |root: &str| -> Option<String> {
        let r = node_relative(root, cwd);
        (r.is_empty() || (!r.starts_with("..") && !Path::new(&r).is_absolute())).then_some(r)
    };
    let enc = |r: &str| SEPS.replace_all(r, "-").to_string();
    let mut names = Vec::new();
    if let Some(t) = within(tmp) {
        names.push(if t.is_empty() { "-tmp".to_string() } else { format!("-tmp-{}", enc(&t)) });
    }
    if let Some(h) = within(home) {
        names.push(if h.is_empty() { "-".to_string() } else { format!("-{}", enc(&h)) });
    }
    names.push(pi_session_dir_name(cwd));
    names
}

static DOTFILE: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"[/\\]\.[^/\\]*$").unwrap());

/// The session `.jsonl` files a process holds open, from `lsof -Fn` output. Pure.
pub fn omp_open_session_files(lsof_output: &str) -> Vec<String> {
    lsof_output
        .split('\n')
        .filter(|l| l.starts_with('n') && l.ends_with(".jsonl"))
        .map(|l| l[1..].to_string())
        .filter(|f| !DOTFILE.is_match(f))
        .collect()
}

/// Run a program, collecting stdout as text. `Err` carries what Node's `execFileSync` error message starts with; a
/// non-zero exit still returns its stdout alongside.
fn exec_file(bin: &str, args: &[&str], cwd: Option<&str>, timeout: Duration, windows_shell: bool) -> Result<String, (String, String)> {
    let mut cmd = if windows_shell && cfg!(windows) {
        // npm installs opencode as opencode.cmd on Windows, which needs a shell to run (Node: `shell: true`, which
        // joins the words with spaces, unquoted).
        let mut c = Command::new("cmd.exe");
        let line = std::iter::once(bin).chain(args.iter().copied()).collect::<Vec<_>>().join(" ");
        #[cfg(windows)]
        {
            use std::os::windows::process::CommandExt;
            c.raw_arg("/d /s /c").raw_arg(format!("\"{line}\""));
        }
        #[cfg(not(windows))]
        {
            c.args(["/d", "/s", "/c", &line]);
        }
        c
    } else {
        let mut c = Command::new(bin);
        c.args(args);
        c
    };
    if let Some(dir) = cwd {
        cmd.current_dir(dir);
    }
    cmd.stdin(Stdio::null()).stdout(Stdio::piped()).stderr(Stdio::null());
    let joined = std::iter::once(bin).chain(args.iter().copied()).collect::<Vec<_>>().join(" ");
    let mut child = match cmd.spawn() {
        Ok(c) => c,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Err((format!("spawnSync {bin} ENOENT"), String::new())),
        Err(e) => return Err((format!("spawnSync {bin} {e}"), String::new())),
    };
    let mut stdout = child.stdout.take().expect("piped stdout");
    let reader = std::thread::spawn(move || {
        let mut buf = Vec::new();
        let _ = stdout.read_to_end(&mut buf);
        buf
    });
    let deadline = Instant::now() + timeout;
    let status = loop {
        match child.try_wait() {
            Ok(Some(s)) => break Some(s),
            Ok(None) if Instant::now() < deadline => std::thread::sleep(Duration::from_millis(10)),
            _ => {
                let _ = child.kill();
                let _ = child.wait();
                break None;
            }
        }
    };
    let out = String::from_utf8_lossy(&reader.join().unwrap_or_default()).to_string();
    match status {
        Some(s) if s.success() => Ok(out),
        Some(_) => Err((format!("Command failed: {joined}"), out)),
        None => Err((format!("spawnSync {bin} ETIMEDOUT"), out)),
    }
}

/// The session file an omp process is writing, when lsof can tell (macOS, Linux).
pub fn omp_open_session_file(pid: Option<u32>) -> Option<String> {
    let pid = pid.filter(|p| *p != 0)?;
    if cfg!(windows) {
        return None;
    }
    let pid = pid.to_string();
    match exec_file("lsof", &["-a", "-p", &pid, "-Fn"], None, Duration::from_millis(5000), false) {
        Ok(out) => omp_open_session_files(&out).into_iter().next(),
        Err((_, out)) => (!out.is_empty()).then(|| omp_open_session_files(&out).into_iter().next()).flatten(),
    }
}

/// `os.tmpdir()`: the temp folder without a trailing separator.
fn node_tmpdir() -> String {
    let t = std::env::temp_dir().to_string_lossy().to_string();
    let trimmed = t.trim_end_matches(['/', '\\']);
    if trimmed.is_empty() || trimmed.ends_with(':') { t } else { trimmed.to_string() }
}

/// An omp tab's transcript: the file its process holds open, else the session on `--resume`, else the newest whose
/// `cwd` is the tab's folder. `sessions_root` defaults to [`omp_sessions_root`].
pub fn read_omp_transcript(cwd: &str, command: &str, sessions_root: Option<&str>, open_file: Option<&str>) -> Result<HarnessTranscript, String> {
    let sessions_root = sessions_root.map(str::to_string).unwrap_or_else(omp_sessions_root);
    if let Some(open) = open_file.filter(|f| Path::new(f).exists()) {
        let text = fs::read(open).map(|b| String::from_utf8_lossy(&b).to_string()).map_err(|e| e.to_string())?;
        return Ok(HarnessTranscript {
            engine: Harness::Omp,
            session_id: pi_session_meta(&text).id.unwrap_or_else(|| open.to_string()),
            source: open.to_string(),
            matched_by: MatchedBy::OpenFile,
            turns: parse_pi_turns(&text),
        });
    }
    let real = |p: &str| realpath(p).unwrap_or_else(|| resolve_path(p));
    let mut cwds: Vec<String> = Vec::new();
    for c in [resolve_path(cwd), real(cwd)] {
        if !cwds.contains(&c) {
            cwds.push(c);
        }
    }
    let session_dir_arg = omp_session_dir_arg(command);
    let resolve_in = |p: &str| resolve_path(&Path::new(cwd).join(p).to_string_lossy());
    let dirs: Vec<String> = match &session_dir_arg {
        Some(arg) => vec![resolve_in(arg)],
        None => {
            let home = home_dir().to_string_lossy().to_string();
            let tmp = node_tmpdir();
            let mut seen = HashSet::new();
            cwds.iter()
                .flat_map(|c| {
                    let mut v = omp_session_dir_names(c, &home, &tmp);
                    v.extend(omp_session_dir_names(c, &real(&home), &real(&tmp)));
                    v
                })
                .filter(|n| seen.insert(n.clone()))
                .map(|n| pjoin(&sessions_root, &n))
                .collect()
        }
    };
    let mut files = Vec::new();
    for dir in &dirs {
        jsonl_files(dir, &mut files);
    }
    let none = || format!("No oh-my-pi session for {cwd} under {}.", session_dir_arg.clone().unwrap_or_else(|| sessions_root.clone()));
    let read = read_newest_first(files);
    if read.is_empty() {
        return Err(none());
    }
    let header_cwd = |text: &str| -> Option<String> {
        for line in text.split('\n').take(5) {
            // A torn line is skipped.
            let Ok(e) = serde_json::from_str::<Value>(line) else { continue };
            if e.get("type").and_then(Value::as_str) == Some("session") {
                return e.get("cwd").and_then(Value::as_str).map(str::to_string);
            }
        }
        None
    };
    let resume_id = omp_resume_arg(command);
    let resumed = resume_id.as_ref().and_then(|rid| {
        read.iter().find(|(file, text)| pi_session_meta(text).id.unwrap_or_default().starts_with(rid.as_str()) || *file == resolve_in(rid))
    });
    let here = read.iter().find(|(_, text)| header_cwd(text).is_some_and(|c| cwds.contains(&c) || cwds.contains(&real(&c))));
    let Some((file, text)) = resumed.or(here) else { return Err(none()) };
    Ok(HarnessTranscript {
        engine: Harness::Omp,
        session_id: pi_session_meta(text).id.unwrap_or_else(|| file.clone()),
        source: file.clone(),
        matched_by: if resumed.is_some() { MatchedBy::SessionArg } else { MatchedBy::NewestInDir },
        turns: parse_pi_turns(text),
    })
}

// ── opencode ─────────────────────────────────────────────────────────────────

/// `new Date(ms).toISOString()`.
fn iso_of_ms(ms: f64) -> Option<String> {
    chrono::DateTime::from_timestamp_millis(ms.trunc() as i64).map(|d| d.format("%Y-%m-%dT%H:%M:%S%.3fZ").to_string())
}

/// The assistant's text turns in an opencode export. Pure. Reads both shapes: 1.x `opencode export`
/// (`messages[].info.role`, `parts[]`) and 2.x `opencode session export` (`messages[].type: assistant`, `content[]`).
pub fn parse_opencode_export(json: &str) -> Result<Vec<AssistantTurn>, serde_json::Error> {
    let data: Value = serde_json::from_str(json)?;
    fn present(v: Option<&Value>) -> Option<&Value> {
        v.filter(|v| !v.is_null())
    }
    let mut turns = Vec::new();
    for m in data.get("messages").and_then(Value::as_array).map(|a| a.as_slice()).unwrap_or(&[]) {
        let info = m.get("info");
        let role = present(info.and_then(|i| i.get("role"))).or(m.get("type"));
        if role.and_then(Value::as_str) != Some("assistant") {
            continue;
        }
        let parts = present(m.get("parts")).or(present(m.get("content"))).and_then(Value::as_array).map(|a| a.as_slice()).unwrap_or(&[]);
        let text = parts
            .iter()
            .filter(|p| p.get("type").and_then(Value::as_str) == Some("text"))
            .filter_map(|p| p.get("text").and_then(Value::as_str))
            .collect::<Vec<_>>()
            .join("\n");
        let time = present(info.and_then(|i| i.get("time"))).or(m.get("time"));
        let at = present(time.and_then(|t| t.get("completed"))).or(time.and_then(|t| t.get("created"))).and_then(Value::as_f64);
        if !text.trim().is_empty() {
            turns.push(AssistantTurn { text, timestamp: at.filter(|a| *a != 0.0).and_then(iso_of_ms) });
        }
    }
    Ok(turns)
}

static VERSION: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"(\d+)\.\d+\.\d+").unwrap());

/// opencode's major version from `opencode --version` ("1.19.5", "opencode v2.2.6"). Pure.
pub fn opencode_major(version_output: &str) -> Option<u64> {
    VERSION.captures(version_output).and_then(|m| m[1].parse().ok())
}

/// One entry of `opencode session list --format json`.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct OpencodeSession {
    pub id: String,
    pub directory: Option<String>,
    pub updated: Option<f64>,
}

/// The session picked for a tab, and how.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct OpencodePick {
    pub id: String,
    pub matched_by: MatchedBy,
}

/// The session a tab's opencode is on: `--session` on its argv, else the newest in its folder. Pure.
pub fn pick_opencode_session<S: AsRef<str>>(sessions: &[OpencodeSession], cwds: &[S], argv_session: Option<&str>) -> Option<OpencodePick> {
    if let Some(arg) = argv_session.filter(|a| !a.is_empty()) {
        if sessions.iter().any(|s| s.id == arg) {
            return Some(OpencodePick { id: arg.to_string(), matched_by: MatchedBy::SessionArg });
        }
    }
    let mut here: Vec<&OpencodeSession> = sessions
        .iter()
        .filter(|s| s.directory.as_deref().is_some_and(|d| !d.is_empty() && cwds.iter().any(|c| c.as_ref() == d)))
        .collect();
    here.sort_by(|a, b| b.updated.unwrap_or(0.0).partial_cmp(&a.updated.unwrap_or(0.0)).unwrap_or(std::cmp::Ordering::Equal));
    here.first().map(|s| OpencodePick { id: s.id.clone(), matched_by: MatchedBy::NewestInDir })
}

static OPENCODE_SESSION_ARG: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"(?:^|\s)(?:-s|--session)(?:=|\s+)(\S+)").unwrap());

/// `-s ID`, `--session ID` or `--session=ID` on an opencode command line. Pure.
pub fn opencode_session_arg(command: &str) -> Option<String> {
    OPENCODE_SESSION_ARG.captures(command).map(|m| m[1].to_string())
}

fn opencode_sessions(json: &str) -> Result<Vec<OpencodeSession>, String> {
    let v: Value = serde_json::from_str(json).map_err(|e| e.to_string())?;
    let list = v.as_array().ok_or_else(|| "sessions.some is not a function".to_string())?;
    Ok(list
        .iter()
        .map(|s| OpencodeSession {
            id: s.get("id").map(|i| i.as_str().map(str::to_string).unwrap_or_else(|| i.to_string())).unwrap_or_default(),
            directory: s.get("directory").and_then(Value::as_str).map(str::to_string),
            updated: s.get("updated").and_then(Value::as_f64),
        })
        .collect())
}

/// An opencode tab's transcript, read through `bin` (default `opencode`): the tab's own binary, since 1.x and 2.x
/// share the name and 1.x cannot see 2.x's sessions.
pub fn read_opencode_transcript(cwd: &str, command: &str, bin: Option<&str>) -> Result<HarnessTranscript, String> {
    let bin = bin.unwrap_or("opencode");
    let cwds = cwds_of(cwd);
    let run = |args: &[&str]| {
        exec_file(bin, args, Some(cwd), Duration::from_millis(20_000), cfg!(windows)).map_err(|(msg, _)| msg)
    };
    // 1.x and 2.x share the binary name but not the commands: 2.x moved `export` under `session`, and 1.x cannot see
    // 2.x's sessions. A failed --version falls back to the 1.x commands.
    let major = run(&["--version"]).ok().and_then(|out| opencode_major(&out));
    let v2 = major.unwrap_or(1) >= 2;
    let first_line = |m: String| m.split('\n').next().unwrap_or("").to_string();
    let sessions = run(&["session", "list", "--format", "json"])
        .and_then(|out| opencode_sessions(&out))
        .map_err(|e| format!("`opencode session list` failed: {}", first_line(e)))?;
    let Some(pick) = pick_opencode_session(&sessions, &cwds, opencode_session_arg(command).as_deref()) else {
        return Err(format!("opencode has no session in {cwd}."));
    };
    let export_args: Vec<&str> = if v2 { vec!["session", "export", &pick.id] } else { vec!["export", &pick.id] };
    let joined = export_args.join(" ");
    let turns = run(&export_args)
        .and_then(|out| parse_opencode_export(&out).map_err(|e| e.to_string()))
        .map_err(|e| format!("`opencode {joined}` failed: {}", first_line(e)))?;
    Ok(HarnessTranscript {
        engine: if v2 { Harness::Opencode2 } else { Harness::Opencode },
        session_id: pick.id,
        source: format!("opencode {joined}"),
        matched_by: pick.matched_by,
        turns,
    })
}

/// Read a harness tab's transcript, or say why not. `cwd` is the harness process's own folder (the caller reads it),
/// falling back to the tab's.
pub fn read_harness_transcript(harness: Harness, cwd: &str, tab_name: &str, proc: &ProcRow, exe: Option<&str>) -> Result<HarnessTranscript, String> {
    let dir = if cwd.is_empty() { proc.cwd.clone().unwrap_or_default() } else { cwd.to_string() };
    match harness {
        Harness::Pi => read_pi_transcript(&dir, tab_name, None),
        Harness::Omp => read_omp_transcript(&dir, &proc.command, None, omp_open_session_file(Some(proc.pid)).as_deref()),
        Harness::Opencode | Harness::Opencode2 => {
            read_opencode_transcript(&dir, &proc.command, Some(exe.filter(|e| !e.is_empty()).unwrap_or(harness.bin())))
        }
        _ => Err(format!(
            "cctabs cannot read {} transcripts yet. Use `cctabs scrollback` for what is on its screen.",
            harness.label()
        )),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::core::session::test_support::{set_mtime, tmp};
    use serde_json::json;

    fn row(pid: u32, ppid: u32, command: &str) -> ProcRow {
        ProcRow { pid, ppid, command: command.into(), ..Default::default() }
    }
    fn rows() -> Vec<ProcRow> {
        vec![
            row(100, 1, "/bin/zsh -l -i -c opencode --prompt=hi; exec /bin/zsh -l -i"),
            row(101, 100, "opencode --prompt=hi"),
            row(200, 1, "/bin/zsh -l -i"),
            row(201, 200, "vim notes.md"),
            row(300, 1, "zsh"),
            row(301, 300, "pi"),
            row(400, 1, "/bin/zsh -l -i"),
            row(401, 400, "bun /opt/homebrew/bin/omp -- hi"),
        ]
    }

    #[test]
    fn finds_the_harness_under_the_tab_shell_not_the_shell_line_that_names_it() {
        let r = rows();
        assert_eq!(harness_in_shell(Some(100), &r), Some(HarnessProc { harness: Harness::Opencode, proc: r[1].clone() }));
        assert_eq!(harness_in_shell(Some(300), &r).map(|h| h.harness), Some(Harness::Pi));
        assert_eq!(harness_in_shell(Some(400), &r).map(|h| h.harness), Some(Harness::Omp));
    }

    #[test]
    fn nothing_for_a_shell_running_something_else_or_no_shell_pid() {
        assert_eq!(harness_in_shell(Some(200), &rows()), None);
        assert_eq!(harness_in_shell(None, &rows()), None);
    }

    fn pi_session() -> String {
        [
            json!({ "type": "session", "version": 3, "id": "abc-123", "timestamp": "2026-11-05T08:24:56.577Z", "cwd": "/w" }).to_string(),
            json!({ "type": "session_info", "id": "x", "timestamp": "2026-11-05T08:24:56.577Z", "name": "t-pi" }).to_string(),
            json!({ "type": "message", "timestamp": "2026-11-05T19:04:00.162Z", "message": { "role": "user", "content": [{ "type": "text", "text": "Reply with PONG" }] } }).to_string(),
            json!({ "type": "message", "timestamp": "2026-11-05T19:04:05.801Z", "message": { "role": "assistant", "content": [{ "type": "thinking", "thinking": "hm" }, { "type": "text", "text": "PONG" }] } }).to_string(),
            json!({ "type": "message", "timestamp": "2026-11-05T19:05:00.000Z", "message": { "role": "assistant", "content": [{ "type": "toolCall", "name": "read" }] } }).to_string(),
            r#"{"type":"message","mess"#.to_string(),
        ]
        .join("\n")
    }

    #[test]
    fn dir_name_matches_pi_session_manager_encoding() {
        assert_eq!(pi_session_dir_name("/private/tmp/a/-b/c"), "--private-tmp-a--b-c--");
        assert_eq!(pi_session_dir_name("C:\\Users\\fred\\proj"), "--C--Users-fred-proj--");
    }

    #[test]
    fn assistant_text_turns_only_torn_last_line_ignored() {
        assert_eq!(parse_pi_turns(&pi_session()), vec![AssistantTurn { text: "PONG".into(), timestamp: Some("2026-11-05T19:04:05.801Z".into()) }]);
    }

    #[test]
    fn id_and_name_from_header_and_session_info() {
        assert_eq!(pi_session_meta(&pi_session()), PiSessionMeta { id: Some("abc-123".into()), name: Some("t-pi".into()) });
    }

    #[cfg(unix)]
    #[test]
    fn picks_the_session_named_after_the_tab_over_a_newer_one() {
        let (_g, agent) = tmp("pi-agent-");
        let dir = pjoin(&pjoin(&agent, "sessions"), &pi_session_dir_name("/w"));
        fs::create_dir_all(&dir).unwrap();
        fs::write(pjoin(&dir, "a.jsonl"), pi_session()).unwrap();
        set_mtime(&pjoin(&dir, "a.jsonl"), 1);
        fs::write(pjoin(&dir, "b.jsonl"), json!({ "type": "session", "id": "other" }).to_string()).unwrap();
        let named = read_pi_transcript("/w", "t-pi", Some(&agent)).unwrap();
        assert_eq!(named.session_id, "abc-123");
        assert_eq!(named.matched_by, MatchedBy::Name);
        let newest = read_pi_transcript("/w", "other-tab", Some(&agent)).unwrap();
        assert_eq!(newest.session_id, "other");
        assert_eq!(newest.matched_by, MatchedBy::NewestInDir);
        assert!(read_pi_transcript("/nowhere", "t", Some(&agent)).is_err());
    }

    #[test]
    fn assistant_text_parts_from_export() {
        let j = json!({
            "info": {},
            "messages": [
                { "info": { "role": "user", "time": { "created": 1 } }, "parts": [{ "type": "text", "text": "hi" }] },
                { "info": { "role": "assistant", "time": { "created": 2 } }, "parts": [] },
                { "info": { "role": "assistant", "time": { "created": 1794074798193u64, "completed": 1794074802476u64 } }, "parts": [{ "type": "step-start" }, { "type": "reasoning", "text": "" }, { "type": "text", "text": "PONG" }] },
            ],
        });
        assert_eq!(parse_opencode_export(&j.to_string()).unwrap(), vec![AssistantTurn { text: "PONG".into(), timestamp: iso_of_ms(1794074802476.0) }]);
        assert_eq!(iso_of_ms(1794074802476.0).as_deref(), Some("2026-11-07T18:06:42.476Z"));
    }

    #[test]
    fn assistant_text_from_a_2x_session_export() {
        let j = json!({
            "info": {},
            "messages": [
                { "id": "m1", "time": { "created": 1 }, "text": "Read README.txt", "type": "user" },
                { "id": "m2", "time": { "created": 2, "completed": 3 }, "type": "assistant", "content": [{ "type": "tool", "name": "read" }] },
                { "id": "m3", "time": { "created": 4, "completed": 1794075424482u64 }, "type": "assistant", "content": [{ "type": "text", "text": "hello from the engine test" }] },
                { "id": "m4", "time": { "created": 5 }, "type": "idle", "outcome": "succeeded" },
            ],
        });
        assert_eq!(
            parse_opencode_export(&j.to_string()).unwrap(),
            vec![AssistantTurn { text: "hello from the engine test".into(), timestamp: iso_of_ms(1794075424482.0) }]
        );
    }

    #[test]
    fn major_version_from_either_version_format() {
        assert_eq!(opencode_major("1.19.5\n"), Some(1));
        assert_eq!(opencode_major("opencode v2.2.6"), Some(2));
        assert_eq!(opencode_major("garbage"), None);
    }

    #[test]
    fn session_from_argv_first_else_newest_in_the_folder() {
        let s = |id: &str, dir: &str, updated: f64| OpencodeSession { id: id.into(), directory: Some(dir.into()), updated: Some(updated) };
        let sessions = [s("old", "/w", 1.0), s("new", "/w", 2.0), s("elsewhere", "/x", 9.0)];
        let pick = |id: &str, m| Some(OpencodePick { id: id.into(), matched_by: m });
        assert_eq!(pick_opencode_session(&sessions, &["/w"], Some("old")), pick("old", MatchedBy::SessionArg));
        assert_eq!(pick_opencode_session(&sessions, &["/w"], None), pick("new", MatchedBy::NewestInDir));
        assert_eq!(pick_opencode_session(&sessions, &["/w"], Some("gone")), pick("new", MatchedBy::NewestInDir));
        assert_eq!(pick_opencode_session(&sessions, &["/none"], None), None);
    }

    #[test]
    fn session_flag_forms() {
        assert_eq!(opencode_session_arg("opencode --session ses_1 --prompt=x").as_deref(), Some("ses_1"));
        assert_eq!(opencode_session_arg("opencode -s ses_2").as_deref(), Some("ses_2"));
        assert_eq!(opencode_session_arg("opencode --session=ses_3").as_deref(), Some("ses_3"));
        assert_eq!(opencode_session_arg("opencode --prompt=hi"), None);
    }

    fn omp_session(id: &str, cwd: &str, text: &str) -> String {
        [
            json!({ "type": "title", "v": 1, "title": "x" }).to_string(),
            json!({ "type": "session", "version": 3, "id": id, "timestamp": "2026-11-07T18:14:29.070Z", "cwd": cwd }).to_string(),
            json!({ "type": "message", "timestamp": "2026-11-07T18:18:10.000Z", "message": { "role": "assistant", "content": [{ "type": "text", "text": text }] } }).to_string(),
        ]
        .join("\n")
    }

    #[cfg(unix)]
    #[test]
    fn folder_names_follow_omp_18_temp_relative_home_relative_then_the_whole_path() {
        let (home, tmp) = ("/Users/a", "/var/t");
        assert_eq!(omp_session_dir_names("/Users/a/Dev/app", home, tmp), vec!["-Dev-app", "--Users-a-Dev-app--"]);
        assert_eq!(omp_session_dir_names("/Users/a", home, tmp), vec!["-", "--Users-a--"]);
        assert_eq!(omp_session_dir_names("/var/t/x", home, tmp), vec!["-tmp-x", "--var-t-x--"]);
        assert_eq!(omp_session_dir_names("/srv/w", home, tmp), vec!["--srv-w--"]);
    }

    #[test]
    fn argv_flags() {
        assert_eq!(omp_session_dir_arg("bun /b/omp --session-dir=/s/d -- hi").as_deref(), Some("/s/d"));
        assert_eq!(omp_session_dir_arg("bun /b/omp --session-dir /s/d").as_deref(), Some("/s/d"));
        assert_eq!(omp_resume_arg("bun /b/omp --resume 01a1 -- hi").as_deref(), Some("01a1"));
        assert_eq!(omp_resume_arg("bun /b/omp -- hi"), None);
    }

    #[cfg(unix)]
    #[test]
    fn reads_the_newest_session_for_the_folder_or_the_one_on_resume() {
        let (_g, root) = tmp("omp-sessions-");
        let dir = pjoin(&root, "--w--");
        fs::create_dir(&dir).unwrap();
        fs::write(pjoin(&dir, "a.jsonl"), omp_session("old-1", "/w", "first")).unwrap();
        fs::write(pjoin(&dir, "b.jsonl"), omp_session("new-2", "/w", "PONG")).unwrap();
        fs::write(pjoin(&dir, "c.jsonl"), omp_session("else-3", "/elsewhere", "no")).unwrap();
        set_mtime(&pjoin(&dir, "a.jsonl"), 1);
        set_mtime(&pjoin(&dir, "b.jsonl"), 2);
        let newest = read_omp_transcript("/w", "bun /b/omp", Some(&root), None).unwrap();
        assert_eq!(newest.engine, Harness::Omp);
        assert_eq!(newest.session_id, "new-2");
        assert_eq!(newest.matched_by, MatchedBy::NewestInDir);
        assert_eq!(newest.turns.iter().map(|t| t.text.as_str()).collect::<Vec<_>>(), vec!["PONG"]);
        let resumed = read_omp_transcript("/w", "bun /b/omp --resume old", Some(&root), None).unwrap();
        assert_eq!(resumed.session_id, "old-1");
        assert_eq!(resumed.matched_by, MatchedBy::SessionArg);
        let via_arg = read_omp_transcript("/w", &format!("bun /b/omp --session-dir={dir}"), Some(&pjoin(&root, "nope")), None);
        assert_eq!(via_arg.map(|t| t.session_id), Ok("new-2".to_string()));
        assert!(read_omp_transcript("/none", "bun /b/omp", Some(&root), None).is_err());
        // A resumed session still open in another omp is forked to a new file: the file the process holds open wins.
        fs::write(pjoin(&dir, "d.jsonl"), omp_session("fork-4", "/w", "forked")).unwrap();
        set_mtime(&pjoin(&dir, "d.jsonl"), 0);
        let forked = read_omp_transcript("/w", "bun /b/omp --resume old", Some(&root), Some(&pjoin(&dir, "d.jsonl"))).unwrap();
        assert_eq!(forked.session_id, "fork-4");
        assert_eq!(forked.matched_by, MatchedBy::OpenFile);
        let gone = read_omp_transcript("/w", "bun /b/omp --resume old", Some(&root), Some(&pjoin(&dir, "gone.jsonl"))).unwrap();
        assert_eq!(gone.session_id, "old-1");
    }

    #[test]
    fn open_session_files_from_lsof_fn() {
        let out = ["p123", "fcwd", "n/w", "f12", "n/s/--w--/2026_a.jsonl", "f13", "n/s/--w--/.2026_a.jsonl.lock.os", "n/x/y.json"].join("\n");
        assert_eq!(omp_open_session_files(&out), vec!["/s/--w--/2026_a.jsonl"]);
        assert_eq!(omp_open_session_files(""), Vec::<String>::new());
    }

    #[test]
    fn unread_harnesses_say_so() {
        let p = row(1, 0, "hermes");
        assert_eq!(
            read_harness_transcript(Harness::Hermes, "/w", "t", &p, None),
            Err("cctabs cannot read Hermes transcripts yet. Use `cctabs scrollback` for what is on its screen.".to_string())
        );
    }
}
