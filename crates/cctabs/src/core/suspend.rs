//! Port of `src/core/suspend.ts`.
//!
//! Suspended tabs: a tab that keeps its name and knows its Claude session, but runs no Claude — a small shell
//! placeholder that waits for a keypress and then resumes the session in place.
//!
//! Why this exists: restoring a 66-session fleet takes minutes, trips the plugin's spawn timeouts, and floods
//! claude.ai's remote-control list so the sessions that matter fall out of its visible top 20. Most of those sessions
//! are idle. A placeholder costs one idle shell and nothing on claude.ai.
//!
//! Three signals say a tab is suspended, in this order of trust:
//!
//!   1. **The placeholder's own process.** Its argv starts with `true cctabs-suspended <session-id>`, so `ps` names
//!      the session it is holding without anyone reading a screen. Beneath it, once woken, runs the Claude it
//!      launched — which is how "woken" is told from "waiting".
//!   2. **The registry** — one JSON file per suspended session under `~/.config/cctabs/suspended/`. The source of
//!      truth for what to relaunch, and the only signal left when a tab exists but its process does not (Tabby
//!      restarted and hasn't spawned it yet), or where there is no `ps`.
//!   3. **The on-screen marker**, `⏸ cctabs suspended — …`. The human affordance, and a last-resort fallback: Tabby
//!      captures nothing for a tab whose PTY hasn't attached, so a screen can't be the source of truth.
//!
//! One file per session rather than a single suspended.json: `restore --suspended` writes dozens at once, in
//! parallel, and a shared file would lose entries to its own read-modify-write races. It also lets the placeholder
//! delete its own entry when a human wakes it with Enter, with nothing but `rm`.

use std::collections::{HashMap, HashSet};
use std::fs;
use std::sync::LazyLock;

use regex::Regex;
use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::core::claude_procs::{descendants_of, is_claude_command, ProcRow};
use crate::core::codex::{codex_args, is_codex_command, CodexArgs, Engine};
use crate::core::config::home_dir;
use crate::core::session::pjoin;
use crate::core::session_status::{is_suspended, Placeholder, SuspendSignals, SUSPEND_MARKER};
use crate::core::resume_report::{asleep_line, clear_line, watched_line};
use crate::core::shell::{posix_env_prefix, resolve_tab_shell, shell_quote_arg, TabShell};
use crate::types::PermissionMode;

/// Token at the head of every placeholder's command line.
pub const PLACEHOLDER_TAG: &str = "cctabs-suspended";

static UUID: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"(?i)^[0-9a-f]{8}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{12}$").unwrap()
});

/// Everything needed to relaunch a suspended session, and to find its tab.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SuspendRecord {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub engine: Option<Engine>,
    pub session_id: String,
    /// Tab title and `claude --name`.
    pub name: String,
    /// Tab id when it was suspended. Tab ids change when Tabby restarts — see [`match_suspended_tabs`].
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tab_id: Option<String>,
    /// Directory Claude resumes in.
    #[serde(default)]
    pub dir: String,
    /// Backend preset / Claude config dir the session belongs to, when not the default.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub backend: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub config_dir: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub permission_mode: Option<PermissionMode>,
    /// Colour to put back when cctabs wakes the tab. Set only when suspending recoloured it (`suspend --color`);
    /// absent means "leave the colour alone", `Some(None)` is a JSON `null` (no colour).
    #[serde(default, skip_serializing_if = "Option::is_none", with = "double_option")]
    pub color: Option<Option<String>>,
    /// ISO timestamp.
    #[serde(default)]
    pub suspended_at: String,
}

mod double_option {
    use serde::{Deserialize, Deserializer, Serialize, Serializer};
    pub fn serialize<S: Serializer>(v: &Option<Option<String>>, s: S) -> Result<S::Ok, S::Error> {
        v.serialize(s)
    }
    pub fn deserialize<'de, D: Deserializer<'de>>(d: D) -> Result<Option<Option<String>>, D::Error> {
        Option::<String>::deserialize(d).map(Some)
    }
}

/// `CCTABS_SUSPENDED_DIR`, default `~/.config/cctabs/suspended`.
pub fn suspended_dir() -> String {
    std::env::var("CCTABS_SUSPENDED_DIR")
        .ok()
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| home_dir().join(".config").join("cctabs").join("suspended").to_string_lossy().to_string())
}

/// The registry file for a session. Only a UUID is accepted: the id becomes a filename, and a manifest is
/// hand-editable. `dir` defaults to [`suspended_dir`].
pub fn record_path(session_id: &str, dir: Option<&str>) -> anyhow::Result<String> {
    if !UUID.is_match(session_id) {
        anyhow::bail!("Not a session id: {}", serde_json::to_string(session_id)?);
    }
    let dir = dir.map(str::to_string).unwrap_or_else(suspended_dir);
    Ok(pjoin(&dir, &format!("{}.json", session_id.to_lowercase())))
}

/// Write (or replace) a record. Atomic — a concurrent reader never sees half a file.
pub fn write_record(rec: &SuspendRecord, dir: Option<&str>) -> anyhow::Result<()> {
    let dir = dir.map(str::to_string).unwrap_or_else(suspended_dir);
    fs::create_dir_all(&dir)?;
    let file = record_path(&rec.session_id, Some(&dir))?;
    let tmp = format!("{file}.{}.tmp", std::process::id());
    fs::write(&tmp, serde_json::to_string_pretty(rec)? + "\n")?;
    fs::rename(&tmp, &file)?;
    Ok(())
}

pub fn remove_record(session_id: &str, dir: Option<&str>) {
    if let Ok(p) = record_path(session_id, dir) {
        // Already gone is fine.
        let _ = fs::remove_file(p);
    }
}

/// A record read leniently: the TS cast whatever JSON it found and checked only `sessionId` and `name`.
fn record_of(v: &Value) -> Option<SuspendRecord> {
    let s = |k: &str| v.get(k).and_then(Value::as_str).map(str::to_string);
    let session_id = s("sessionId").filter(|id| UUID.is_match(id))?;
    let name = s("name")?;
    Some(SuspendRecord {
        engine: v.get("engine").and_then(|e| serde_json::from_value(e.clone()).ok()),
        session_id,
        name,
        tab_id: s("tabId"),
        dir: s("dir").unwrap_or_default(),
        backend: s("backend"),
        config_dir: s("configDir"),
        permission_mode: s("permissionMode").and_then(|m| PermissionMode::parse(&m)),
        color: match v.get("color") {
            None => None,
            Some(Value::Null) => Some(None),
            Some(c) => c.as_str().map(|c| Some(c.to_string())),
        },
        suspended_at: s("suspendedAt").unwrap_or_default(),
    })
}

/// Every record on disk. Unreadable or malformed files are skipped, not fatal.
pub fn read_records(dir: Option<&str>) -> Vec<SuspendRecord> {
    let dir = dir.map(str::to_string).unwrap_or_else(suspended_dir);
    let Ok(entries) = fs::read_dir(&dir) else { return Vec::new() };
    let mut out = Vec::new();
    for e in entries.flatten() {
        let f = e.file_name().to_string_lossy().to_string();
        if !f.ends_with(".json") {
            continue;
        }
        // A file mid-write by another process, or hand-mangled: skip.
        let Ok(text) = fs::read_to_string(pjoin(&dir, &f)) else { continue };
        let Ok(v) = serde_json::from_str::<Value>(&text) else { continue };
        if let Some(rec) = record_of(&v) {
            out.push(rec);
        }
    }
    out
}

static CMD_SHELL: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"(?i)(?:^|[\\/])cmd(?:\.exe)?$").unwrap());

/// Can this shell run the placeholder? Pure.
///
/// bash, zsh and the plain sh family only. fish's `read`, `trap` and `VAR=x cmd` are different enough that one script
/// can't serve both. cmd.exe gets its own placeholder (codex-placeholder).
pub fn shell_can_host_placeholder(shell: &TabShell) -> bool {
    if !shell.posix {
        return CMD_SHELL.is_match(&shell.command);
    }
    let last = shell.command.rsplit(['\\', '/']).next().unwrap_or("");
    let lower = last.to_lowercase();
    let base = lower.strip_suffix(".exe").unwrap_or(&lower);
    matches!(base, "zsh" | "bash" | "sh" | "dash" | "ksh" | "mksh" | "ash")
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct PlaceholderSpec {
    pub engine: Option<Engine>,
    pub read_claude_md: bool,
    pub session_id: String,
    pub name: String,
    pub dir: String,
    /// Env prefix for the Claude launch (backend / config dir), in order.
    pub env: Vec<(String, String)>,
    pub model: Option<String>,
    pub permission_mode: Option<PermissionMode>,
    /// `claude.flags` from config, unquoted.
    pub extra_flags: Vec<String>,
    /// Shown after the name on the marker line, e.g. "2.1MB · ~/Dev/x".
    pub detail: Option<String>,
    /// Registry file the placeholder deletes when it wakes.
    pub record_file: String,
    /// This program's path, where the terminal takes a resume report (core/resume_report.rs).
    pub reporter: Option<String>,
}

/// The `claude` line a woken placeholder runs. Pure.
///
/// Every value is single-quoted: this is a string the shell parses, and a tab name or config dir with a space or `$`
/// in it must reach Claude intact.
pub fn placeholder_claude_line(spec: &PlaceholderSpec) -> String {
    let q = shell_quote_arg;
    if spec.engine == Some(Engine::Codex) {
        let args = codex_args(&CodexArgs {
            cwd: Some(spec.dir.clone()),
            resume_id: Some(spec.session_id.clone()),
            read_claude_md: spec.read_claude_md,
            extra_flags: spec.extra_flags.clone(),
            ..Default::default()
        })
        // Fails only for resume and fork together; no fork is asked for here.
        .unwrap_or_default();
        return std::iter::once("codex".to_string()).chain(args.iter().map(|a| q(a))).collect::<Vec<_>>().join(" ");
    }
    let mut words: Vec<String> = vec!["claude".into()];
    words.extend(spec.extra_flags.iter().map(|f| q(f)));
    words.extend(["--resume".to_string(), spec.session_id.clone(), "--name".to_string(), q(&spec.name)]);
    if let Some(m) = spec.model.as_deref().filter(|m| !m.is_empty()) {
        words.extend(["--model".to_string(), q(m)]);
    }
    if let Some(p) = spec.permission_mode {
        words.extend(["--permission-mode".to_string(), p.as_str().to_string()]);
    }
    posix_env_prefix(&resolve_tab_shell().command, &spec.env, &q) + &words.join(" ")
}

/// The placeholder's shell body. Pure.
///
/// Shape, and why each part is there:
///
///   - `true cctabs-suspended <id>` first, so the tag and session id are at the head of the process's argv — signal 1
///     in the module doc.
///   - A clear of the visible screen, the marker and a hint, then `read`. Any line of input wakes it: Enter from a
///     human, or the nonce `cctabs wake`/`send` types, which the wake line echoes back so a waker can tell THIS wake's
///     output from anything older in the buffer.
///   - `trap 'true' INT` around the read: without a handler, Ctrl-C at the placeholder aborts the whole `-c` list —
///     including the trailing `exec $SHELL` — and leaves a dead tab. A handler (not an ignore, which Claude would
///     inherit across exec) just lets the read return.
///   - `rm -f <record>` before Claude starts, so a human wake is reflected in the registry without cctabs being
///     involved.
///   - Claude runs as a CHILD, not exec'd, and the caller appends `; exec $SHELL -l -i` (see tab_launch_argv) — the
///     same shape as every other cctabs tab, so quitting Claude leaves a shell rather than a dead tab.
pub fn placeholder_body(spec: &PlaceholderSpec) -> String {
    let q = shell_quote_arg;
    let headline = match spec.detail.as_deref().filter(|d| !d.is_empty()) {
        Some(d) => format!("{} · {d}", spec.name),
        None => spec.name.clone(),
    };
    let claude = placeholder_claude_line(spec);
    // Where the terminal can bring a tab back after a restart: asleep while it waits, on its conversation once woken.
    let (asleep, woken, line) = match spec.reporter.as_deref() {
        None => (None, None, claude),
        Some(exe) => {
            let shell = resolve_tab_shell();
            let line = if spec.engine == Some(Engine::Codex) { claude } else { watched_line(exe, &shell, &claude) };
            (Some(asleep_line(exe, &spec.session_id)), Some(clear_line(exe)), line)
        }
    };
    let parts = [
        Some(format!("true {PLACEHOLDER_TAG} {}", spec.session_id)),
        asleep,
        // Clear the visible screen (not the scrollback): a placeholder typed into an existing shell otherwise sits
        // under a screenful of its own echo.
        Some(r"printf '\033[H\033[2J'".to_string()),
        Some(format!("printf {} {}", q(&format!(r"\n  {SUSPEND_MARKER} — %s\n    press Enter to resume\n")), q(&headline))),
        Some("trap 'true' INT".to_string()),
        Some("read cctabs_wake".to_string()),
        Some("trap - INT".to_string()),
        Some(format!("rm -f {}", q(&spec.record_file))),
        woken,
        Some(format!("printf {} {} \"$cctabs_wake\"", q(r"\n▶ cctabs: resuming %s (%s)\n"), q(&spec.name))),
        Some(match spec.reporter {
            // Two commands: the watcher, then Claude.
            Some(_) => format!("cd {} && {{ {line}; }}", q(&spec.dir)),
            None => format!("cd {} && {line}", q(&spec.dir)),
        }),
    ];
    parts.into_iter().flatten().collect::<Vec<_>>()
    .join("; ")
}

/// What a waker types to wake a placeholder, and the text the placeholder echoes back once it has. Unique per wake,
/// so the "(nonce)" in the echo can only be this wake's.
pub fn wake_nonce() -> String {
    let mut b = [0u8; 4];
    if getrandom::getrandom(&mut b).is_err() {
        let n = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|d| d.subsec_nanos()).unwrap_or(0);
        b = n.to_le_bytes();
    }
    format!("w{:08x}", u32::from_le_bytes(b))
}

/// A placeholder process, for the session it holds.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PlaceholderProc {
    pub pid: u32,
    /// A Claude is running beneath it: the placeholder has been woken.
    pub woken: bool,
}

// JS `(?=[;\s]|$)` has no Rust equivalent; consuming the terminator matches the same lines.
static PLACEHOLDER_RE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(&format!(r"(?i)(?:^|\s)(?:true )?{PLACEHOLDER_TAG} ([0-9a-f-]{{36}})(?:[;\s]|$)")).unwrap()
});

/// Find every placeholder in a process table, keyed by (lowercase) session id. Pure.
pub fn placeholder_sessions(rows: &[ProcRow]) -> HashMap<String, PlaceholderProc> {
    let mut out: HashMap<String, PlaceholderProc> = HashMap::new();
    for r in rows {
        if is_claude_command(&r.command) {
            continue;
        }
        let Some(m) = PLACEHOLDER_RE.captures(&r.command) else { continue };
        if !UUID.is_match(&m[1]) {
            continue;
        }
        let woken = descendants_of(r.pid, rows).iter().any(|d| is_claude_command(&d.command) || is_codex_command(&d.command));
        let id = m[1].to_lowercase();
        // Two placeholders on one session: prefer the one still waiting, since that is the one a wake should reach.
        let replace = match out.get(&id) {
            None => true,
            Some(prior) => prior.woken && !woken,
        };
        if replace {
            out.insert(id, PlaceholderProc { pid: r.pid, woken });
        }
    }
    out
}

/// A tab reduced to what suspension matching needs.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct SuspendTab {
    pub tab_id: String,
    pub name: String,
    pub cwd: Option<String>,
    /// The tab's shell pid (`stable-pid`), when reported.
    pub shell_pid: Option<u32>,
    /// Whether that shell is alive; `None` when the backend can't say.
    pub shell_alive: Option<bool>,
    /// A Claude process is matched to this tab.
    pub claude_running: bool,
}

/// How a tab was tied to its record.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "kebab-case")]
pub enum SuspendVia {
    Registry,
    RegistryName,
    Process,
    Marker,
}

impl SuspendVia {
    pub fn as_str(&self) -> &'static str {
        match self {
            SuspendVia::Registry => "registry",
            SuspendVia::RegistryName => "registry-name",
            SuspendVia::Process => "process",
            SuspendVia::Marker => "marker",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SuspendedMatch {
    pub record: SuspendRecord,
    pub via: SuspendVia,
    /// The process table is readable and no placeholder is running for this session: the tab is registered as
    /// suspended but holds no process that a keypress could wake (Tabby restarted and hasn't spawned it). Waking it
    /// means putting the placeholder back first. (TS: `dormant: true`, else absent.)
    pub dormant: bool,
}

/// Pair each tab with the suspended session it holds, if any. Pure.
///
/// A tab is tied to a record three ways:
///
///   - `registry` — the record's tab id is this tab's. The normal case.
///   - `process` — this tab's own shell IS a placeholder (stable-pid). Survives everything short of the placeholder
///     exiting.
///   - `registry-name` — the record's tab id is gone from the bar entirely and exactly one tab carries its name. This
///     is what a Tabby restart looks like: every tab id changes, names don't. Taken only when unique both ways, like
///     argv-name matching in claude_procs.
///
/// Then [`is_suspended`] decides from the evidence. `placeholders` is `None` when there is no process table;
/// `buffer_marker` is only consulted in that case, lazily, because it costs a buffer read per tab.
pub fn match_suspended_tabs(
    tabs: &[SuspendTab],
    records: &[SuspendRecord],
    placeholders: Option<&HashMap<String, PlaceholderProc>>,
    mut buffer_marker: impl FnMut(&str) -> bool,
) -> HashMap<String, SuspendedMatch> {
    let mut out = HashMap::new();
    let present: HashSet<&str> = tabs.iter().map(|t| t.tab_id.as_str()).collect();
    let mut name_count: HashMap<&str, usize> = HashMap::new();
    for t in tabs {
        *name_count.entry(t.name.as_str()).or_default() += 1;
    }
    // Later records win, as `new Map(records.map(...))` does.
    let by_session: HashMap<String, usize> = records.iter().enumerate().map(|(i, r)| (r.session_id.to_lowercase(), i)).collect();
    let mut used: HashSet<usize> = HashSet::new();

    let mut candidates: HashMap<String, (SuspendRecord, SuspendVia)> = HashMap::new();
    for t in tabs {
        if let Some(i) = records.iter().position(|r| r.tab_id.as_deref() == Some(t.tab_id.as_str())) {
            candidates.insert(t.tab_id.clone(), (records[i].clone(), SuspendVia::Registry));
            used.insert(i);
            continue;
        }
        if let (Some(shell_pid), Some(ph)) = (t.shell_pid.filter(|p| *p != 0), placeholders) {
            if let Some((sid, _)) = ph.iter().find(|(_, p)| p.pid == shell_pid) {
                let rec = match by_session.get(sid) {
                    Some(&i) => {
                        used.insert(i);
                        records[i].clone()
                    }
                    None => SuspendRecord {
                        session_id: sid.clone(),
                        name: t.name.clone(),
                        dir: t.cwd.clone().unwrap_or_default(),
                        ..Default::default()
                    },
                };
                candidates.insert(t.tab_id.clone(), (rec, SuspendVia::Process));
            }
        }
    }
    for t in tabs {
        if candidates.contains_key(&t.tab_id) || name_count.get(t.name.as_str()) != Some(&1) {
            continue;
        }
        let drifted: Vec<usize> = records
            .iter()
            .enumerate()
            .filter(|(i, r)| {
                r.name == t.name
                    && !used.contains(i)
                    && r.tab_id.as_deref().is_none_or(|id| id.is_empty() || !present.contains(id))
            })
            .map(|(i, _)| i)
            .collect();
        if drifted.len() != 1 {
            continue;
        }
        candidates.insert(t.tab_id.clone(), (records[drifted[0]].clone(), SuspendVia::RegistryName));
        used.insert(drifted[0]);
    }

    for t in tabs {
        let c = candidates.get(&t.tab_id);
        let ph = match (c, placeholders) {
            (Some((rec, _)), Some(p)) => p.get(&rec.session_id.to_lowercase()),
            _ => None,
        };
        let suspended = is_suspended(&SuspendSignals {
            registered: c.is_some_and(|(_, via)| *via != SuspendVia::Process),
            placeholder: placeholders.map(|_| match (c, ph) {
                (None, _) | (_, None) => Placeholder::Absent,
                (_, Some(p)) if p.woken => Placeholder::Woken,
                _ => Placeholder::Waiting,
            }),
            claude_running: t.claude_running,
            shell_alive: t.shell_alive,
            buffer_marker: placeholders.is_none() && c.is_none() && buffer_marker(&t.tab_id),
        });
        if !suspended {
            continue;
        }
        let m = match c {
            Some((record, via)) => {
                SuspendedMatch { record: record.clone(), via: *via, dormant: placeholders.is_some() && ph.is_none() }
            }
            // Only the on-screen marker says so (no process table, no record): a suspended tab whose session we don't
            // know. Reported, never woken.
            None => SuspendedMatch {
                record: SuspendRecord { name: t.name.clone(), dir: t.cwd.clone().unwrap_or_default(), ..Default::default() },
                via: SuspendVia::Marker,
                dormant: false,
            },
        };
        out.insert(t.tab_id.clone(), m);
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::core::session::test_support::tmp;

    const ID: &str = "0a1b2c3d-1111-2222-3333-444455556666";
    const ID2: &str = "9f8e7d6c-1111-2222-3333-444455556666";

    fn spec() -> PlaceholderSpec {
        PlaceholderSpec {
            session_id: ID.into(),
            name: "it's $odd".into(),
            dir: "/work/my repo".into(),
            env: vec![("CLAUDE_CONFIG_DIR".into(), "/cfg dir".into())],
            model: Some("opus[1m]".into()),
            permission_mode: Some(PermissionMode::Plan),
            extra_flags: vec!["--allow-dangerously-skip-permissions".into()],
            detail: Some("1.2MB · ~/work".into()),
            record_file: "/reg/x.json".into(),
            ..Default::default()
        }
    }

    #[test]
    fn puts_the_tag_and_session_id_at_the_head_of_argv_where_ps_shows_them() {
        assert!(placeholder_body(&spec()).starts_with(&format!("true cctabs-suspended {ID};")));
    }

    #[test]
    fn waits_on_read_with_a_ctrl_c_handler_so_an_interrupt_does_not_kill_the_tab() {
        assert!(placeholder_body(&spec()).contains("trap 'true' INT; read cctabs_wake; trap - INT"));
    }

    #[test]
    fn deletes_its_own_registry_record_before_claude_starts() {
        let body = placeholder_body(&spec());
        assert!(body.find("rm -f '/reg/x.json'").unwrap() < body.find("claude ").unwrap());
    }

    #[test]
    fn echoes_the_wake_nonce_back_so_a_waker_can_find_its_own_wake_in_the_buffer() {
        assert!(placeholder_body(&spec()).contains("\"$cctabs_wake\""));
    }

    #[test]
    fn resumes_the_session_with_every_value_shell_quoted() {
        let want = format!(
            r"cd '/work/my repo' && CLAUDE_CONFIG_DIR='/cfg dir' claude '--allow-dangerously-skip-permissions' --resume {ID} --name 'it'\''s $odd' --model 'opus[1m]' --permission-mode plan"
        );
        assert!(placeholder_body(&spec()).contains(&want));
    }

    #[test]
    fn marker_line_matches_the_ts() {
        assert!(placeholder_body(&spec()).contains(r"printf '\n  ⏸ cctabs suspended — %s\n    press Enter to resume\n' 'it'\''s $odd · 1.2MB · ~/work'"));
    }

    // codex-sessions.test.ts: manifest and placeholder preserve engine (the placeholder half).
    #[test]
    fn placeholder_preserves_the_codex_engine() {
        let id = "12345678-1234-1234-1234-123456789abc";
        let s = PlaceholderSpec {
            engine: Some(Engine::Codex),
            session_id: id.into(),
            name: "cx".into(),
            dir: "/scratch".into(),
            record_file: "/record".into(),
            ..Default::default()
        };
        assert_eq!(placeholder_claude_line(&s), format!("codex 'resume' '-C' '/scratch' '{id}'"));
    }

    #[test]
    fn accepts_bash_and_zsh_refuses_fish_and_cmd() {
        let sh = |c: &str, posix: bool| shell_can_host_placeholder(&TabShell { command: c.into(), posix });
        assert!(sh("/bin/zsh", true));
        assert!(sh("C:\\Program Files\\Git\\bin\\bash.exe", true));
        assert!(!sh("/opt/homebrew/bin/fish", true));
        assert!(sh("cmd.exe", false));
    }

    /// A placeholder shell as `ps -Aww` prints it.
    fn ph_row(pid: u32, id: &str) -> ProcRow {
        ProcRow {
            pid,
            ppid: 1,
            command: format!(r"/bin/zsh -l -i -c true cctabs-suspended {id}; printf '\n  ⏸ cctabs suspended — %s' 'x'; read cctabs_wake"),
            ..Default::default()
        }
    }
    fn row(pid: u32, ppid: u32, command: &str) -> ProcRow {
        ProcRow { pid, ppid, command: command.into(), ..Default::default() }
    }

    #[test]
    fn finds_a_waiting_placeholder_by_the_session_in_its_argv() {
        assert_eq!(placeholder_sessions(&[ph_row(100, ID)]).get(ID), Some(&PlaceholderProc { pid: 100, woken: false }));
    }

    #[test]
    fn reads_a_placeholder_with_a_claude_beneath_it_as_woken() {
        let rows = vec![ph_row(100, ID), row(101, 100, &format!("claude --resume {ID} --name x"))];
        assert!(placeholder_sessions(&rows).get(ID).unwrap().woken);
    }

    #[test]
    fn ignores_a_claude_whose_argv_merely_mentions_the_tag_and_unrelated_shells() {
        let rows = vec![row(5, 1, &format!("claude -p \"what is true cctabs-suspended {ID}\"")), row(6, 1, "/bin/zsh -l -i")];
        assert_eq!(placeholder_sessions(&rows).len(), 0);
    }

    fn rec() -> SuspendRecord {
        SuspendRecord {
            session_id: ID.into(),
            name: "alpha".into(),
            tab_id: Some("t1".into()),
            dir: "/d".into(),
            suspended_at: "2026-09-23T00:00:00Z".into(),
            ..Default::default()
        }
    }
    fn tab() -> SuspendTab {
        SuspendTab { tab_id: "t1".into(), name: "alpha".into(), ..Default::default() }
    }
    fn waiting(pid: u32) -> HashMap<String, PlaceholderProc> {
        HashMap::from([(ID.to_string(), PlaceholderProc { pid, woken: false })])
    }

    #[test]
    fn ties_a_tab_to_its_record_by_tab_id_confirmed_by_a_waiting_placeholder() {
        let ph = placeholder_sessions(&[ph_row(100, ID)]);
        let m = match_suspended_tabs(&[SuspendTab { shell_pid: Some(100), shell_alive: Some(true), ..tab() }], &[rec()], Some(&ph), |_| false);
        assert_eq!(m["t1"].via, SuspendVia::Registry);
        assert!(!m["t1"].dormant);
    }

    #[test]
    fn re_finds_a_record_by_name_after_a_tabby_restart_changed_every_tab_id() {
        let m = match_suspended_tabs(
            &[SuspendTab { tab_id: "new-id".into(), ..tab() }],
            &[SuspendRecord { tab_id: Some("old-id".into()), ..rec() }],
            Some(&waiting(7)),
            |_| false,
        );
        assert_eq!(m["new-id"].via, SuspendVia::RegistryName);
    }

    #[test]
    fn does_not_match_by_name_when_two_tabs_share_it() {
        let tabs = [SuspendTab { tab_id: "a".into(), ..tab() }, SuspendTab { tab_id: "b".into(), ..tab() }];
        assert_eq!(match_suspended_tabs(&tabs, &[SuspendRecord { tab_id: Some("gone".into()), ..rec() }], None, |_| false).len(), 0);
    }

    #[test]
    fn does_not_re_home_a_record_whose_own_tab_is_still_present() {
        let tabs = [SuspendTab { name: "other".into(), ..tab() }, SuspendTab { tab_id: "t2".into(), ..tab() }];
        let m = match_suspended_tabs(&tabs, &[rec()], Some(&waiting(1)), |_| false);
        assert!(!m.contains_key("t2"));
    }

    #[test]
    fn finds_a_placeholder_from_the_process_alone_when_the_tab_shell_is_one() {
        let ph = placeholder_sessions(&[ph_row(100, ID2)]);
        let m = match_suspended_tabs(&[SuspendTab { shell_pid: Some(100), cwd: Some("/c".into()), ..tab() }], &[], Some(&ph), |_| false);
        assert_eq!(m["t1"].via, SuspendVia::Process);
        assert_eq!(m["t1"].record.session_id, ID2);
    }

    #[test]
    fn reports_awake_once_claude_runs_even_with_the_record_still_on_disk() {
        let empty = HashMap::new();
        assert_eq!(match_suspended_tabs(&[SuspendTab { claude_running: true, ..tab() }], &[rec()], Some(&empty), |_| false).len(), 0);
        let woken = HashMap::from([(ID.to_string(), PlaceholderProc { pid: 1, woken: true })]);
        assert_eq!(match_suspended_tabs(&[tab()], &[rec()], Some(&woken), |_| false).len(), 0);
    }

    #[test]
    fn calls_a_registered_tab_with_no_placeholder_process_and_no_live_shell_dormant() {
        let empty = HashMap::new();
        let m = match_suspended_tabs(&[SuspendTab { shell_alive: Some(false), ..tab() }], &[rec()], Some(&empty), |_| false);
        assert!(m["t1"].dormant);
    }

    #[test]
    fn drops_a_registry_entry_contradicted_by_a_live_non_placeholder_shell() {
        let empty = HashMap::new();
        let t = SuspendTab { shell_pid: Some(9), shell_alive: Some(true), ..tab() };
        assert_eq!(match_suspended_tabs(&[t], &[rec()], Some(&empty), |_| false).len(), 0);
    }

    #[test]
    fn only_reads_the_screen_when_there_is_neither_a_record_nor_a_process_table() {
        let mut asked: Vec<String> = Vec::new();
        let empty = HashMap::new();
        match_suspended_tabs(&[tab()], &[rec()], Some(&empty), |id| {
            asked.push(id.to_string());
            true
        });
        assert!(asked.is_empty());
        let m = match_suspended_tabs(&[SuspendTab { tab_id: "x".into(), name: "x".into(), ..tab() }], &[], None, |id| {
            asked.push(id.to_string());
            true
        });
        assert_eq!(asked, vec!["x"]);
        assert_eq!(m["x"].via, SuspendVia::Marker);
        assert_eq!(m["x"].record.session_id, "");
    }

    #[test]
    fn round_trips_records_one_file_per_session() {
        let (_g, dir) = tmp("cctabs-susp-");
        write_record(&rec(), Some(&dir)).unwrap();
        write_record(&SuspendRecord { session_id: ID2.into(), name: "beta".into(), ..rec() }, Some(&dir)).unwrap();
        let mut names: Vec<String> = read_records(Some(&dir)).into_iter().map(|r| r.name).collect();
        names.sort();
        assert_eq!(names, vec!["alpha", "beta"]);
        let mut files: Vec<String> = fs::read_dir(&dir).unwrap().flatten().map(|e| e.file_name().to_string_lossy().to_string()).collect();
        files.sort();
        let mut want = vec![format!("{ID2}.json"), format!("{ID}.json")];
        want.sort();
        assert_eq!(files, want);
        remove_record(ID, Some(&dir));
        assert_eq!(read_records(Some(&dir)).into_iter().map(|r| r.name).collect::<Vec<_>>(), vec!["beta"]);
    }

    #[test]
    fn skips_malformed_files_rather_than_failing_the_whole_registry() {
        let (_g, dir) = tmp("cctabs-susp-");
        write_record(&rec(), Some(&dir)).unwrap();
        fs::write(pjoin(&dir, "junk.json"), "{not json").unwrap();
        fs::write(pjoin(&dir, "other.json"), r#"{"sessionId":"../../etc","name":"x"}"#).unwrap();
        assert_eq!(read_records(Some(&dir)).into_iter().map(|r| r.session_id).collect::<Vec<_>>(), vec![ID]);
    }

    #[test]
    fn refuses_a_non_uuid_session_id_as_a_filename() {
        assert!(record_path("../../etc/passwd", Some("/r")).is_err());
    }

    #[test]
    fn writes_the_record_as_the_ts_did() {
        let (_g, dir) = tmp("cctabs-susp-");
        write_record(&SuspendRecord { color: Some(None), ..rec() }, Some(&dir)).unwrap();
        let text = fs::read_to_string(record_path(ID, Some(&dir)).unwrap()).unwrap();
        assert_eq!(
            text,
            format!("{{\n  \"sessionId\": \"{ID}\",\n  \"name\": \"alpha\",\n  \"tabId\": \"t1\",\n  \"dir\": \"/d\",\n  \"color\": null,\n  \"suspendedAt\": \"2026-09-23T00:00:00Z\"\n}}\n")
        );
        assert_eq!(read_records(Some(&dir))[0].color, Some(None));
    }
}
