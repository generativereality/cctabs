//! Port of `src/commands/doctor.ts`: run environment checks.
//!
//! Not 1:1, on purpose:
//! - The TS checked that a login+interactive shell finds `node`, because the CLI ran on Node inside the tabs it
//!   spawned (and plugin MCPs shelled out to `npx`). cctabs is a native binary now, so the check asks the question
//!   that is still true: the session in a new tab runs `cctabs` (the skill, `cctabs whoami`, …), so the spawned
//!   shell must find `cctabs`. `claude`/`codex` keep their own check below.
//! - The header shows `cctabs <version>` where it showed `node <version>`.
//! - The saved-fleet time is printed as en-US `toLocaleString()` would (`12/14/2026, 3:04:05 PM`, with a plain space
//!   before AM/PM); the TS output followed the machine's locale.

use std::collections::HashSet;
use std::path::Path;
use std::time::Duration;

use serde_json::Value;

use crate::cli::{Arg, Command, Ctx, VERSION};
use crate::core::codex::Engine;
use crate::core::config_dirs::list_claude_config_dirs;
use crate::core::engine::launch_engine;
use crate::core::fleet_state::{pending_reason_text, read_pending};
use crate::core::herdr::{herdr_bin, herdr_server_responds};
use crate::core::herdr_app::{hc_bin, herdr_app_responds};
use crate::core::orca::{orca_bin_path, orca_runtime_responds};
use crate::core::shell::{find_git_bash, platform_name, resolve_tab_shell};
use crate::core::tabby_plugin_dir::manual_install_snippet;
use crate::core::terminal::{detect_terminal, resolve_terminal, run_captured, KnownTerminal, RunOutput};
use crate::core::version_check::is_newer;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CheckStatus {
    Ok,
    Warn,
    Fail,
    Skip,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CheckResult {
    pub name: String,
    pub status: CheckStatus,
    pub detail: Option<String>,
    pub hint: Option<String>,
}

impl CheckResult {
    fn new(name: impl Into<String>, status: CheckStatus, detail: Option<String>, hint: Option<String>) -> Self {
        CheckResult { name: name.into(), status, detail, hint }
    }
}

fn glyph(s: CheckStatus) -> &'static str {
    match s {
        CheckStatus::Ok => "✔",
        CheckStatus::Warn => "⚠",
        CheckStatus::Fail => "✘",
        CheckStatus::Skip => "–",
    }
}

fn print_result(r: &CheckResult) {
    let detail = r.detail.as_deref().filter(|d| !d.is_empty()).map(|d| format!(" — {d}")).unwrap_or_default();
    println!("  {}  {}{}", glyph(r.status), r.name, detail);
    if let Some(h) = r.hint.as_deref().filter(|h| !h.is_empty()) {
        println!("       ↳ {h}");
    }
}

fn spawn(cmd: &str, args: &[&str], timeout_ms: Option<u64>) -> RunOutput {
    run_captured(cmd, args, None, timeout_ms.map(Duration::from_millis))
}

// ---------------------------------------------------------------------------
// Individual checks
// ---------------------------------------------------------------------------

fn check_terminal(terminal: KnownTerminal, note: Option<&str>) -> CheckResult {
    if matches!(terminal, KnownTerminal::Tabby | KnownTerminal::Orca | KnownTerminal::Herdr | KnownTerminal::HerdrApp) {
        let detail = match note {
            Some(n) if !n.is_empty() => format!("{} ({n})", terminal.as_str()),
            _ => terminal.as_str().to_string(),
        };
        return CheckResult::new("Terminal", CheckStatus::Ok, Some(detail), None);
    }
    if terminal == KnownTerminal::Wave {
        return CheckResult::new(
            "Terminal",
            CheckStatus::Fail,
            Some("wave — support withdrawn in 0.5.0".into()),
            Some(
                "Switch to Tabby: `brew install --cask tabby`, then run `cctabs install-tabby-plugin` from inside a Tabby tab. Your Claude sessions are unaffected — `cctabs restore` reopens them by name."
                    .into(),
            ),
        );
    }
    CheckResult::new(
        "Terminal",
        CheckStatus::Fail,
        Some(if terminal == KnownTerminal::Unknown { "unrecognised".into() } else { terminal.as_str().into() }),
        Some(
            "cctabs supports Tabby, Orca, Herdr TUI and the Herdr app. Switch to one, or set CCTABS_TERMINAL=tabby|orca|herdr|herdr-app (e.g. over SSH) if one is running on this host."
                .into(),
        ),
    )
}

/// Orca needs nothing of ours, only its runtime up and its CLI on PATH.
fn check_orca_runtime() -> CheckResult {
    let name = "Orca runtime";
    let r = spawn(&orca_bin_path(), &["status", "--json"], Some(10_000));
    if r.error.is_some() {
        return CheckResult::new(name, CheckStatus::Fail, Some("`orca` is not on PATH".into()), Some("Orca keeps its CLI in the app (macOS: /Applications/Orca.app/Contents/Resources/bin; Windows: %LOCALAPPDATA%\\Programs\\orca\\resources\\bin). Point CCTABS_ORCA_BIN at it if Orca is installed elsewhere.".into()));
    }
    let start = || Some("Start it with `orca open`.".to_string());
    let Ok(v) = serde_json::from_str::<Value>(&r.stdout) else {
        return CheckResult::new(name, CheckStatus::Fail, Some("no answer from `orca status`".into()), start());
    };
    let st = v.get("result").and_then(|x| x.get("runtime")).filter(|x| !x.is_null());
    let field = |k: &str| st.and_then(|s| s.get(k)).and_then(Value::as_str).map(String::from);
    if st.and_then(|s| s.get("reachable")).is_some_and(crate::core::terminal::js_truthy) {
        let version = field("appVersion").unwrap_or_else(|| "?".into());
        let state = field("state").unwrap_or_else(|| "ready".into());
        return CheckResult::new(name, CheckStatus::Ok, Some(format!("Orca {version} ({state})")), None);
    }
    let state = field("state").unwrap_or_else(|| "unknown".into());
    CheckResult::new(name, CheckStatus::Fail, Some(format!("not reachable ({state})")), start())
}

/// Herdr needs nothing of ours, only its server up and its CLI on PATH.
/// The Herdr app needs nothing of ours: its core answers reads, its open window opens and renames tabs.
fn check_herdr_app() -> Vec<CheckResult> {
    let core = match hc_bin() {
        Some(bin) => {
            let r = spawn(&bin, &["--version"], Some(5000));
            CheckResult::new("herdr-core", CheckStatus::Ok, Some(format!("{} ({bin})", r.stdout.trim())), None)
        }
        None => CheckResult::new("herdr-core", CheckStatus::Fail, Some("`hc` was not found".into()), Some("The Herdr app installs it: open the app once, or see https://herdr.dev. CCTABS_HC_BIN names one elsewhere.".into())),
    };
    let window = if herdr_app_responds() {
        CheckResult::new("Herdr app window", CheckStatus::Ok, Some("answers".into()), None)
    } else {
        CheckResult::new(
            "Herdr app window",
            CheckStatus::Warn,
            Some("no answer from `herdr-app status`".into()),
            Some("Open the Herdr app. Without its window cctabs can read tabs and send to them, but not open, rename or reorder them.".into()),
        )
    };
    vec![core, window]
}

fn check_herdr_server() -> CheckResult {
    let name = "Herdr server";
    let v = spawn(&herdr_bin(&|k| std::env::var(k).ok()), &["--version"], Some(10_000));
    if v.error.is_some() {
        return CheckResult::new(name, CheckStatus::Fail, Some("`herdr` is not on PATH".into()), Some("Install Herdr TUI from https://herdr.dev/tui (the Herdr app is a separate program), or point CCTABS_HERDR_BIN at it.".into()));
    }
    let trimmed = v.stdout.trim();
    let version = match trimmed.strip_prefix("herdr") {
        Some(rest) => rest.trim_start(),
        None => trimmed,
    };
    if herdr_server_responds() {
        let session = std::env::var("HERDR_SESSION").ok().filter(|s| !s.is_empty()).map(|s| format!(" (session {s})")).unwrap_or_default();
        let version = if version.is_empty() { "?" } else { version };
        return CheckResult::new(name, CheckStatus::Ok, Some(format!("Herdr {version}{session}")), None);
    }
    CheckResult::new(name, CheckStatus::Fail, Some("no server answers".into()), Some("Start it by running `herdr`, or set HERDR_SESSION to the named session you use.".into()))
}

struct TabbyHealth {
    ok: bool,
    version: Option<String>,
    error: Option<String>,
}

fn probe_tabby_plugin(host: &str, port: &str) -> TabbyHealth {
    let url = format!("http://{host}:{port}/api/health");
    let r = spawn("curl", &["-fsS", "--max-time", "3", &url], None);
    if r.status != Some(0) || r.stdout.is_empty() {
        let stderr = r.stderr.trim();
        let error = if stderr.is_empty() {
            format!("exit {}", r.status.map(|s| s.to_string()).unwrap_or_else(|| "null".into()))
        } else {
            stderr.to_string()
        };
        return TabbyHealth { ok: false, version: None, error: Some(error) };
    }
    match serde_json::from_str::<Value>(&r.stdout) {
        Ok(v) => TabbyHealth {
            ok: v.get("ok").is_some_and(crate::core::terminal::js_truthy),
            version: v.get("version").and_then(Value::as_str).map(String::from),
            error: None,
        },
        Err(_) => TabbyHealth { ok: false, version: None, error: Some("non-JSON response".into()) },
    }
}

/// en-US `Date.prototype.toLocaleString()`: `12/14/2026, 3:04:05 PM`, in local time. The ISO text itself when it
/// does not parse (the TS printed `Invalid Date`).
fn locale_string(iso: &str) -> String {
    match chrono::DateTime::parse_from_rfc3339(iso) {
        Ok(t) => t.with_timezone(&chrono::Local).format("%-m/%-d/%Y, %-I:%M:%S %p").to_string(),
        Err(_) => "Invalid Date".into(),
    }
}

/// A fleet saved by restart-tabby / prepare-reboot that hasn't been restored yet.
fn check_pending_restore() -> Option<CheckResult> {
    let p = read_pending(None)?;
    Some(CheckResult::new(
        "Saved fleet waiting to be restored",
        CheckStatus::Warn,
        Some(format!("{} session(s), saved {} before {}", p.sessions, locale_string(&p.saved_at), pending_reason_text(p.reason))),
        Some("cctabs restore --pending".into()),
    ))
}

/// `Number(env ?? '3300')` as JS prints it.
fn tabby_port_text() -> String {
    let raw = std::env::var("CCTABS_TABBY_PORT").unwrap_or_else(|_| "3300".into());
    let t = raw.trim();
    if t.is_empty() {
        return "0".into();
    }
    match t.parse::<f64>() {
        Ok(n) if n.is_finite() && n.fract() == 0.0 => format!("{}", n as i64),
        Ok(n) if n.is_finite() => format!("{n}"),
        _ => "NaN".into(),
    }
}

fn check_tabby_plugin() -> CheckResult {
    let name = "Tabby cctabs plugin";
    let host = std::env::var("CCTABS_TABBY_HOST").unwrap_or_else(|_| "127.0.0.1".into());
    let port = tabby_port_text();
    let health = probe_tabby_plugin(&host, &port);
    if health.ok {
        return CheckResult::new(name, CheckStatus::Ok, Some(format!("{host}:{port}, version {}", health.version.as_deref().unwrap_or("unknown"))), None);
    }
    let snippet = manual_install_snippet().unwrap_or_else(|e| e.to_string());
    CheckResult::new(
        name,
        CheckStatus::Fail,
        Some(format!("{host}:{port} unreachable ({})", health.error.as_deref().unwrap_or("unknown"))),
        Some(format!(
            "Run `cctabs install-tabby-plugin` from inside a Tabby tab — it npm-installs the plugin and reopens Tabby. Or do it by hand: `{snippet}`, then quit + reopen Tabby."
        )),
    )
}

/// The answer a `-l -i -c 'command -v x'` probe printed. Last line, not first: a login+interactive shell can print its
/// own banner before the command runs (macOS Terminal's "Restored session: …" is one), and the first line then
/// reports that banner as the path.
pub fn last_line(stdout: &str) -> String {
    stdout.trim().split('\n').map(|l| l.trim()).filter(|l| !l.is_empty()).last().unwrap_or("").to_string()
}

/// Probe whether `cctabs` is findable in a freshly spawned shell — the canonical symptom of the macOS PATH-sourcing
/// bug. Spawning `<shell> -l -i -c 'command -v cctabs'` simulates the same login + interactive shell init
/// (/etc/zprofile → path_helper, then ~/.zshrc) that cctabs uses when it opens new tabs. The session in a new tab
/// drives cctabs itself (`cctabs whoami`, the skill's commands), so if this fails those calls fail from inside the
/// tab. The flags must match open_session.rs to keep the doctor honest.
fn check_spawned_shell_path() -> CheckResult {
    // Probe the shell a tab would ACTUALLY get. Hardcoding zsh made this check dishonest on Windows twice over: it
    // reported `spawnSync zsh ENOENT` on a machine with a perfectly good Git Bash, and it said nothing about the shell
    // the spawn was really going to use.
    let shell = resolve_tab_shell();
    let args: &[&str] = if shell.posix { &["-l", "-i", "-c", "command -v cctabs"] } else { &["/c", "where cctabs"] };
    let r = spawn(&shell.command, args, Some(5000));
    if r.status == Some(0) && !r.stdout.trim().is_empty() {
        return CheckResult::new("Spawned shell PATH (cctabs findable)", CheckStatus::Ok, Some(format!("{} → {}", shell.command, last_line(&r.stdout))), None);
    }
    let why = r.error.clone().unwrap_or_else(|| r.stderr.trim().to_string());
    CheckResult::new(
        "Spawned shell PATH",
        CheckStatus::Warn,
        Some(format!("{}: {why}", shell.command)),
        Some(if shell.posix {
            "A login+interactive shell cannot find `cctabs`. Either cctabs is not installed where that shell looks, or PATH is broken. \
cctabs spawns tabs with `<shell> -l -i -c`, so on macOS both ~/.zprofile and ~/.zshrc are sourced — \
if your PATH-extending logic lives elsewhere (e.g. a sourced file that bails on non-interactive), \
move the `export PATH=...` lines into ~/.zshenv as a belt-and-braces fix."
                .into()
        } else {
            "No POSIX shell was found, so tabs will be spawned with cmd.exe. Install Git for Windows to get \
Git Bash (cctabs derives it from whatever `git` is on PATH), or set CCTABS_SHELL to the shell you want."
                .into()
        }),
    )
}

/// First hit for `cmd` on the CLI's own PATH, or `None`.
fn which_on_path(cmd: &str) -> Option<String> {
    let finder = if cfg!(windows) { "where" } else { "which" };
    let r = spawn(finder, &[cmd], Some(5000));
    if r.status != Some(0) {
        return None;
    }
    r.stdout.split('\n').map(|l| l.trim()).find(|l| !l.is_empty()).map(String::from)
}

/// Windows only, and deliberately not about cctabs.
///
/// cctabs does not need `bash` on PATH — `resolve_tab_shell()` derives Git Bash from `git`. **Claude Code does**, and
/// when it is missing Claude Code silently substitutes a PowerShell tool for its Bash tool. Nothing errors; a Bash
/// permission allowlist just quietly stops covering what the agent reaches for, and the person does not find out
/// until something they thought was allowed is refused, or something they thought was blocked is not.
///
/// This lives here because the doctor is the only thing that already knows where Git Bash is, so it can print the
/// exact directory to add instead of telling someone to go and find it.
pub const AGENT_BASH_CHECK: &str = "bash on PATH (Claude Code's Bash tool)";

/// Node's `path.win32.dirname`.
fn win32_dirname(p: &str) -> String {
    let is_sep = |c: char| c == '\\' || c == '/';
    // The root: `C:\`, `C:`, `\`.
    let bytes: Vec<char> = p.chars().collect();
    let root_len = if bytes.len() >= 2 && bytes[1] == ':' && bytes[0].is_ascii_alphabetic() {
        if bytes.len() >= 3 && is_sep(bytes[2]) {
            3
        } else {
            2
        }
    } else if bytes.first().is_some_and(|c| is_sep(*c)) {
        1
    } else {
        0
    };
    let body: String = bytes[root_len..].iter().collect();
    let body = body.trim_end_matches(is_sep);
    let root: String = bytes[..root_len].iter().collect();
    match body.rfind(is_sep) {
        Some(i) => format!("{root}{}", body[..i].trim_end_matches(is_sep)),
        None if root_len > 0 => root,
        None => ".".into(),
    }
}

/// Pure half of the check, so the message can be tested without a Windows machine (which is the only place it runs,
/// and the one place this repo's CI is not).
pub fn agent_bash_result(on_path: Option<&str>, git_bash: Option<&str>) -> CheckResult {
    let name = AGENT_BASH_CHECK;
    if let Some(p) = on_path.filter(|p| !p.is_empty()) {
        return CheckResult::new(name, CheckStatus::Ok, Some(p.into()), None);
    }

    let consequence = "Claude Code substitutes a PowerShell tool for its Bash tool, so a Bash allowlist stops covering what the agent runs.";

    let Some(git_bash) = git_bash.filter(|g| !g.is_empty()) else {
        return CheckResult::new(name, CheckStatus::Warn, Some("no bash found anywhere".into()), Some(format!("Install Git for Windows. Without a bash on PATH, {consequence}")));
    };
    CheckResult::new(
        name,
        CheckStatus::Warn,
        Some(format!("{git_bash} exists, but is not on PATH")),
        // win32 dirname, not the POSIX one: this only ever runs on Windows, and the POSIX dirname returns '.' for a
        // backslash path — which is how the test caught it.
        Some(format!(
            "{consequence} Add it: `setx PATH \"%PATH%;{}\"` (new terminals only). cctabs itself is unaffected — it derives this path from `git`.",
            win32_dirname(git_bash)
        )),
    )
}

fn check_agent_bash_on_path() -> CheckResult {
    agent_bash_result(which_on_path("bash").as_deref(), find_git_bash().as_deref())
}

/// The skill and the CLI reach people through two channels (the plugin marketplace and the release), so the skill
/// text Claude is reading can be several releases behind the binary it describes. On 2026-09-16 a driver read a 0.5.0
/// skill with no word about the trust dialog while the CLI was 0.5.3, and lost five tabs to the failure the newer text
/// documented. The skill used to carry an `ls` of the plugin cache for this; the doctor does it now.
pub const SKILL_VERSION_CHECK: &str = "cctabs skill (Claude Code plugin)";

/// Pure half: `in_use` is the plugin version Claude Code has installed, if any.
pub fn skill_version_result(in_use: Option<&str>, cli: &str) -> CheckResult {
    let name = SKILL_VERSION_CHECK;
    let Some(in_use) = in_use.filter(|v| !v.is_empty()) else {
        return CheckResult::new(
            name,
            CheckStatus::Skip,
            Some("not installed as a plugin".into()),
            Some("Optional: in Claude Code, `/plugins` → Marketplaces → add generativereality/plugins → install cctabs.".into()),
        );
    };
    if is_newer(cli, in_use) {
        return CheckResult::new(
            name,
            CheckStatus::Warn,
            Some(format!("skill {in_use}, CLI {cli}: the skill Claude reads is older than the CLI")),
            Some("In Claude Code: `/plugins` → Marketplaces → Update generativereality, then update cctabs. Until then prefer `cctabs <cmd> --help` where the two disagree.".into()),
        );
    }
    let detail = if in_use == cli { in_use.to_string() } else { format!("skill {in_use}, CLI {cli}") };
    CheckResult::new(name, CheckStatus::Ok, Some(detail), None)
}

/// Whether a plugin of this name carries the cctabs skill: `cctabs` itself, or a repackaged per-tool plugin named
/// `<prefix>-cctabs`, versioned the same way.
fn is_cctabs_plugin(name: &str) -> bool {
    name == "cctabs" || name.ends_with("-cctabs")
}

/// The plugins a config dir's settings.json switches off (`enabledPlugins` entries set to false). Claude Code keeps a
/// disabled plugin installed, so its record alone would make the check read a skill Claude does not load.
pub fn disabled_plugins(settings_json: &str) -> HashSet<String> {
    let Ok(Value::Object(d)) = serde_json::from_str::<Value>(settings_json) else { return HashSet::new() };
    match d.get("enabledPlugins") {
        Some(Value::Object(m)) => m.iter().filter(|(_, on)| **on == Value::Bool(false)).map(|(k, _)| k.clone()).collect(),
        _ => HashSet::new(),
    }
}

/// JS `key.slice(0, key.lastIndexOf('@'))` (no `@` drops the last character, as `slice(0, -1)` did).
fn plugin_name_of(key: &str) -> &str {
    match key.rfind('@') {
        Some(i) => &key[..i],
        None => match key.char_indices().last() {
            Some((i, _)) => &key[..i],
            None => "",
        },
    }
}

/// The installed plugin version, from Claude Code's own record of it. Newest across config dirs, because an account
/// profile can hold its own install. Plugins in `disabled` are skipped.
pub fn installed_plugin_version(installed_plugins_json: &str, disabled: &HashSet<String>) -> Option<String> {
    let Ok(Value::Object(d)) = serde_json::from_str::<Value>(installed_plugins_json) else { return None };
    let mut versions: Vec<String> = Vec::new();
    if let Some(Value::Object(plugins)) = d.get("plugins") {
        for (key, entries) in plugins {
            if !is_cctabs_plugin(plugin_name_of(key)) || disabled.contains(key) {
                continue;
            }
            match entries {
                Value::Array(list) => {
                    for e in list {
                        if let Some(v) = e.get("version").and_then(Value::as_str).filter(|v| !v.is_empty()) {
                            versions.push(v.to_string());
                        }
                    }
                }
                Value::Null => {}
                // `for (const e of <non-iterable>)` threw, and the catch answered undefined.
                _ => return None,
            }
        }
    }
    versions.into_iter().fold(None, |best, v| match best {
        None => Some(v),
        Some(b) if is_newer(&v, &b) => Some(v),
        Some(b) => Some(b),
    })
}

fn sorted_dir_names(dir: &Path) -> Option<Vec<String>> {
    let mut names: Vec<String> = std::fs::read_dir(dir).ok()?.flatten().map(|e| e.file_name().to_string_lossy().into_owned()).collect();
    names.sort();
    Some(names)
}

fn check_skill_version() -> CheckResult {
    let mut in_use: Option<String> = None;
    let dirs = list_claude_config_dirs();
    for dir in &dirs {
        let root = Path::new(&dir.root);
        let file = root.join("plugins").join("installed_plugins.json");
        if !file.exists() {
            continue;
        }
        let settings = root.join("settings.json");
        let disabled = std::fs::read_to_string(&settings).map(|s| disabled_plugins(&s)).unwrap_or_default();
        let v = std::fs::read_to_string(&file).ok().and_then(|s| installed_plugin_version(&s, &disabled));
        if let Some(v) = v {
            if in_use.as_deref().is_none_or(|cur| is_newer(&v, cur)) {
                in_use = Some(v);
            }
        }
    }
    // No record of the install, but the cache has one: the newest cached copy.
    if in_use.is_none() {
        for dir in &dirs {
            let cache = Path::new(&dir.root).join("plugins").join("cache");
            let Some(marketplaces) = sorted_dir_names(&cache) else { continue };
            for marketplace in marketplaces {
                // A stray file, not a marketplace directory: nothing to list.
                let Some(plugins) = sorted_dir_names(&cache.join(&marketplace)) else { continue };
                for plugin in plugins.into_iter().filter(|p| is_cctabs_plugin(p)) {
                    let Some(versions) = sorted_dir_names(&cache.join(&marketplace).join(&plugin)) else { continue };
                    for v in versions {
                        if in_use.as_deref().is_none_or(|cur| is_newer(&v, cur)) {
                            in_use = Some(v);
                        }
                    }
                }
            }
        }
    }
    skill_version_result(in_use.as_deref(), VERSION)
}

/// Whether the tab's shell can find `claude`. cctabs launches `claude` inside the spawned shell, so this is the
/// difference between a tab that starts a session and a tab that opens on an error — and on Windows the installer does
/// not add itself to PATH, so `claude` being absent is the expected state rather than a failed install. Probed in the
/// shell a tab actually gets, not this process's PATH, because those differ on Windows.
fn check_claude_in_spawned_shell(engine: Engine) -> CheckResult {
    let e = engine.as_str();
    let name = format!("{e} in the spawned shell");
    let shell = resolve_tab_shell();
    let probe = if shell.posix { format!("command -v {e}") } else { format!("where {e}") };
    let args: Vec<&str> = if shell.posix { vec!["-l", "-i", "-c", &probe] } else { vec!["/c", &probe] };
    let r = spawn(&shell.command, &args, Some(8000));
    if r.status == Some(0) && !r.stdout.trim().is_empty() {
        return CheckResult::new(name, CheckStatus::Ok, Some(last_line(&r.stdout)), None);
    }
    let hint = if engine == Engine::Codex {
        "Install Codex and sign in with `codex login`; make codex available in the tab shell."
    } else if cfg!(windows) {
        "On Windows the Claude Code installer does not put itself on PATH — the binary is usually there. Find it and add its directory to PATH. New tabs will open on a \"command not found\" until this resolves."
    } else {
        "New tabs will open on a \"command not found\". Install Claude Code, or add its directory to PATH in a file a login+interactive shell sources."
    };
    CheckResult::new(name, CheckStatus::Warn, Some(format!("{}: {e} not found", shell.command)), Some(hint.into()))
}

/// Node's `process.arch` for this build.
fn arch_name() -> &'static str {
    match std::env::consts::ARCH {
        "x86_64" => "x64",
        "aarch64" => "arm64",
        "x86" => "ia32",
        other => other,
    }
}

// ---------------------------------------------------------------------------
// Command
// ---------------------------------------------------------------------------

pub const COMMAND: Command = Command {
    name: "doctor",
    description: "Run environment checks (terminal detection, Tabby plugin reachability, spawned-shell PATH, whether the cctabs skill Claude reads is older than this CLI).",
    args: &[Arg::string("engine", "Engine to diagnose: claude or codex (defaults to caller).").short('e')],
    run,
};

fn env_set(key: &str) -> bool {
    std::env::var(key).is_ok_and(|v| !v.is_empty())
}

fn run(ctx: &Ctx) -> anyhow::Result<()> {
    let Some(engine) = launch_engine(ctx.str("engine"), None, None) else {
        anyhow::bail!("Unknown engine; use claude or codex");
    };
    // detect_terminal() is env-only; resolve_terminal() adds the plugin-probe fallback so an SSH session (empty
    // TERM_PROGRAM) whose Tabby plugin is reachable reports as usable Tabby rather than a hard ✘.
    let detected = detect_terminal();
    let terminal = resolve_terminal();
    let override_set = env_set("CCTABS_TERMINAL") || env_set("CCTABS_BACKEND");
    let drivable = matches!(terminal, KnownTerminal::Tabby | KnownTerminal::Orca | KnownTerminal::Herdr | KnownTerminal::HerdrApp);
    let terminal_note = if override_set && drivable {
        Some("via CCTABS_TERMINAL override".to_string())
    } else if detected == KnownTerminal::Unknown && terminal != KnownTerminal::Unknown {
        let via = match terminal {
            KnownTerminal::Orca => "`orca status`",
            KnownTerminal::Herdr => "`herdr workspace list`",
            KnownTerminal::HerdrApp => "`herdr-app status`",
            _ => "plugin probe",
        };
        Some(format!("via {via} — TERM_PROGRAM unset (SSH?)"))
    } else {
        None
    };

    let shell = resolve_tab_shell();
    println!("cctabs doctor — environment checks");
    println!(
        "  {} {} · cctabs {VERSION} · tab shell {}{}",
        platform_name(),
        arch_name(),
        shell.command,
        if shell.posix { "" } else { " (non-POSIX)" }
    );
    println!("{}", "─".repeat(40));

    let mut results: Vec<CheckResult> = Vec::new();

    results.push(check_terminal(terminal, terminal_note.as_deref()));
    // Both answering is a real setup (measured on this repo's own Mac): the probe order picks Tabby, and that should
    // be visible rather than a surprise.
    if detected == KnownTerminal::Unknown && !override_set && terminal == KnownTerminal::Tabby && orca_runtime_responds() {
        results.push(CheckResult::new(
            "Terminal choice",
            CheckStatus::Warn,
            Some("Tabby and Orca are both running here; cctabs is driving Tabby".into()),
            Some("To drive Orca instead, set CCTABS_TERMINAL=orca.".into()),
        ));
    }

    // Useful regardless of terminal: the session in every cctabs-spawned tab runs `cctabs` itself.
    results.push(check_spawned_shell_path());
    results.push(check_claude_in_spawned_shell(engine));
    if engine == Engine::Codex {
        let args: &[&str] = if shell.posix { &["-l", "-i", "-c", "codex login status"] } else { &["/c", "codex login status"] };
        let login = spawn(&shell.command, args, Some(15_000));
        let ok = login.status == Some(0);
        results.push(CheckResult::new(
            "Codex sign-in",
            if ok { CheckStatus::Ok } else { CheckStatus::Warn },
            Some(if ok { "Codex reports signed in" } else { "Sign in with codex login" }.into()),
            None,
        ));
    }

    // Windows only: cctabs works without this, Claude Code does not.
    if cfg!(windows) && engine == Engine::Claude {
        results.push(check_agent_bash_on_path());
    }

    if engine == Engine::Claude {
        results.push(check_skill_version());
    }

    match terminal {
        KnownTerminal::Tabby => results.push(check_tabby_plugin()),
        KnownTerminal::Orca => results.push(check_orca_runtime()),
        KnownTerminal::Herdr => results.push(check_herdr_server()),
        KnownTerminal::HerdrApp => results.extend(check_herdr_app()),
        _ => {}
    }
    if let Some(pending) = check_pending_restore() {
        results.push(pending);
    }

    for r in &results {
        print_result(r);
    }

    if results.iter().any(|r| r.status == CheckStatus::Fail) {
        std::process::exit(1);
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn none() -> HashSet<String> {
        HashSet::new()
    }

    // ---- agentBashResult ----

    #[test]
    fn passes_when_bash_is_already_on_path() {
        let r = agent_bash_result(Some("C:\\Program Files\\Git\\bin\\bash.exe"), None);
        assert_eq!(r.status, CheckStatus::Ok);
        assert_eq!(r.name, AGENT_BASH_CHECK);
        assert!(r.hint.is_none());
    }

    // The whole point of the check: cctabs works, Claude Code quietly does not, so the hint has to name the
    // consequence AND the exact directory to add.
    #[test]
    fn names_the_directory_to_add_when_git_bash_exists_but_is_not_on_path() {
        let r = agent_bash_result(None, Some("C:\\Program Files\\Git\\bin\\bash.exe"));
        assert_eq!(r.status, CheckStatus::Warn);
        assert!(r.detail.as_deref().unwrap().contains("not on PATH"));
        let hint = r.hint.unwrap();
        assert!(hint.contains("C:\\Program Files\\Git\\bin"));
        assert!(hint.contains("setx PATH"));
        assert!(hint.contains("Bash allowlist"));
    }

    #[test]
    fn tells_you_to_install_git_when_there_is_no_bash_at_all() {
        let r = agent_bash_result(None, None);
        assert_eq!(r.status, CheckStatus::Warn);
        let hint = r.hint.unwrap();
        assert!(hint.contains("Install Git for Windows"));
        assert!(!hint.contains("setx"));
    }

    #[test]
    fn never_reports_failure_cctabs_itself_is_unaffected() {
        for r in [agent_bash_result(None, None), agent_bash_result(None, Some("C:\\Git\\bin\\bash.exe"))] {
            assert_ne!(r.status, CheckStatus::Fail);
        }
    }

    #[test]
    fn win32_dirname_matches_node() {
        assert_eq!(win32_dirname("C:\\Program Files\\Git\\bin\\bash.exe"), "C:\\Program Files\\Git\\bin");
        assert_eq!(win32_dirname("C:\\bash.exe"), "C:\\");
        assert_eq!(win32_dirname("C:/Git/bin/bash.exe"), "C:/Git/bin");
    }

    // ---- lastLine ----

    // Seen on macOS Terminal: the login shell's banner arrived first and the check reported "Restored session: …" as
    // where claude lives.
    #[test]
    fn skips_a_banner_the_login_shell_printed_before_the_answer() {
        assert_eq!(last_line("Restored session: Wed 23 Sep 2026\n/Users/x/.local/bin/claude\n"), "/Users/x/.local/bin/claude");
    }

    #[test]
    fn handles_crlf_and_a_bare_answer() {
        assert_eq!(last_line("C:\\Git\\bin\\bash.exe\r\n"), "C:\\Git\\bin\\bash.exe");
    }

    // ---- skillVersionResult ----

    // The case the check exists for: Claude reads a skill releases behind the CLI.
    #[test]
    fn warns_when_the_skill_is_older_than_the_cli_and_says_how_to_update() {
        let r = skill_version_result(Some("0.5.0"), "0.7.2");
        assert_eq!(r.status, CheckStatus::Warn);
        assert!(r.detail.as_deref().unwrap().contains("0.5.0"));
        assert!(r.hint.as_deref().unwrap().contains("Update generativereality"));
    }

    #[test]
    fn passes_when_they_match_or_the_skill_is_ahead() {
        assert_eq!(skill_version_result(Some("0.7.2"), "0.7.2").status, CheckStatus::Ok);
        assert_eq!(skill_version_result(Some("0.7.3"), "0.7.2").status, CheckStatus::Ok);
    }

    #[test]
    fn compares_numerically_not_as_text() {
        assert_eq!(skill_version_result(Some("0.5.9"), "0.5.10").status, CheckStatus::Warn);
    }

    #[test]
    fn skips_without_failing_when_the_plugin_is_not_installed() {
        assert_eq!(skill_version_result(None, "0.7.2").status, CheckStatus::Skip);
    }

    // ---- disabledPlugins ----

    #[test]
    fn lists_the_plugins_set_to_false_and_nothing_for_a_broken_file() {
        let d = disabled_plugins(&json!({ "enabledPlugins": { "a@x": false, "b@x": true } }).to_string());
        assert_eq!(d.into_iter().collect::<Vec<_>>(), vec!["a@x".to_string()]);
        assert_eq!(disabled_plugins("{").len(), 0);
    }

    // ---- installedPluginVersion ----

    #[test]
    fn reads_the_cctabs_entry_from_installed_plugins_json() {
        let j = json!({
            "version": 2,
            "plugins": {
                "other@x": [{ "version": "9.9.9" }],
                "cctabs@generativereality": [{ "scope": "user", "version": "0.7.1" }, { "scope": "project", "version": "0.6.0" }],
            },
        })
        .to_string();
        assert_eq!(installed_plugin_version(&j, &none()).as_deref(), Some("0.7.1"));
    }

    // A disabled plugin stays installed; Claude does not read its skill.
    #[test]
    fn skips_a_plugin_that_settings_json_disables() {
        let j = json!({
            "plugins": {
                "cctabs@generativereality": [{ "version": "0.7.2" }],
                "acme-tools-cctabs@acme": [{ "version": "1.2.2" }],
            },
        })
        .to_string();
        let disabled = disabled_plugins(&json!({ "enabledPlugins": { "cctabs@generativereality": false, "acme-tools-cctabs@acme": true } }).to_string());
        assert_eq!(installed_plugin_version(&j, &disabled).as_deref(), Some("1.2.2"));
        let disabled = disabled_plugins(&json!({ "enabledPlugins": { "acme-tools-cctabs@acme": false } }).to_string());
        assert_eq!(installed_plugin_version(&j, &disabled).as_deref(), Some("0.7.2"));
    }

    #[test]
    fn reads_a_repackaged_per_tool_plugin_named_prefix_cctabs() {
        let j = json!({ "plugins": { "acme-tools@acme": [{ "version": "0.1.4" }], "acme-tools-cctabs@acme": [{ "version": "1.2.2" }] } }).to_string();
        assert_eq!(installed_plugin_version(&j, &none()).as_deref(), Some("1.2.2"));
    }

    #[test]
    fn is_undefined_for_no_install_or_a_broken_file() {
        assert_eq!(installed_plugin_version(r#"{"plugins":{}}"#, &none()), None);
        assert_eq!(installed_plugin_version("nope", &none()), None);
    }

    // ---- not in the TS tests: the Rust-only pieces ----

    #[test]
    fn declares_engine_with_short_e() {
        let argv: Vec<String> = vec!["doctor".into(), "-e".into(), "codex".into()];
        match crate::cli::parse("doctor", COMMAND.args, &argv) {
            crate::cli::Parsed::Run(ctx) => assert_eq!(ctx.str("engine"), Some("codex")),
            other => panic!("{other:?}"),
        }
    }

    #[test]
    fn locale_string_is_en_us_shaped() {
        let s = locale_string("2026-12-14T15:04:05.000Z");
        assert!(regex::Regex::new(r"^\d{1,2}/\d{1,2}/2026, \d{1,2}:\d{2}:\d{2} (AM|PM)$").unwrap().is_match(&s), "{s}");
        assert_eq!(locale_string("nope"), "Invalid Date");
    }
}
