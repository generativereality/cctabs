//! Port of `src/core/terminal.ts`: terminal detection and unsupported-terminal messaging.
//!
//! Also home to [`run_captured`], the `spawnSync` / `execFile` the terminal drivers (Tabby's curl, Orca's and Herdr's
//! CLIs) share: a child process with its output captured and an optional time limit.

use std::io::{Read, Write};
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

use crate::core::herdr::herdr_server_responds;
use crate::core::herdr_app::herdr_app_responds;
use crate::core::orca::orca_runtime_responds;
use crate::core::tabby::{tabby_host, tabby_port};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum KnownTerminal {
    Wave,
    Tabby,
    Orca,
    Herdr,
    /// The Herdr desktop app (herdr-core, `hc`), a separate program from Herdr TUI.
    HerdrApp,
    Iterm2,
    Ghostty,
    Warp,
    Kitty,
    Vscode,
    Hyper,
    Alacritty,
    AppleTerminal,
    Unknown,
}

const ALL_TERMINALS: [KnownTerminal; 14] = [
    KnownTerminal::Wave,
    KnownTerminal::Tabby,
    KnownTerminal::Orca,
    KnownTerminal::Herdr,
    KnownTerminal::HerdrApp,
    KnownTerminal::Iterm2,
    KnownTerminal::Ghostty,
    KnownTerminal::Warp,
    KnownTerminal::Kitty,
    KnownTerminal::Vscode,
    KnownTerminal::Hyper,
    KnownTerminal::Alacritty,
    KnownTerminal::AppleTerminal,
    KnownTerminal::Unknown,
];

impl KnownTerminal {
    /// The TS string value.
    pub fn as_str(&self) -> &'static str {
        match self {
            KnownTerminal::Wave => "wave",
            KnownTerminal::Tabby => "tabby",
            KnownTerminal::Orca => "orca",
            KnownTerminal::Herdr => "herdr",
            KnownTerminal::HerdrApp => "herdr-app",
            KnownTerminal::Iterm2 => "iterm2",
            KnownTerminal::Ghostty => "ghostty",
            KnownTerminal::Warp => "warp",
            KnownTerminal::Kitty => "kitty",
            KnownTerminal::Vscode => "vscode",
            KnownTerminal::Hyper => "hyper",
            KnownTerminal::Alacritty => "alacritty",
            KnownTerminal::AppleTerminal => "apple-terminal",
            KnownTerminal::Unknown => "unknown",
        }
    }

    pub fn parse(v: &str) -> Option<KnownTerminal> {
        ALL_TERMINALS.iter().copied().find(|t| t.as_str() == v)
    }

    /// How messages name it.
    pub fn display_name(&self) -> &'static str {
        match self {
            KnownTerminal::Wave => "Wave Terminal",
            KnownTerminal::Tabby => "Tabby",
            KnownTerminal::Orca => "Orca",
            KnownTerminal::Herdr => "Herdr TUI",
            KnownTerminal::HerdrApp => "Herdr app",
            KnownTerminal::Iterm2 => "iTerm2",
            KnownTerminal::Ghostty => "Ghostty",
            KnownTerminal::Warp => "Warp",
            KnownTerminal::Kitty => "Kitty",
            KnownTerminal::Vscode => "VS Code terminal",
            KnownTerminal::Hyper => "Hyper",
            KnownTerminal::Alacritty => "Alacritty",
            KnownTerminal::AppleTerminal => "Terminal.app",
            KnownTerminal::Unknown => "an unrecognised terminal",
        }
    }
}

fn env(key: &str) -> Option<String> {
    std::env::var(key).ok()
}

/// JS truthiness of an env var: set and non-empty.
fn env_set(key: &str) -> bool {
    env(key).map(|v| !v.is_empty()).unwrap_or(false)
}

pub fn detect_terminal() -> KnownTerminal {
    // Explicit override wins over env sniffing. Essential over SSH, where the parent terminal never exported
    // TERM_PROGRAM into our session even though a real, reachable terminal (e.g. Tabby with the cctabs plugin) is
    // running on this host. CCTABS_TERMINAL is the documented name; CCTABS_BACKEND is accepted as an alias for people
    // who think in "backend" terms.
    let over = env("CCTABS_TERMINAL").or_else(|| env("CCTABS_BACKEND")).unwrap_or_default().trim().to_lowercase();
    if !over.is_empty() {
        if let Some(t) = KnownTerminal::parse(&over) {
            return t;
        }
    }

    let prog = env("TERM_PROGRAM").unwrap_or_default();
    let term = env("TERM").unwrap_or_default();

    // TERM_PROGRAM is set by the actual parent terminal at shell startup. Check Tabby first because WAVETERM_JWT can
    // leak into Tabby child shells when Tabby was launched from a Wave session (`open -a Tabby`), and we want the
    // *current* terminal to win.
    // Herdr is a multiplexer that runs inside another terminal and sets TERM_PROGRAM=herdr in its panes: the
    // innermost terminal is the one with the tabs cctabs drives.
    if prog == "herdr" {
        return KnownTerminal::Herdr;
    }
    if prog == "Tabby" {
        return KnownTerminal::Tabby;
    }
    // Orca exports TERM_PROGRAM=Orca into every pane. Checked right after Tabby and before Wave for the same reason:
    // the terminal we are in wins over variables leaked from one we were launched from.
    if prog == "Orca" {
        return KnownTerminal::Orca;
    }
    // The Herdr app is a separate program from Herdr TUI: its terminals live in herdr-core (`hc`), which presents
    // itself as Ghostty and exports HC_TERMINAL_ID. Ahead of HERDR_ENV, which leaks in when the core was started from a
    // TUI pane.
    if prog == "ghostty" && env_set("HC_TERMINAL_ID") {
        return KnownTerminal::HerdrApp;
    }
    // A program in a Herdr pane that reset TERM_PROGRAM still has HERDR_ENV.
    if env("HERDR_ENV").as_deref() == Some("1") {
        return KnownTerminal::Herdr;
    }

    // Wave is still *detected* even though its adapter was removed in 0.5.0 — recognising it is what lets
    // require_adapter() explain that support was withdrawn instead of reporting "an unrecognised terminal".
    if env_set("WAVETERM_JWT") {
        return KnownTerminal::Wave;
    }

    if prog == "iTerm.app" {
        return KnownTerminal::Iterm2;
    }
    if prog == "ghostty" || env_set("GHOSTTY_RESOURCES_DIR") {
        return KnownTerminal::Ghostty;
    }
    if prog == "WarpTerminal" {
        return KnownTerminal::Warp;
    }
    if prog == "vscode" {
        return KnownTerminal::Vscode;
    }
    if prog == "Hyper" {
        return KnownTerminal::Hyper;
    }
    if prog == "Apple_Terminal" {
        return KnownTerminal::AppleTerminal;
    }
    if term == "xterm-kitty" || env_set("KITTY_WINDOW_ID") {
        return KnownTerminal::Kitty;
    }
    if term == "alacritty" {
        return KnownTerminal::Alacritty;
    }

    KnownTerminal::Unknown
}

/// Like [`detect_terminal`] but, when env sniffing yields `Unknown`, probes the Tabby cctabs plugin on this host and
/// resolves to `Tabby` if it answers.
///
/// The probe only fires in the unknown case — a session with a recognised TERM_PROGRAM (or an explicit
/// CCTABS_TERMINAL override) never pays for the network round-trip. This is the path that lets `ssh host 'cctabs …'`
/// drive a running Tabby: over SSH TERM_PROGRAM is empty, but the plugin is still listening on 127.0.0.1:3300.
/// Synchronous (a short curl); keep it out of hot loops.
pub fn resolve_terminal() -> KnownTerminal {
    let t = detect_terminal();
    if t != KnownTerminal::Unknown {
        return t;
    }
    if tabby_plugin_responds() {
        return KnownTerminal::Tabby;
    }
    // Orca next: an SSH session into a Mac running Orca has no TERM_PROGRAM either, and its runtime answers
    // `orca status` locally.
    if orca_runtime_responds() {
        return KnownTerminal::Orca;
    }
    // Then Herdr: its server answers `herdr workspace list` (the default session, or the one HERDR_SESSION names).
    if herdr_server_responds() {
        return KnownTerminal::Herdr;
    }
    // Last the Herdr app: its open window answers `herdr-app status`. Not `hc`, which would start a core to answer.
    if herdr_app_responds() {
        KnownTerminal::HerdrApp
    } else {
        KnownTerminal::Unknown
    }
}

/// True if the Tabby cctabs plugin answers /api/health with `{ok:true}`.
pub fn tabby_plugin_responds() -> bool {
    let url = format!("http://{}:{}/api/health", tabby_host(), tabby_port());
    let r = run_captured("curl", &["-fsS", "--max-time", "2", &url], None, None);
    if r.status != Some(0) || r.stdout.is_empty() {
        return false;
    }
    match serde_json::from_str::<serde_json::Value>(&r.stdout) {
        Ok(v) => js_truthy(v.get("ok").unwrap_or(&serde_json::Value::Null)),
        Err(_) => false,
    }
}

/// JS `Boolean(v)` for a JSON value.
pub(crate) fn js_truthy(v: &serde_json::Value) -> bool {
    use serde_json::Value;
    match v {
        Value::Null => false,
        Value::Bool(b) => *b,
        Value::Number(n) => n.as_f64().map(|f| f != 0.0 && !f.is_nan()).unwrap_or(true),
        Value::String(s) => !s.is_empty(),
        Value::Array(_) | Value::Object(_) => true,
    }
}

/// Where someone who is stuck can ask.
pub const ASK_URL: &str = "https://github.com/generativereality/cctabs/issues/new";

/// How to get Tabby on this computer.
pub fn get_tabby() -> &'static str {
    if cfg!(target_os = "macos") {
        "brew install --cask tabby   (or download it from https://tabby.sh)"
    } else {
        "download it from https://tabby.sh"
    }
}

pub fn print_unsupported_terminal_error(terminal: KnownTerminal) {
    eprintln!("{}", unsupported_terminal_lines(terminal).join("\n"));
}

fn unsupported_terminal_lines(terminal: KnownTerminal) -> Vec<String> {
    let name = terminal.display_name();
    let repo = "https://github.com/generativereality/cctabs";

    let mut lines: Vec<String> = vec![
        String::new(),
        "  cctabs requires Tabby, Orca, Herdr TUI or the Herdr app.".into(),
        format!("  You appear to be running in: {name}"),
        String::new(),
    ];
    lines.extend([
        "  Option 1 — Switch to a supported terminal:".into(),
        format!("    Tabby: {}", get_tabby()),
        "           cctabs install-tabby-plugin   # run this from inside a Tabby tab".into(),
        "    Orca:  https://onorca.dev — nothing to install on the cctabs side".into(),
        "    Herdr TUI: https://herdr.dev/tui — runs inside the terminal you have; nothing to install on the cctabs side".into(),
        "    Herdr app: https://herdr.dev — the desktop app; nothing to install on the cctabs side".into(),
        "    https://cctabs.com/guide/getting-started".into(),
        format!("    Stuck? Ask at {ASK_URL}"),
        String::new(),
    ]);
    // Without a name there is no adapter to ask for.
    if terminal == KnownTerminal::Unknown {
        return lines;
    }
    lines.extend([
        format!("  Option 2 — Add {name} support (one adapter file, PRs welcome):"),
        format!("    git clone {repo}"),
        "    cd cctabs".into(),
        format!("    claude   # ask Claude to implement the {name} adapter"),
        String::new(),
        "    Claude will find crates/cctabs/src/core/herdr.rs, use it as the reference".into(),
        format!("    implementation, create crates/cctabs/src/core/{},", adapter_file_name(terminal)),
        "    wire it up, and open a PR — all in one session.".into(),
        String::new(),
    ]);
    lines
}

/// Wave gets its own message rather than falling into the generic unsupported-terminal path: Wave *was* supported
/// through 0.4.x, so a user hitting this is more likely to be an existing user whose setup just stopped working than
/// someone picking a terminal for the first time. Say plainly that support was withdrawn, and why, so it doesn't read
/// as a bug.
pub fn print_wave_withdrawn_error() {
    let lines = [
        "",
        "  cctabs no longer supports Wave Terminal.",
        "",
        "  Wave support was withdrawn in 0.5.0. It had degraded to the point",
        "  where tabs would open but the Claude session inside them often never",
        "  started, and diagnosing that cost more than the backend was worth.",
        "  Tabby is the supported terminal and is where the work goes now.",
        "",
        "  Switch to Tabby:",
        "    brew install --cask tabby",
        "    cctabs install-tabby-plugin   # run this from inside a Tabby tab",
        "    https://cctabs.com/guide/getting-started",
        "",
        "  Your Claude sessions are not tied to the terminal — they live in",
        "  ~/.claude/projects. Once Tabby is running, `cctabs restore` will",
        "  reopen them by name.",
        "",
    ];

    eprintln!("{}", lines.join("\n"));
}

fn adapter_file_name(terminal: KnownTerminal) -> String {
    if terminal == KnownTerminal::Unknown {
        return "<terminal>.rs".into();
    }
    format!("{}.rs", terminal.as_str().replace('-', "_"))
}

// ---- running a child process (spawnSync / execFile) ----

/// What a child process did.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct RunOutput {
    pub stdout: String,
    pub stderr: String,
    /// The exit code; `None` when it was killed, timed out or never started.
    pub status: Option<i32>,
    /// Why it never started or was stopped, as Node's `spawnSync` error message words it
    /// (`spawnSync orca ENOENT`, `spawnSync orca ETIMEDOUT`).
    pub error: Option<String>,
    /// The error's code (`ENOENT`, `ETIMEDOUT`), for `execFile`-style reporting.
    pub error_code: Option<String>,
}

/// How long a child may take to go once it is killed, and its pipes to close.
const KILL_GRACE: Duration = Duration::from_millis(500);

/// Run `bin args`, capturing stdout and stderr, with `input` on stdin (or none) and an optional time limit after which
/// the child is killed (`spawnSync`'s `timeout`). One that even a kill doesn't end (stuck in the kernel) is left behind.
pub fn run_captured(bin: &str, args: &[&str], input: Option<&str>, timeout: Option<Duration>) -> RunOutput {
    let mut cmd = Command::new(bin);
    cmd.args(args).stdout(Stdio::piped()).stderr(Stdio::piped());
    cmd.stdin(if input.is_some() { Stdio::piped() } else { Stdio::null() });
    let mut child = match cmd.spawn() {
        Ok(c) => c,
        Err(e) => {
            let code = if e.kind() == std::io::ErrorKind::NotFound { "ENOENT".to_string() } else { e.to_string() };
            return RunOutput { error: Some(format!("spawnSync {bin} {code}")), error_code: Some(code), ..Default::default() };
        }
    };
    if let Some(text) = input {
        if let Some(mut stdin) = child.stdin.take() {
            let text = text.to_string();
            // A writer thread, so a child that doesn't read its stdin can't block us.
            std::thread::spawn(move || {
                let _ = stdin.write_all(text.as_bytes());
            });
        }
    }
    let mut out_pipe = child.stdout.take();
    let mut err_pipe = child.stderr.take();
    let (out_tx, out_rx) = std::sync::mpsc::channel();
    let (err_tx, err_rx) = std::sync::mpsc::channel();
    std::thread::spawn(move || {
        let mut b = Vec::new();
        if let Some(p) = out_pipe.as_mut() {
            let _ = p.read_to_end(&mut b);
        }
        let _ = out_tx.send(b);
    });
    std::thread::spawn(move || {
        let mut b = Vec::new();
        if let Some(p) = err_pipe.as_mut() {
            let _ = p.read_to_end(&mut b);
        }
        let _ = err_tx.send(b);
    });
    let deadline = timeout.map(|t| Instant::now() + t);
    let mut timed_out = false;
    let status = loop {
        match child.try_wait() {
            Ok(Some(s)) => break Some(s),
            Ok(None) => {}
            Err(_) => break None,
        }
        if let Some(d) = deadline {
            if Instant::now() >= d {
                let _ = child.kill();
                let reap_by = Instant::now() + KILL_GRACE;
                while matches!(child.try_wait(), Ok(None)) && Instant::now() < reap_by {
                    std::thread::sleep(Duration::from_millis(5));
                }
                timed_out = true;
                break None;
            }
        }
        std::thread::sleep(Duration::from_millis(5));
    };
    let read = |rx: std::sync::mpsc::Receiver<Vec<u8>>| {
        let b = if timed_out { rx.recv_timeout(KILL_GRACE).unwrap_or_default() } else { rx.recv().unwrap_or_default() };
        String::from_utf8_lossy(&b).into_owned()
    };
    let (stdout, stderr) = (read(out_rx), read(err_rx));
    let mut r = RunOutput { stdout, stderr, status: status.and_then(|s| s.code()), ..Default::default() };
    if timed_out {
        r.error = Some(format!("spawnSync {bin} ETIMEDOUT"));
        r.error_code = Some("ETIMEDOUT".into());
    }
    r
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use std::sync::{Mutex, MutexGuard};

    /// Tests that set terminal env vars take this, so they don't race.
    pub(crate) static ENV: Mutex<()> = Mutex::new(());

    // Env keys detect_terminal()/resolve_terminal() read. We snapshot + wipe them before each test so the host's real
    // terminal doesn't leak into assertions.
    const ENV_KEYS: [&str; 14] = [
        "HC_TERMINAL_ID",
        "HERDR_ENV",
        "HERDR_SESSION",
        "CCTABS_HERDR_BIN",
        "CCTABS_HERDR_APP_BIN",
        "CCTABS_TERMINAL",
        "CCTABS_BACKEND",
        "TERM_PROGRAM",
        "TERM",
        "WAVETERM_JWT",
        "GHOSTTY_RESOURCES_DIR",
        "KITTY_WINDOW_ID",
        "CCTABS_TABBY_HOST",
        "CCTABS_TABBY_PORT",
    ];

    struct Env {
        saved: Vec<(&'static str, Option<String>)>,
        _lock: MutexGuard<'static, ()>,
    }
    impl Env {
        fn clean() -> Env {
            let lock = ENV.lock().unwrap_or_else(|e| e.into_inner());
            let saved = ENV_KEYS.iter().map(|k| (*k, std::env::var(k).ok())).collect();
            for k in ENV_KEYS {
                std::env::remove_var(k);
            }
            Env { saved, _lock: lock }
        }
        fn set(&self, k: &str, v: &str) {
            std::env::set_var(k, v);
        }
    }
    impl Drop for Env {
        fn drop(&mut self) {
            for (k, v) in &self.saved {
                match v {
                    Some(v) => std::env::set_var(k, v),
                    None => std::env::remove_var(k),
                }
            }
        }
    }

    // detectTerminal override
    #[test]
    fn honours_cctabs_terminal_before_any_env_sniffing() {
        let e = Env::clean();
        e.set("TERM_PROGRAM", "iTerm.app");
        e.set("CCTABS_TERMINAL", "tabby");
        assert_eq!(detect_terminal(), KnownTerminal::Tabby);
    }

    #[test]
    fn accepts_cctabs_backend_as_an_alias() {
        let e = Env::clean();
        e.set("CCTABS_BACKEND", "tabby");
        assert_eq!(detect_terminal(), KnownTerminal::Tabby);
    }

    // Wave's adapter was removed in 0.5.0, but detection deliberately survives it: require_adapter() needs to tell a
    // Wave user that support was *withdrawn* rather than report "an unrecognised terminal", which would read as a bug.
    #[test]
    fn still_recognises_wave_so_the_withdrawal_message_can_be_specific() {
        let e = Env::clean();
        e.set("WAVETERM_JWT", "stub-jwt");
        assert_eq!(detect_terminal(), KnownTerminal::Wave);
    }

    #[test]
    fn is_case_and_whitespace_insensitive() {
        let e = Env::clean();
        e.set("CCTABS_TERMINAL", "  Tabby  ");
        assert_eq!(detect_terminal(), KnownTerminal::Tabby);
    }

    #[test]
    fn ignores_an_unrecognised_override_value_and_falls_back_to_sniffing() {
        let e = Env::clean();
        e.set("CCTABS_TERMINAL", "nonsense");
        e.set("TERM_PROGRAM", "iTerm.app");
        assert_eq!(detect_terminal(), KnownTerminal::Iterm2);
    }

    #[test]
    fn detects_orca_from_term_program() {
        let e = Env::clean();
        e.set("TERM_PROGRAM", "Orca");
        assert_eq!(detect_terminal(), KnownTerminal::Orca);
    }

    #[test]
    fn detects_herdr_from_term_program_ahead_of_the_terminal_it_runs_inside() {
        let e = Env::clean();
        e.set("TERM_PROGRAM", "herdr");
        assert_eq!(detect_terminal(), KnownTerminal::Herdr);
    }

    #[test]
    fn detects_herdr_from_herdr_env_when_a_program_reset_term_program() {
        let e = Env::clean();
        e.set("HERDR_ENV", "1");
        assert_eq!(detect_terminal(), KnownTerminal::Herdr);
    }

    #[test]
    fn tells_the_herdr_app_from_ghostty_and_from_herdr_tui() {
        let e = Env::clean();
        e.set("TERM_PROGRAM", "ghostty");
        assert_eq!(detect_terminal(), KnownTerminal::Ghostty);
        // herdr-core's terminals say ghostty and carry their own address.
        e.set("HC_TERMINAL_ID", "t3");
        assert_eq!(detect_terminal(), KnownTerminal::HerdrApp);
        e.set("HERDR_ENV", "1"); // leaked from the pane the core was started in
        assert_eq!(detect_terminal(), KnownTerminal::HerdrApp);
        // Herdr TUI, or Tabby, opened from one of the app's terminals is still itself.
        e.set("TERM_PROGRAM", "herdr");
        assert_eq!(detect_terminal(), KnownTerminal::Herdr);
        e.set("TERM_PROGRAM", "Tabby");
        assert_eq!(detect_terminal(), KnownTerminal::Tabby);
    }

    #[test]
    fn unsupported_message_names_both_herdrs() {
        let other = unsupported_terminal_lines(KnownTerminal::Iterm2).join("\n");
        assert!(other.contains("Tabby, Orca, Herdr TUI or the Herdr app"));
        assert!(other.contains("https://herdr.dev/tui"));
        assert!(other.contains("https://herdr.dev — the desktop app"));
        assert!(other.contains("crates/cctabs/src/core/iterm2.rs"));
        let unknown = unsupported_terminal_lines(KnownTerminal::Unknown).join("\n");
        assert!(unknown.contains(ASK_URL) && !unknown.contains("Option 2"), "{unknown}");
    }

    #[test]
    fn returns_unknown_when_nothing_identifies_the_terminal() {
        let _e = Env::clean();
        assert_eq!(detect_terminal(), KnownTerminal::Unknown);
    }

    // resolveTerminal probe fallback
    #[test]
    fn does_not_probe_when_the_terminal_is_already_known() {
        let e = Env::clean();
        e.set("TERM_PROGRAM", "Tabby");
        // Point the probe at a dead port; a known terminal must not depend on it.
        e.set("CCTABS_TABBY_PORT", "59999");
        assert_eq!(resolve_terminal(), KnownTerminal::Tabby);
    }

    #[test]
    fn stays_unknown_when_unrecognised_and_no_plugin_answers() {
        let e = Env::clean();
        e.set("CCTABS_TABBY_PORT", "59999"); // nothing listening here
        let orca_saved = std::env::var("CCTABS_ORCA_BIN").ok();
        e.set("CCTABS_ORCA_BIN", "/nonexistent/orca"); // and no Orca runtime either
        e.set("CCTABS_HERDR_BIN", "/nonexistent/herdr"); // nor a Herdr server
        e.set("CCTABS_HERDR_APP_BIN", "/nonexistent/herdr-app"); // nor the Herdr app
        let r = resolve_terminal();
        match orca_saved {
            Some(v) => std::env::set_var("CCTABS_ORCA_BIN", v),
            None => std::env::remove_var("CCTABS_ORCA_BIN"),
        }
        assert_eq!(r, KnownTerminal::Unknown);
    }

    #[test]
    fn run_captured_reports_a_missing_program_and_a_timeout_as_node_does() {
        let r = run_captured("/nonexistent/prog", &[], None, None);
        assert_eq!(r.error.as_deref(), Some("spawnSync /nonexistent/prog ENOENT"));
        if cfg!(unix) {
            let r = run_captured("sleep", &["5"], None, Some(Duration::from_millis(100)));
            assert_eq!(r.error_code.as_deref(), Some("ETIMEDOUT"));
            // A grandchild still holds the pipes after the kill: give up all the same.
            let t = Instant::now();
            let r = run_captured("sh", &["-c", "sleep 20 & wait"], None, Some(Duration::from_millis(100)));
            assert_eq!(r.error_code.as_deref(), Some("ETIMEDOUT"));
            assert!(t.elapsed() < Duration::from_secs(10), "waited {:?} for a killed program", t.elapsed());
            let r = run_captured("cat", &[], Some("hi"), Some(Duration::from_secs(5)));
            assert_eq!((r.stdout.as_str(), r.status), ("hi", Some(0)));
        }
    }
}
