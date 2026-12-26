//! Port of `src/core/fleet-state.ts`.
//!
//! A fleet saved for a restart, and the restart itself, minus the I/O.
//!
//! Two flows share this: `cctabs restart-tabby` (save, close, quit Tabby, reopen it, restore) and `cctabs
//! prepare-reboot` (save and close, then the user reboots and runs `cctabs restore --pending`). What they have in
//! common is a **pending restore**: a saved manifest plus a marker saying it is waiting, so whatever runs next — a
//! restore tab the worker opens, or the user after a reboot — knows there is a fleet to bring back without being told
//! the path.
//!
//! Each rule here is something the hand-run version of this got wrong on 2026-10-15: a manifest of 0 entries reported
//! as saved, a retry loop that nearly overwrote the good save, and closes that had to be done by tab id.

use std::collections::HashSet;
use std::fs;
use std::process::{Command, Stdio};
use std::sync::LazyLock;
use std::time::{Duration, Instant};

use chrono::{Datelike, NaiveDateTime, Timelike};
use regex::Regex;
use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::core::claude_procs::ProcRow;
use crate::core::config::home_dir;
use crate::core::loop_timers::WaitingLoop;
use crate::core::session::pjoin;

/// Where saved fleets live: `CCTABS_FLEET_DIR`, default `~/.config/cctabs/fleet`.
pub fn fleet_dir() -> String {
    std::env::var("CCTABS_FLEET_DIR")
        .ok()
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| home_dir().join(".config").join("cctabs").join("fleet").to_string_lossy().to_string())
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum PendingReason {
    /// Also what a marker with no (or an unknown) reason reads as: the TS fell through to "a Tabby restart".
    #[default]
    TabbyRestart,
    OrcaRestart,
    Reboot,
}

/// "a reboot" / "a Tabby restart" / "an Orca restart", for messages.
pub fn pending_reason_text(reason: PendingReason) -> &'static str {
    match reason {
        PendingReason::Reboot => "a reboot",
        PendingReason::OrcaRestart => "an Orca restart",
        PendingReason::TabbyRestart => "a Tabby restart",
    }
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PendingRestore {
    /// Absolute path of the saved manifest.
    pub manifest: String,
    /// ISO time it was saved.
    pub saved_at: String,
    #[serde(default)]
    pub reason: PendingReason,
    /// Sessions in the manifest.
    #[serde(default)]
    pub sessions: u64,
    /// Passed to `restore --suspend-older-than` when the restore runs.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub suspend_older_than: Option<String>,
    /// Tabs that had no Claude session, so cannot come back. Named for the report.
    #[serde(default)]
    pub no_session: Vec<String>,
    /// `/loop` timers the sessions were waiting on, to be set again once they are back.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub loops: Vec<WaitingLoop>,
}

fn dir_or_default(dir: Option<&str>) -> String {
    dir.map(str::to_string).unwrap_or_else(fleet_dir)
}

pub fn pending_path(dir: Option<&str>) -> String {
    pjoin(&dir_or_default(dir), "pending-restore.json")
}

/// The pending restore, or `None` when there is none or the marker is damaged.
pub fn read_pending(dir: Option<&str>) -> Option<PendingRestore> {
    let text = fs::read_to_string(pending_path(dir)).ok()?;
    let v: Value = serde_json::from_str(&text).ok()?;
    if !v.get("manifest").is_some_and(Value::is_string) || !v.get("savedAt").is_some_and(Value::is_string) {
        return None;
    }
    serde_json::from_value(v).ok()
}

/// Atomic: a reader never sees half a marker.
pub fn write_pending(p: &PendingRestore, dir: Option<&str>) -> anyhow::Result<()> {
    let dir = dir_or_default(dir);
    fs::create_dir_all(&dir)?;
    let file = pending_path(Some(&dir));
    let tmp = format!("{file}.{}.tmp", std::process::id());
    fs::write(&tmp, serde_json::to_string_pretty(p)? + "\n")?;
    fs::rename(&tmp, &file)?;
    Ok(())
}

pub fn clear_pending(dir: Option<&str>) {
    // Already gone is fine.
    let _ = fs::remove_file(pending_path(dir));
}

/// A new, never-overwritten path for a save: `manifest-YYYYMMDD-HHMMSS.json`. `now` is local wall-clock time
/// (`Local::now().naive_local()`).
pub fn stamped_manifest_path(now: &NaiveDateTime, dir: Option<&str>) -> String {
    let stamp = format!(
        "{:04}{:02}{:02}-{:02}{:02}{:02}",
        now.year(),
        now.month(),
        now.day(),
        now.hour(),
        now.minute(),
        now.second()
    );
    pjoin(&dir_or_default(dir), &format!("manifest-{stamp}.json"))
}

/// Is a capture complete enough to close tabs on? Pure. `Err` carries the message to show.
///
/// The capture must have seen exactly the tabs the terminal has right after it: a different set means tabs opened or
/// closed mid-capture, or a read came back short. And it must have errors-free entries — a manifest restore can't act
/// on (two tabs sharing a name, say). Either way nothing is closed.
pub fn check_capture<S: AsRef<str>>(captured_tab_ids: &[S], live_tab_ids: &[S], errors: &[S]) -> Result<(), String> {
    let captured: HashSet<&str> = captured_tab_ids.iter().map(AsRef::as_ref).collect();
    let live: HashSet<&str> = live_tab_ids.iter().map(AsRef::as_ref).collect();
    let missed = live.iter().filter(|t| !captured.contains(*t)).count();
    let gone = captured.iter().filter(|t| !live.contains(*t)).count();
    if missed > 0 || gone > 0 {
        return Err(format!(
            "The tab list changed while saving ({missed} tab(s) not captured, {gone} gone since). \
             Nothing was closed. Run it again once tabs have stopped opening and closing."
        ));
    }
    if !errors.is_empty() {
        let list: Vec<&str> = errors.iter().map(AsRef::as_ref).collect();
        return Err(format!("The saved fleet would not restore cleanly, so nothing was closed:\n  {}", list.join("\n  ")));
    }
    Ok(())
}

/// An entry that may name a session (a manifest entry).
pub trait HasSessionId {
    fn session_id(&self) -> Option<&str>;
}

/// The entries a restart brings back: only those with a session. Pure.
///
/// In a manifest, an entry with no session means "start a fresh Claude here". Right for a hand-written manifest, wrong
/// for a restart: a plain shell tab, or the tab that ran the restart, came back as a NEW Claude sitting at the
/// folder-trust dialog, right after the save had said it "won't come back" (measured on Windows, 2026-10-15).
pub fn restorable_entries<E: HasSessionId + Clone>(entries: &[E]) -> Vec<E> {
    entries.iter().filter(|e| e.session_id().is_some_and(|s| !s.is_empty())).cloned().collect()
}

/// The suspend age to restore with when the user gave none. Restoring a large fleet all at once is what pushed this
/// machine to load 575 with 96 Claudes; above 30 sessions, sessions idle for 3 days come back suspended (they wake on
/// Enter or `cctabs send`).
pub fn default_suspend_age(sessions: usize) -> Option<&'static str> {
    (sessions > 30).then_some("3d")
}

// ---- the terminal app as a process (Tabby, Orca) ----

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Platform {
    Darwin,
    Linux,
    Win32,
}

impl Platform {
    /// `process.platform` for this build.
    pub fn current() -> Platform {
        if cfg!(windows) {
            Platform::Win32
        } else if cfg!(target_os = "macos") {
            Platform::Darwin
        } else {
            Platform::Linux
        }
    }
}

/// A terminal app `restart-app` can quit and reopen.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RestartableApp {
    Tabby,
    Orca,
}

/// What differs between the apps, per platform. Pure data.
struct AppSpec {
    /// For messages, and the AppleScript application name on macOS.
    label: &'static str,
    /// The main binary inside the macOS bundle: `<label>.app/Contents/MacOS/<this>`.
    mac_binary: &'static str,
    /// The image name `tasklist` shows on Windows.
    win_image: &'static str,
    /// The first argv word on Linux.
    linux_binary: &'static str,
    /// Environment prefixes the app exports into its own terminals. They must not reach the relaunched app: started
    /// from inside one of its own panes it would inherit that pane's identity (Orca: `ORCA_TERMINAL_HANDLE`, its
    /// agent-hook token) and hand it to every new tab.
    own_env: Option<&'static str>,
}

fn spec(app: RestartableApp) -> AppSpec {
    match app {
        RestartableApp::Tabby => {
            AppSpec { label: "Tabby", mac_binary: "Tabby", win_image: "Tabby.exe", linux_binary: "tabby", own_env: None }
        }
        // Measured on macOS 2026-11-04: `/Applications/Orca.app/Contents/MacOS/Orca` with its helpers under
        // `--type=`, and terminals in a separate `Orca Terminal Host` daemon. The Windows image is checked in the
        // guest.
        RestartableApp::Orca => {
            AppSpec { label: "Orca", mac_binary: "Orca", win_image: "Orca.exe", linux_binary: "orca-ide", own_env: Some("ORCA_") }
        }
    }
}

pub fn app_label(app: RestartableApp) -> &'static str {
    spec(app).label
}

static HELPER_FLAG: LazyLock<Regex> = LazyLock::new(|| Regex::new("--type=").unwrap());

/// Pids of the app's MAIN process in a `ps` table. Pure.
///
/// Not "anything named Tabby": macOS helpers live at `…/Tabby Helper.app/…`, so a first-word match finds them too,
/// and Linux Electron helpers are the same binary run with `--type=…`. The same holds for Orca, which is also
/// Electron; its `Orca Terminal Host` daemon lives elsewhere and is not the app.
pub fn app_main_pids(app: RestartableApp, rows: &[ProcRow], platform: Platform) -> Vec<u32> {
    let a = spec(app);
    let mac = Regex::new(&format!(
        r"(^|/){}\.app/Contents/MacOS/{}(\s|$)",
        regex::escape(a.label),
        regex::escape(a.mac_binary)
    ))
    .unwrap();
    let other = Regex::new(&format!(r"(?i)(^|[/\\]){}(\.exe)?(\s|$)", regex::escape(a.linux_binary))).unwrap();
    rows.iter()
        .filter(|r| {
            let main = if platform == Platform::Darwin {
                mac.is_match(&r.command)
            } else {
                other.is_match(r.command.split(char::is_whitespace).next().unwrap_or(""))
            };
            main && !HELPER_FLAG.is_match(&r.command)
        })
        .map(|r| r.pid)
        .collect()
}

pub fn tabby_main_pids(rows: &[ProcRow], platform: Platform) -> Vec<u32> {
    app_main_pids(RestartableApp::Tabby, rows, platform)
}

/// Does `tasklist /FI "IMAGENAME eq <image>" /NH` show the app running? Pure.
pub fn tasklist_shows(app: RestartableApp, stdout: &str) -> bool {
    Regex::new(&format!(r"(?im)^\s*{}\s", regex::escape(spec(app).win_image))).unwrap().is_match(stdout)
}

pub fn tasklist_shows_tabby(stdout: &str) -> bool {
    tasklist_shows(RestartableApp::Tabby, stdout)
}

pub fn app_win_image(app: RestartableApp) -> &'static str {
    spec(app).win_image
}

/// A Windows process of the app's image name, as `Get-CimInstance Win32_Process` reports it.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct WinProc {
    pub pid: u32,
    pub ppid: Option<u32>,
    pub path: Option<String>,
    pub command: Option<String>,
}

static DAEMON_HOST: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"(?i)[\\/]daemon-host[^\\/]*[\\/]").unwrap());

/// The app's MAIN process among Windows processes of its image name. Pure.
///
/// An image name is not enough for Orca: its terminal daemon is also `Orca.exe`, run from
/// `%LOCALAPPDATA%\Orca\daemon-host-profiles\…` (measured 2026-11-04), and on macOS the daemon outlives the app — so
/// "any Orca.exe" would read as "still running" for ever, and killing by image would take the daemon too. The main
/// process is the one NOT under a daemon-host folder, without Electron's `--type=` helper flag, and not started by
/// another process of the same image — Orca also runs `Orca.exe <…>\parcel-watcher-process-entry.js` as a Node-mode
/// child, which has neither marker and no window to close.
pub fn win_main_procs(rows: &[WinProc]) -> Vec<WinProc> {
    let pids: HashSet<u32> = rows.iter().map(|r| r.pid).collect();
    rows.iter()
        .filter(|r| {
            !DAEMON_HOST.is_match(r.path.as_deref().unwrap_or(""))
                && !HELPER_FLAG.is_match(r.command.as_deref().unwrap_or(""))
                && !r.ppid.is_some_and(|p| pids.contains(&p))
        })
        .cloned()
        .collect()
}

/// How to quit and reopen an app.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AppLifecycle {
    pub quit: Vec<String>,
    pub open: Vec<String>,
}

fn strings(v: &[&str]) -> Vec<String> {
    v.iter().map(|s| s.to_string()).collect()
}

/// How to quit and reopen the app on a platform. `exe_path` is Windows' (and Linux's) way back.
pub fn app_lifecycle(app: RestartableApp, platform: Platform, exe_path: Option<&str>) -> AppLifecycle {
    let a = spec(app);
    match platform {
        // A normal quit, the same as Cmd+Q: the app saves its state and closes cleanly.
        Platform::Darwin => AppLifecycle {
            quit: strings(&["osascript", "-e", &format!("tell application \"{}\" to quit", a.label)]),
            open: strings(&["open", "-a", a.label]),
        },
        // No /F: ask the window to close, like clicking the X, rather than kill it.
        Platform::Win32 => AppLifecycle {
            quit: strings(&["taskkill", "/IM", a.win_image]),
            open: vec![exe_path.unwrap_or(a.win_image).to_string()],
        },
        Platform::Linux => AppLifecycle {
            quit: strings(&["pkill", "-TERM", "-x", a.linux_binary]),
            open: vec![exe_path.unwrap_or(a.linux_binary).to_string()],
        },
    }
}

pub fn tabby_lifecycle(platform: Platform, exe_path: Option<&str>) -> AppLifecycle {
    app_lifecycle(RestartableApp::Tabby, platform, exe_path)
}

/// Bring the app to the front (macOS). `open -a Tabby` from the detached restart worker does not: in take 2 of the
/// demo (2026-10-26) the reopened window came up behind another app's. Best effort, never fatal.
pub fn bring_app_to_front(app: RestartableApp, platform: Platform) {
    if platform != Platform::Darwin {
        return;
    }
    let script = format!("tell application \"{}\" to activate", spec(app).label);
    let Ok(mut child) =
        Command::new("osascript").args(["-e", &script]).stdin(Stdio::null()).stdout(Stdio::null()).stderr(Stdio::null()).spawn()
    else {
        return;
    };
    let deadline = Instant::now() + Duration::from_millis(5000);
    loop {
        match child.try_wait() {
            Ok(Some(_)) => return,
            Ok(None) if Instant::now() < deadline => std::thread::sleep(Duration::from_millis(20)),
            _ => {
                let _ = child.kill();
                let _ = child.wait();
                return;
            }
        }
    }
}

pub fn bring_tabby_to_front(platform: Platform) {
    bring_app_to_front(RestartableApp::Tabby, platform)
}

static CLAUDEISH: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"(?i)^(CLAUDE|ANTHROPIC_|CCTABS_)").unwrap());

/// The environment to start the app with, in order. Pure.
///
/// Never the caller's own. `restart-app` runs inside a Claude, and Claude Code gives the processes its tools run
/// CLAUDECODE, CLAUDE_CODE_SESSION_ID, its Remote Control session, a messaging socket and CLAUDE_CODE_CHILD_SESSION=1.
/// `open -a Tabby` passed all of that to the new Tabby (measured 2026-10-15, macOS), and Tabby passes its environment
/// to every tab: each Claude started there believed it was a sub-session and **saved no transcript** ("Transcript
/// saving is off — inherited CLAUDE_CODE_CHILD_SESSION marker"), and carried another session's id. A backend preset's
/// ANTHROPIC_BASE_URL would have pointed every tab at that backend.
///
/// macOS gets what the Dock would give it: a short allowlist. Elsewhere, where an allowlist would drop what the
/// platform needs (SystemRoot on Windows, DISPLAY and friends on Linux), Claude's and cctabs' own variables are
/// removed instead, plus the app's own (see `AppSpec::own_env`).
pub fn app_launch_env(app: RestartableApp, env: &[(String, String)], platform: Platform) -> Vec<(String, String)> {
    if platform == Platform::Darwin {
        const KEEP: [&str; 11] =
            ["HOME", "USER", "LOGNAME", "SHELL", "TMPDIR", "PATH", "LANG", "LC_ALL", "LC_CTYPE", "SSH_AUTH_SOCK", "__CF_USER_TEXT_ENCODING"];
        return KEEP
            .iter()
            .filter_map(|k| env.iter().find(|(name, _)| name == k).map(|(_, v)| (k.to_string(), v.clone())))
            .collect();
    }
    let own = spec(app).own_env;
    env.iter()
        .filter(|(k, _)| !CLAUDEISH.is_match(k) && !own.is_some_and(|p| k.starts_with(p)))
        .cloned()
        .collect()
}

pub fn tabby_launch_env(env: &[(String, String)], platform: Platform) -> Vec<(String, String)> {
    app_launch_env(RestartableApp::Tabby, env, platform)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::core::session::test_support::tmp;
    use std::collections::HashMap;

    #[test]
    fn accepts_a_capture_that_saw_exactly_the_tabs_the_terminal_has() {
        assert_eq!(check_capture(&["a", "b"], &["b", "a"], &[]), Ok(()));
    }
    #[test]
    fn refuses_when_a_read_came_back_short_the_0_entry_manifest_of_2026_10_15() {
        assert!(check_capture(&[], &["a", "b"], &[]).is_err());
    }
    #[test]
    fn refuses_when_tabs_changed_mid_capture() {
        assert!(check_capture(&["a", "gone"], &["a"], &[]).is_err());
    }
    #[test]
    fn refuses_a_fleet_that_would_not_restore_cleanly_and_says_why() {
        let r = check_capture(&["a"], &["a"], &["box: two tabs share this name"]);
        assert!(r.unwrap_err().contains("box: two tabs share this name"));
    }

    #[test]
    fn pending_marker_round_trips_clears_and_reads_damage_as_none() {
        let (_g, dir) = tmp("cctabs-fleet-");
        let p = PendingRestore {
            manifest: "/x/manifest.json".into(),
            saved_at: "2026-10-15T12:00:00.000Z".into(),
            reason: PendingReason::Reboot,
            sessions: 96,
            suspend_older_than: Some("3d".into()),
            no_session: vec!["OS default".into()],
            loops: vec![WaitingLoop { name: "watcher".into(), session_id: "s1".into(), due_at: 2, set_at: 1, prompt: "/loop /watch".into() }],
        };
        assert_eq!(read_pending(Some(&dir)), None);
        write_pending(&p, Some(&dir)).unwrap();
        assert_eq!(read_pending(Some(&dir)), Some(p));
        clear_pending(Some(&dir));
        assert_eq!(read_pending(Some(&dir)), None);
        fs::write(pending_path(Some(&dir)), r#"{"manifest":"#).unwrap();
        assert_eq!(read_pending(Some(&dir)), None);
    }

    #[test]
    fn stamped_manifest_path_is_dated_to_the_second() {
        let now = chrono::NaiveDate::from_ymd_opt(2026, 10, 15).unwrap().and_hms_opt(14, 31, 5).unwrap();
        assert_eq!(stamped_manifest_path(&now, Some("/d")), pjoin("/d", "manifest-20261015-143105.json"));
    }

    #[test]
    fn suspends_idle_sessions_only_for_a_large_fleet() {
        assert_eq!(default_suspend_age(96), Some("3d"));
        assert_eq!(default_suspend_age(30), None);
    }

    fn rows(cmds: &[&str]) -> Vec<ProcRow> {
        cmds.iter().enumerate().map(|(i, c)| ProcRow { pid: 100 + i as u32, ppid: 1, command: c.to_string(), ..Default::default() }).collect()
    }

    #[test]
    fn finds_the_macos_main_process_and_not_its_helpers() {
        // Real command lines from this machine: the helpers' path has a space in "Tabby Helper.app", so a first-word
        // match ends in ".../Tabby" too.
        let r = rows(&[
            "/Applications/Tabby.app/Contents/MacOS/Tabby",
            "/Applications/Tabby.app/Contents/Frameworks/Tabby Helper.app/Contents/MacOS/Tabby Helper --type=utility",
            "/Applications/Tabby.app/Contents/Frameworks/Tabby Helper (Renderer).app/Contents/MacOS/Tabby Helper (Renderer) --type=renderer",
            "/Applications/Tabby.app/Contents/Frameworks/Electron Framework.framework/Helpers/chrome_crashpad_handler",
            "vim /Users/x/notes/Tabby.md",
        ]);
        assert_eq!(tabby_main_pids(&r, Platform::Darwin), vec![100]);
    }

    #[test]
    fn finds_the_linux_main_process_and_not_the_electron_children() {
        let r = rows(&["/opt/Tabby/tabby", "/opt/Tabby/tabby --type=renderer --enable-sandbox", "grep tabby"]);
        assert_eq!(tabby_main_pids(&r, Platform::Linux), vec![100]);
    }

    #[test]
    fn reads_tasklist_output() {
        assert!(tasklist_shows_tabby("\r\nTabby.exe                    12345 Console                    1    210,000 K\r\n"));
        assert!(!tasklist_shows_tabby("INFO: No tasks are running which match the specified criteria.\r\n"));
    }

    #[test]
    fn quits_gracefully_everywhere_never_a_kill() {
        assert_eq!(tabby_lifecycle(Platform::Darwin, None).quit, vec!["osascript", "-e", "tell application \"Tabby\" to quit"]);
        assert!(!tabby_lifecycle(Platform::Win32, None).quit.contains(&"/F".to_string()));
        assert!(tabby_lifecycle(Platform::Linux, None).quit.contains(&"-TERM".to_string()));
    }

    #[test]
    fn reopens_windows_and_linux_from_the_path_the_running_tabby_had() {
        let exe = "C:\\\\Users\\\\x\\\\AppData\\\\Local\\\\Programs\\\\Tabby\\\\Tabby.exe";
        assert!(tabby_lifecycle(Platform::Win32, Some(exe)).open[0].contains("Tabby.exe"));
        assert_eq!(tabby_lifecycle(Platform::Darwin, None).open, vec!["open", "-a", "Tabby"]);
    }

    // What the worker had on 2026-10-15, inherited from the Claude that ran restart-tabby.
    fn leaked() -> Vec<(String, String)> {
        [
            ("HOME", "/Users/x"),
            ("USER", "x"),
            ("SHELL", "/bin/zsh"),
            ("PATH", "/usr/bin:/bin"),
            ("TMPDIR", "/tmp/"),
            ("CLAUDECODE", "1"),
            ("CLAUDE_CODE_CHILD_SESSION", "1"),
            ("CLAUDE_CODE_SESSION_ID", "a7829faa-9bda-4f95-b42c-0a7e004936ef"),
            ("CLAUDE_CODE_BRIDGE_SESSION_ID", "session_x"),
            ("CLAUDE_CODE_MESSAGING_SOCKET", "/tmp/cc-socks/1.sock"),
            ("CLAUDE_PID", "30125"),
            ("CLAUDE_CONFIG_DIR", "/Users/x/.claude-other"),
            ("ANTHROPIC_BASE_URL", "https://backend.example"),
            ("CCTABS_TABBY_PORT", "3397"),
            ("SystemRoot", "C:\\Windows"),
            ("DISPLAY", ":0"),
        ]
        .iter()
        .map(|(k, v)| (k.to_string(), v.to_string()))
        .collect()
    }
    fn claudeish(env: &[(String, String)]) -> Vec<String> {
        env.iter().filter(|(k, _)| CLAUDEISH.is_match(k)).map(|(k, _)| k.clone()).collect()
    }
    fn map(env: Vec<(String, String)>) -> HashMap<String, String> {
        env.into_iter().collect()
    }

    #[test]
    fn gives_macos_tabby_a_dock_like_environment_nothing_of_the_claude_it_came_from() {
        let env = tabby_launch_env(&leaked(), Platform::Darwin);
        assert!(claudeish(&env).is_empty());
        let env = map(env);
        assert_eq!(env["HOME"], "/Users/x");
        assert_eq!(env["SHELL"], "/bin/zsh");
        assert_eq!(env["PATH"], "/usr/bin:/bin");
        assert!(!env.contains_key("DISPLAY"));
    }

    #[test]
    fn strips_claude_backend_and_cctabs_variables_elsewhere_and_keeps_what_the_platform_needs() {
        for p in [Platform::Win32, Platform::Linux] {
            let env = tabby_launch_env(&leaked(), p);
            assert!(claudeish(&env).is_empty());
            let env = map(env);
            assert_eq!(env["SystemRoot"], "C:\\Windows");
            assert_eq!(env["DISPLAY"], ":0");
        }
    }

    #[derive(Clone, Debug, PartialEq)]
    struct Entry {
        name: &'static str,
        session_id: Option<&'static str>,
    }
    impl HasSessionId for Entry {
        fn session_id(&self) -> Option<&str> {
            self.session_id
        }
    }

    #[test]
    fn drops_tabs_with_no_session_so_a_restart_never_brings_a_shell_back_as_a_fresh_claude() {
        let e = [
            Entry { name: "a", session_id: Some("s1") },
            Entry { name: "rt-driver", session_id: None },
            Entry { name: "b", session_id: Some("s2") },
        ];
        assert_eq!(restorable_entries(&e).iter().map(|x| x.name).collect::<Vec<_>>(), vec!["a", "b"]);
    }

    #[test]
    fn restart_tabby_and_prepare_reboot_saves_keep_resumable_codex_entries_only() {
        let entries = [Entry { name: "cx", session_id: Some("id") }, Entry { name: "unresolved-cx", session_id: None }];
        assert_eq!(restorable_entries(&entries), vec![entries[0].clone()]);
    }

    #[test]
    fn finds_orcas_main_process_not_its_helpers_or_its_terminal_daemon() {
        let r = rows(&[
            "/Applications/Orca.app/Contents/MacOS/Orca",
            "/Applications/Orca.app/Contents/Frameworks/Orca Helper (Renderer).app/Contents/MacOS/Orca Helper (Renderer) --type=renderer",
            "/Users/u/Library/Application Support/orca/daemon-host/macos/terminal-host-ab/app.noindex/Orca Terminal Host.app/Contents/MacOS/Orca Terminal Host",
        ]);
        assert_eq!(app_main_pids(RestartableApp::Orca, &r, Platform::Darwin), vec![100]);
    }

    #[test]
    fn quits_and_reopens_by_app_name_on_macos_by_image_on_windows() {
        assert_eq!(
            app_lifecycle(RestartableApp::Orca, Platform::Darwin, None),
            AppLifecycle { quit: strings(&["osascript", "-e", "tell application \"Orca\" to quit"]), open: strings(&["open", "-a", "Orca"]) }
        );
        assert_eq!(
            app_lifecycle(RestartableApp::Orca, Platform::Win32, Some("C:\\Orca\\Orca.exe")),
            AppLifecycle { quit: strings(&["taskkill", "/IM", "Orca.exe"]), open: strings(&["C:\\Orca\\Orca.exe"]) }
        );
        assert!(tasklist_shows(RestartableApp::Orca, "\r\nOrca.exe                    12345 Console                    1    210,000 K\r\n"));
        assert!(!tasklist_shows(RestartableApp::Orca, "\r\nTabby.exe                   12345 Console                    1    210,000 K\r\n"));
    }

    #[test]
    fn keeps_the_pane_identity_orca_exported_out_of_the_relaunched_orca_non_macos() {
        let pairs = |v: &[(&str, &str)]| v.iter().map(|(k, v)| (k.to_string(), v.to_string())).collect::<Vec<_>>();
        let env = app_launch_env(
            RestartableApp::Orca,
            &pairs(&[("PATH", "p"), ("SystemRoot", "C:\\Windows"), ("ORCA_TERMINAL_HANDLE", "term_x"), ("ORCA_AGENT_HOOK_TOKEN", "t"), ("CLAUDECODE", "1")]),
            Platform::Win32,
        );
        assert_eq!(env, pairs(&[("PATH", "p"), ("SystemRoot", "C:\\Windows")]));
        // Tabby's launch env is unchanged by the Orca rule.
        assert_eq!(
            app_launch_env(RestartableApp::Tabby, &pairs(&[("PATH", "p"), ("ORCA_TERMINAL_HANDLE", "x")]), Platform::Win32),
            pairs(&[("PATH", "p"), ("ORCA_TERMINAL_HANDLE", "x")])
        );
    }

    #[test]
    fn names_the_pending_reason_per_app() {
        assert_eq!(pending_reason_text(PendingReason::OrcaRestart), "an Orca restart");
        assert_eq!(pending_reason_text(PendingReason::TabbyRestart), "a Tabby restart");
        assert_eq!(pending_reason_text(PendingReason::Reboot), "a reboot");
    }

    #[test]
    fn keeps_orcas_app_process_and_drops_its_terminal_daemon_and_helpers() {
        let w = |pid: u32, path: &str, command: &str| WinProc { pid, ppid: None, path: Some(path.into()), command: Some(command.into()) };
        let rows = [
            w(1, "C:\\Users\\dev\\AppData\\Local\\Programs\\orca\\Orca.exe", "\"C:\\Users\\dev\\AppData\\Local\\Programs\\orca\\Orca.exe\""),
            w(2, "C:\\Users\\dev\\AppData\\Local\\Orca\\daemon-host-profiles\\7f47\\1.4.248\\build-fd\\Orca.exe", "Orca.exe --max-semi-space-size=1"),
            w(3, "C:\\Users\\dev\\AppData\\Local\\Programs\\orca\\Orca.exe", "Orca.exe --type=renderer"),
        ];
        assert_eq!(win_main_procs(&rows).iter().map(|r| r.pid).collect::<Vec<_>>(), vec![1]);
    }

    #[test]
    fn drops_a_node_mode_child_of_the_app_which_has_no_helper_flag_measured_parcel_watcher() {
        let app = "C:\\Users\\dev\\AppData\\Local\\Programs\\orca\\Orca.exe";
        let rows = [
            WinProc { pid: 8488, ppid: Some(6016), path: Some(app.into()), command: Some(format!("\"{app}\"")) },
            WinProc { pid: 3772, ppid: Some(8488), path: Some(app.into()), command: Some(format!("{app} C:\\...\\parcel-watcher-process-entry.js")) },
        ];
        assert_eq!(win_main_procs(&rows).iter().map(|r| r.pid).collect::<Vec<_>>(), vec![8488]);
    }
}
