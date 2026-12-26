//! Port of `src/commands/restart-tabby.ts`: `restart-app`, `restart-tabby` (its old name), `prepare-reboot`, and the
//! detached worker (`restart-app-worker`, old name `restart-tabby-worker`).
//!
//! `save_and_close` and `start_restart_worker` are shared with `install-tabby-plugin`.
//!
//! Not 1:1: consola's interactive `prompt('Proceed?', { type: 'confirm' })` is a plain `? Proceed? (y/N)` line read
//! from the terminal (only reached when stdin is a TTY). The TS had no test file; the tests at the end cover the pure
//! parts (the Windows launcher script, the CIM rows, the restore-tab command line, the args).

use std::collections::HashSet;
use std::fs::{self, OpenOptions};
use std::io::{BufRead, IsTerminal, Write};
use std::process::{Command as Proc, Stdio};
use std::time::{Duration, Instant};

use serde_json::Value;

use crate::cli::{Arg, Command, Ctx};
use crate::commands::loops::{loops_of, warn_of_loops};
use crate::commands::manifest::{gather_manifest, iso_now, manifest_json, report_dead, report_manifest, GatherOpts};
use crate::core::adapter::{require_adapter, OpenTabOpts, TerminalAdapter};
use crate::core::claude_procs::{read_own_process_table, rows_or_unknown};
use crate::core::codex::Engine;
use crate::core::config::home_dir;
use crate::core::dead_tabs::DeadTab;
use crate::core::fleet_manifest::{without_invalid, ProblemCode, Severity};
use crate::core::fleet_state::{
    app_label, app_launch_env, app_lifecycle, app_main_pids, app_win_image, bring_app_to_front, check_capture,
    default_suspend_age, fleet_dir, read_pending, restorable_entries, stamped_manifest_path, tasklist_shows,
    win_main_procs, write_pending, PendingReason, PendingRestore, Platform, RestartableApp, WinProc,
};
use crate::core::orca::{orca_app_up, OrcaAdapter};
use crate::core::session::pjoin;
use crate::core::session_rows::SessionRow;
use crate::core::shell::{platform_name, resolve_tab_shell, shell_quote_arg, tab_launch_argv};
use crate::core::terminal::{detect_terminal, run_captured, KnownTerminal};
use crate::log;

fn sleep_ms(ms: u64) {
    std::thread::sleep(Duration::from_millis(ms));
}

fn platform_or_exit() -> Platform {
    if cfg!(any(target_os = "macos", target_os = "linux", windows)) {
        return Platform::current();
    }
    log::fail(format!("Restarting the terminal app isn't supported on {}.", platform_name()));
}

fn short8(s: &str) -> String {
    s.chars().take(8).collect()
}

/// This program, to start again (what the TS reached as `process.execPath, process.argv[1]`).
fn self_exe() -> String {
    std::env::current_exe().map(|p| p.to_string_lossy().to_string()).unwrap_or_else(|_| "cctabs".into())
}

/// consola's confirm prompt, as a plain line: true only for an explicit yes.
fn confirm(question: &str) -> bool {
    print!("? {question} (y/N) ");
    let _ = std::io::stdout().flush();
    let mut line = String::new();
    if std::io::stdin().lock().read_line(&mut line).is_err() {
        return false;
    }
    matches!(line.trim().to_lowercase().as_str(), "y" | "yes")
}

/// Options for [`save_and_close`].
#[derive(Debug, Clone)]
pub struct SaveAndCloseOpts {
    pub reason: PendingReason,
    pub yes: bool,
    pub suspend_older_than: Option<String>,
    pub all_running: bool,
    /// The rest of the "Then: close the N other tab(s) by id, …" line.
    pub then: String,
}

/// A refused save, with the way out when a tab without a folder is the reason. Where the plugin can tell that a tab is
/// dead it never gets this far.
fn with_folderless_hint(message: String, rows: &[SessionRow], dead: &[DeadTab]) -> String {
    let names: Vec<&str> = rows
        .iter()
        .filter(|r| r.cwd.is_empty() && r.session_id.is_none() && !dead.iter().any(|d| d.name == r.name))
        .map(|r| r.name.as_str())
        .collect();
    if names.is_empty() {
        return message;
    }
    format!(
        "{message}\nThe terminal reports no folder for: {}. If such a tab is dead, bring it back with `cctabs resume <tab> <dir>` or close it, then run this again.",
        names.join(", ")
    )
}

/// Save the fleet, check the save, and close every tab but this one. Shared by `restart-tabby` and `prepare-reboot`;
/// returns the caller's tab id.
pub fn save_and_close(adapter: &dyn TerminalAdapter, opts: &SaveAndCloseOpts) -> anyhow::Result<String> {
    let self_tab = adapter.current_tab_id()?;
    if self_tab.is_empty() {
        log::fail("cctabs could not tell which tab it is running in, so it cannot keep this one open. Run it from inside a Tabby or Orca tab.");
    }

    // -- save --
    // The calling session is kept in: it ends with Tabby too, and comes back in the restore like every other.
    let gathered = gather_manifest(adapter, &GatherOpts { include_self: true, repoint_missing_dirs: None, adopt_dead: true })?;
    let result = gathered.result;
    let live_tab_ids: Vec<String> =
        adapter.blocks_list()?.into_iter().filter(|b| b.view == "term").map(|b| b.tabid).collect();
    let errors: Vec<String> = result
        .problems
        .iter()
        .filter(|p| p.severity == Severity::Error)
        .map(|p| format!("{}: {}", p.name, p.message))
        .collect();
    let captured: Vec<String> = gathered.rows.iter().map(|r| r.tab_id.clone()).collect();
    let check = check_capture(&captured, &live_tab_ids, &errors);
    report_manifest(&result, false);
    report_dead(&gathered.dead);
    if let Err(message) = check {
        log::fail(with_folderless_hint(message, &gathered.rows, &gathered.dead));
    }
    let entries = restorable_entries(&without_invalid(&result));
    let no_session: Vec<String> =
        result.problems.iter().filter(|p| p.code == ProblemCode::NoSession).map(|p| p.name.clone()).collect();
    // A suspended session has no Claude to hold a timer.
    let loops = loops_of(
        entries
            .iter()
            .filter(|e| e.engine != Some(Engine::Codex) && e.suspended != Some(true))
            .filter_map(|e| Some((e.name.as_str(), e.session_id.as_deref()?))),
    );
    let manifest_path = stamped_manifest_path(&chrono::Local::now().naive_local(), None);
    fs::create_dir_all(fleet_dir())?;
    fs::write(&manifest_path, manifest_json(&entries))?;
    let with_session = entries.len();
    let suspend_age: Option<String> = if opts.all_running {
        None
    } else {
        opts.suspend_older_than.clone().or_else(|| default_suspend_age(with_session).map(str::to_string))
    };

    let mut seen = HashSet::new();
    let others: Vec<String> =
        live_tab_ids.iter().filter(|t| seen.insert(t.as_str())).filter(|t| **t != self_tab).cloned().collect();
    log::success(format!("Saved {with_session} session(s) → {manifest_path}"));
    if !no_session.is_empty() {
        log::warn(format!(
            "{} tab(s) have no Claude session and won't come back: {}",
            no_session.len(),
            no_session.join(", ")
        ));
    }
    warn_of_loops(&loops);
    log::info(format!(
        "Then: close the {} other tab(s) by id, {}{}",
        others.len(),
        opts.then,
        match &suspend_age {
            Some(age) => format!(" Sessions idle for more than {age} come back suspended (they wake on Enter or `cctabs send`); --all-running to start every one."),
            None => String::new(),
        }
    ));

    if !opts.yes {
        if !std::io::stdin().is_terminal() {
            // An agent, most likely. The question is the user's to answer.
            log::fail(format!("Not closing anything without a confirmation, and there is no terminal to ask in. Confirm with the user, then run again with --yes. The save is kept at {manifest_path}."));
        }
        if !confirm("Proceed?") {
            log::info(format!("Nothing closed. The save is kept at {manifest_path}."));
            std::process::exit(0);
        }
    }

    write_pending(
        &PendingRestore {
            manifest: manifest_path.clone(),
            saved_at: iso_now(),
            reason: opts.reason,
            sessions: with_session as u64,
            suspend_older_than: suspend_age.clone(),
            no_session,
            loops,
        },
        None,
    )?;

    // -- close, by id --
    for tab_id in &others {
        if let Err(err) = adapter.delete_block(tab_id) {
            log::warn(format!("Closing {}: {err}", short8(tab_id)));
        }
    }
    // Checked against the terminal's own list, not taken on trust.
    let deadline = Instant::now() + Duration::from_secs(60);
    let mut left = others.clone();
    while Instant::now() < deadline {
        // A slow read is not an answer; keep waiting.
        if let Ok(blocks) = adapter.blocks_list() {
            let now: HashSet<String> = blocks.into_iter().map(|b| b.tabid).collect();
            left = others.iter().filter(|t| now.contains(*t)).cloned().collect();
            if left.is_empty() {
                break;
            }
        }
        sleep_ms(1000);
    }
    if !left.is_empty() {
        log::fail(format!(
            "{} tab(s) are still open: {}. The fleet is saved and marked pending; close them, then carry on.",
            left.len(),
            left.iter().map(|t| short8(t)).collect::<Vec<_>>().join(", ")
        ));
    }
    log::success(format!("Closed {} tab(s). Only this one is left.", others.len()));
    Ok(self_tab)
}

/// The app a restart is for: the terminal this runs in, when it is one we can restart.
fn restartable_here() -> Option<RestartableApp> {
    match detect_terminal() {
        KnownTerminal::Tabby => Some(RestartableApp::Tabby),
        KnownTerminal::Orca => Some(RestartableApp::Orca),
        _ => None,
    }
}

const RESTART_ARGS: &[Arg] = &[
    Arg::boolean("yes", "Skip the confirmation").short('y'),
    Arg::string(
        "suspend-older-than",
        "Bring back sessions idle for longer than this suspended (90m, 12h, 3d, 2w). Default: 3d when there are more than 30 sessions.",
    ),
    Arg::boolean("all-running", "Bring every session back running, however many"),
];

fn run_restart_app(ctx: &Ctx) -> anyhow::Result<()> {
    let platform = platform_or_exit();
    let app = restartable_here();
    if app.is_none() && detect_terminal() == KnownTerminal::Herdr {
        // Herdr's server outlives its window: closing the client (ctrl+b q) and running `herdr` again reattaches with
        // every pane still running, so there is no app restart to protect tabs from.
        log::fail("Herdr needs no restart-app: detach with ctrl+b q and run `herdr` again; your panes keep running. To restart its server, use `cctabs prepare-reboot` first.");
    }
    if app.is_none() && detect_terminal() == KnownTerminal::HerdrApp {
        log::fail("The Herdr app needs no restart-app: its terminals keep running while the window is closed. Quit it and open it again.");
    }
    let Some(app) = app else { log::fail("Run this from inside a Tabby or Orca tab.") };
    let label = app_label(app);
    if platform == Platform::Win32 {
        log::warn(format!("Restarting {label} on Windows is less tested than on macOS. If {label} does not come back, start it yourself and run `cctabs restore --pending`."));
    }
    let adapter = require_adapter();
    // Orca opens a terminal only inside one of its projects, so the restore tab goes where this one is rather than
    // into the home folder.
    let self_cwd = if app == RestartableApp::Orca {
        let current = adapter.current_tab_id()?;
        adapter
            .blocks_list()?
            .into_iter()
            .find(|b| b.tabid == current)
            .and_then(|b| b.meta.and_then(|m| m.get("cmd:cwd").cloned()))
    } else {
        None
    };
    let self_tab = save_and_close(
        adapter.as_ref(),
        &SaveAndCloseOpts {
            reason: if app == RestartableApp::Orca { PendingReason::OrcaRestart } else { PendingReason::TabbyRestart },
            yes: ctx.flag("yes"),
            suspend_older_than: ctx.str("suspend-older-than").map(str::to_string),
            all_running: ctx.flag("all-running"),
            then: format!("close this tab, quit {label}, reopen it, and restore everything in a new tab."),
        },
    )?;
    start_restart_worker(&self_tab, app, self_cwd.as_deref())
}

pub const RESTART_APP: Command = Command {
    name: "restart-app",
    description: "Restart the terminal app (Tabby or Orca) without losing tabs: save every session, close the other tabs, quit and reopen the app, then restore them all in a new tab",
    args: RESTART_ARGS,
    run: run_restart_app,
};

/// The old name, kept: scripts and the skill text in users' caches use it.
pub const RESTART_TABBY: Command = Command {
    name: "restart-tabby",
    description: "Same as `restart-app` (kept under its old name). Restarts the terminal app — Tabby or Orca — without losing tabs",
    args: RESTART_ARGS,
    run: run_restart_app,
};

fn app_name(app: RestartableApp) -> &'static str {
    match app {
        RestartableApp::Tabby => "tabby",
        RestartableApp::Orca => "orca",
    }
}

/// The worker's arguments after the program: `restart-app-worker --app … --self-tab … [--cwd …]`.
fn worker_args(self_tab: &str, app: RestartableApp, cwd: Option<&str>) -> Vec<String> {
    let mut args: Vec<String> =
        ["restart-app-worker", "--app", app_name(app), "--self-tab", self_tab].iter().map(|s| s.to_string()).collect();
    if let Some(c) = cwd.filter(|c| !c.is_empty()) {
        args.push("--cwd".into());
        args.push(c.into());
    }
    args
}

/// Make `cmd` survive the end of this process, its tab and its session — what Node's `detached: true` did: its own
/// session on POSIX (`setsid`), its own process group without a console on Windows (`DETACHED_PROCESS |
/// CREATE_NEW_PROCESS_GROUP`).
fn detach(cmd: &mut Proc) {
    #[cfg(unix)]
    {
        use std::os::unix::process::CommandExt;
        // SAFETY: setsid is async-signal-safe and touches no memory of the parent.
        unsafe {
            cmd.pre_exec(|| {
                libc::setsid();
                Ok(())
            });
        }
    }
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        const DETACHED_PROCESS: u32 = 0x0000_0008;
        const CREATE_NEW_PROCESS_GROUP: u32 = 0x0000_0200;
        cmd.creation_flags(DETACHED_PROCESS | CREATE_NEW_PROCESS_GROUP);
    }
}

/// Hand the rest to a detached worker: this process, the Claude that ran it and this tab are all about to go.
/// Detached = its own session (POSIX) / process group (Windows), so the hangup that ends this tab's processes misses
/// it.
pub fn start_restart_worker(self_tab: &str, app: RestartableApp, cwd: Option<&str>) -> anyhow::Result<()> {
    fs::create_dir_all(fleet_dir())?;
    let log_path = pjoin(&fleet_dir(), &format!("restart-{}.log", chrono::Utc::now().timestamp_millis()));
    let args = worker_args(self_tab, app, cwd);
    if cfg!(windows) && app == RestartableApp::Orca {
        start_outside_the_pane(&log_path, &args)?;
    } else {
        let out = OpenOptions::new().create(true).append(true).open(&log_path)?;
        let err = out.try_clone()?;
        let mut cmd = Proc::new(self_exe());
        cmd.args(&args).stdin(Stdio::null()).stdout(out).stderr(err);
        detach(&mut cmd);
        // Not waited for: it outlives us (the TS `child.unref()`).
        cmd.spawn()?;
    }
    log::success(format!(
        "Handed over to the restart worker. This tab closes in a few seconds; {} reopens with a tab running the restore.",
        app_label(app)
    ));
    log::info(format!("Log: {log_path}"));
    Ok(())
}

/// The `.vbs` that runs the worker hidden, its output into `log`. `env` is what the worker needs from this
/// environment (Explorer's is the user's, not ours).
fn launcher_vbs(exe: &str, args: &[String], log_path: &str, env: &[(String, String)]) -> String {
    let q = |s: &str| format!("\"{}\"", s.replace('"', "\"\""));
    // cmd /c "<exe> <args…> >> <log> 2>&1", every word quoted for cmd; then each `"` doubled once more for the
    // VBScript string literal around it.
    let inner = std::iter::once(exe.to_string())
        .chain(args.iter().cloned())
        .map(|a| format!("\"{a}\""))
        .collect::<Vec<_>>()
        .join(" ")
        + &format!(" >> \"{log_path}\" 2>&1");
    let run = format!("cmd.exe /d /s /c \"{inner}\"");
    let mut lines = vec!["Set sh = CreateObject(\"WScript.Shell\")".to_string()];
    for (k, v) in env {
        lines.push(format!("sh.Environment(\"Process\")({}) = {}", q(k), q(v)));
    }
    lines.push(format!("sh.Run {}, 0, False", q(&run)));
    lines.join("\r\n") + "\r\n"
}

/// Start the worker so that closing this pane cannot take it down (Orca on Windows). Orca kills a pane's whole
/// process tree when the pane closes — DETACHED children included: measured 2026-11-04, a detached Node child stopped
/// at the moment its pane was closed, while the same child outlived its parent exiting. The worker closes this very
/// pane, so started the usual way it would kill itself before quitting Orca.
///
/// Explorer starts it instead: `explorer.exe <file>.vbs` opens the script with the user's script host as EXPLORER's
/// child — outside the pane, in the same desktop session (the worker relaunches Orca there, so it has to be). The
/// script runs the worker hidden, its output into the log. Explorer's environment is the user's, not ours, so what
/// the worker needs from this one goes on its command line or into the script.
fn start_outside_the_pane(log_path: &str, args: &[String]) -> anyhow::Result<()> {
    let env: Vec<(String, String)> = ["CCTABS_FLEET_DIR", "CCTABS_ORCA_BIN"]
        .iter()
        .filter_map(|k| std::env::var(k).ok().filter(|v| !v.is_empty()).map(|v| (k.to_string(), v)))
        .collect();
    let vbs = launcher_vbs(&self_exe(), args, log_path, &env);
    let path = match log_path.strip_suffix(".log") {
        Some(stem) => format!("{stem}.vbs"),
        None => log_path.to_string(),
    };
    fs::write(&path, vbs)?;
    let mut cmd = Proc::new("explorer.exe");
    cmd.arg(&path).stdin(Stdio::null()).stdout(Stdio::null()).stderr(Stdio::null());
    detach(&mut cmd);
    cmd.spawn()?;
    Ok(())
}

fn run_prepare_reboot(ctx: &Ctx) -> anyhow::Result<()> {
    platform_or_exit();
    let terminal = detect_terminal();
    if !matches!(terminal, KnownTerminal::Tabby | KnownTerminal::Orca | KnownTerminal::Herdr | KnownTerminal::HerdrApp) {
        log::fail("Run this from inside a Tabby, Orca, Herdr TUI or Herdr app tab.");
    }
    let adapter = require_adapter();
    save_and_close(
        adapter.as_ref(),
        &SaveAndCloseOpts {
            reason: PendingReason::Reboot,
            yes: ctx.flag("yes"),
            suspend_older_than: ctx.str("suspend-older-than").map(str::to_string),
            all_running: ctx.flag("all-running"),
            then: "and leave this one for you.".into(),
        },
    )?;
    let name = match terminal {
        KnownTerminal::Orca => "Orca",
        KnownTerminal::Herdr => "Herdr",
        KnownTerminal::HerdrApp => "the Herdr app",
        _ => "Tabby",
    };
    log::success(format!("Ready. Restart the computer now. Afterwards, open {name} and run: cctabs restore --pending"));
    Ok(())
}

pub const PREPARE_REBOOT: Command = Command {
    name: "prepare-reboot",
    description: "Get ready to restart the computer: save every session and close the other tabs. After the reboot, run `cctabs restore --pending`",
    args: &[
        Arg::boolean("yes", "Skip the confirmation").short('y'),
        Arg::string(
            "suspend-older-than",
            "When restoring, bring back sessions idle for longer than this suspended (90m, 12h, 3d, 2w). Default: 3d when there are more than 30 sessions.",
        ),
        Arg::boolean("all-running", "When restoring, bring every session back running"),
    ],
    run: run_prepare_reboot,
};

// ---- the detached worker ----

fn wlog(msg: impl AsRef<str>) {
    println!("[{}] {}", iso_now(), msg.as_ref());
}

/// The rows of `Get-CimInstance … | ConvertTo-Json`: an array, or one object when there is one process. `None` when
/// it is not JSON (the TS fell back to `tasklist` then). Empty output is `[]`.
fn parse_cim_rows(stdout: &str) -> Option<Vec<WinProc>> {
    let text = if stdout.is_empty() { "[]" } else { stdout };
    let parsed: Value = serde_json::from_str(text).ok()?;
    let items = match parsed {
        Value::Array(a) => a,
        other => vec![other],
    };
    Some(
        items
            .iter()
            .filter_map(|x| {
                let pid = x.get("pid")?.as_f64()?;
                Some(WinProc {
                    pid: pid as u32,
                    ppid: x.get("ppid").and_then(Value::as_f64).map(|p| p as u32),
                    path: x.get("path").and_then(Value::as_str).map(str::to_string),
                    command: x.get("command").and_then(Value::as_str).map(str::to_string),
                })
            })
            .collect(),
    )
}

/// The app's main processes on Windows, by executable path (see `win_main_procs`). A pid of 0 stands for "running,
/// pid unknown" (the TS's -1): the `tasklist` fallback knows only the image name.
fn win_app_procs(app: RestartableApp) -> Vec<WinProc> {
    let script = format!(
        "@(Get-CimInstance Win32_Process -Filter \"Name='{}'\" | ForEach-Object {{ [pscustomobject]@{{ pid = $_.ProcessId; ppid = $_.ParentProcessId; path = $_.ExecutablePath; command = $_.CommandLine }} }}) | ConvertTo-Json -Compress",
        app_win_image(app)
    );
    let r = run_captured(
        "powershell",
        &["-NoProfile", "-NonInteractive", "-Command", &script],
        None,
        Some(Duration::from_millis(20000)),
    );
    match parse_cim_rows(&r.stdout) {
        Some(rows) => win_main_procs(&rows),
        None => {
            // Can't read CIM: fall back to the image name, as before.
            let filter = format!("IMAGENAME eq {}", app_win_image(app));
            let t = run_captured("tasklist", &["/FI", &filter, "/NH"], None, None);
            if tasklist_shows(app, &t.stdout) {
                vec![WinProc { pid: 0, ..Default::default() }]
            } else {
                vec![]
            }
        }
    }
}

fn app_running(app: RestartableApp, platform: Platform) -> bool {
    if platform == Platform::Win32 {
        return !win_app_procs(app).is_empty();
    }
    // Only this user's app: another account's must not hold the reopen. An unreadable list is not an app that has gone.
    rows_or_unknown(read_own_process_table()).is_none_or(|rows| !app_main_pids(app, &rows, platform).is_empty())
}

/// Where to start the app again from, read off the running process. macOS reopens by app name.
fn app_exe_path(app: RestartableApp, platform: Platform) -> Option<String> {
    match platform {
        Platform::Win32 => win_app_procs(app).into_iter().find_map(|p| p.path.filter(|s| !s.is_empty())),
        Platform::Linux => {
            let pid = *app_main_pids(app, &read_own_process_table().unwrap_or_default(), platform).first()?;
            // Otherwise: fall back to the name on PATH.
            fs::read_link(format!("/proc/{pid}/exe")).ok().map(|p| p.to_string_lossy().to_string())
        }
        Platform::Darwin => None,
    }
}

fn plugin_answers(port: &str) -> bool {
    let url = format!("http://127.0.0.1:{port}/api/health");
    ureq::AgentBuilder::new()
        .timeout(Duration::from_millis(5000))
        .build()
        .get(&url)
        .set("connection", "close")
        .call()
        .is_ok_and(|r| (200..300).contains(&r.status()))
}

/// Ready to take a new tab: Tabby's plugin answers, or Orca's runtime and window are up.
fn app_ready(app: RestartableApp) -> bool {
    match app {
        RestartableApp::Orca => orca_app_up(),
        RestartableApp::Tabby => plugin_answers(&std::env::var("CCTABS_TABBY_PORT").unwrap_or_else(|_| "3300".into())),
    }
}

const WORKER_ARGS: &[Arg] = &[
    Arg::string("app", "tabby or orca"),
    Arg::string("self-tab", "The tab restart-app ran in"),
    Arg::string("cwd", "Where to open the restore tab (Orca: a folder Orca knows)"),
];

fn worker_adapter(app: RestartableApp) -> Box<dyn TerminalAdapter> {
    match app {
        RestartableApp::Orca => Box::new(OrcaAdapter::new()),
        RestartableApp::Tabby => require_adapter(),
    }
}

/// The command a restore tab runs: this program, `restore --pending`, quoted for the tab's shell.
fn restore_body(exe: &str, posix: bool) -> String {
    if posix {
        format!("{} restore --pending", shell_quote_arg(exe))
    } else {
        format!("\"{exe}\" restore --pending")
    }
}

fn run_worker(ctx: &Ctx) -> anyhow::Result<()> {
    let platform = platform_or_exit();
    let app = if ctx.str("app") == Some("orca") { RestartableApp::Orca } else { RestartableApp::Tabby };
    let label = app_label(app);
    let self_tab = ctx.str("self-tab").filter(|s| !s.is_empty());
    let Some(pending) = read_pending(None) else {
        wlog("No pending restore — nothing to do.");
        std::process::exit(1);
    };
    wlog(format!("Restarting {label} for a pending restore of {} session(s) from {}", pending.sessions, pending.manifest));

    // Let restart-app print and exit before its tab goes.
    sleep_ms(1500);
    let exe_path = app_exe_path(app, platform);

    // Close the last tab ourselves. Its Claude is a running process, and on quit Tabby asks "is still running.
    // Close?" for any such tab — a dialog that would hold the quit until someone clicks it.
    let adapter = worker_adapter(app);
    if let Some(tab) = self_tab {
        match adapter.delete_block(tab) {
            Ok(()) => wlog(format!("Closed tab {}", short8(tab))),
            Err(err) => wlog(format!("Closing {} failed: {err}", short8(tab))),
        }
    }
    // Tabby saves the tab list it reopens with 1s (debounced) after a change. Quit before that and it brings back the
    // tabs just closed, racing the restore with Claudes of its own. Orca gets the same margin.
    sleep_ms(3000);

    let lifecycle = app_lifecycle(app, platform, exe_path.as_deref());
    // On Windows, close the main process by pid rather than every process of its image name, which for Orca includes
    // its terminal daemon (see win_main_procs).
    let main_pids: Vec<u32> = if platform == Platform::Win32 {
        win_app_procs(app).into_iter().map(|p| p.pid).filter(|p| *p > 0).collect()
    } else {
        vec![]
    };
    let quit: Vec<String> = if main_pids.is_empty() {
        lifecycle.quit.clone()
    } else {
        std::iter::once("taskkill".to_string()).chain(main_pids.iter().flat_map(|p| ["/PID".to_string(), p.to_string()])).collect()
    };
    wlog(format!("Quitting {label}: {}", quit.join(" ")));
    let _ = Proc::new(&quit[0]).args(&quit[1..]).stdin(Stdio::null()).stdout(Stdio::null()).stderr(Stdio::null()).status();
    let quit_by = Instant::now() + Duration::from_secs(60);
    while Instant::now() < quit_by && app_running(app, platform) {
        sleep_ms(500);
    }
    if app_running(app, platform) {
        wlog(format!("{label} is still running after 60s — a dialog may be waiting for an answer. Not reopening it. Quit it yourself, start it again, and run: cctabs restore --pending"));
        std::process::exit(1);
    }
    wlog(format!("{label} has exited."));

    sleep_ms(1000);
    let open = &lifecycle.open;
    wlog(format!("Starting {label}: {}", open.join(" ")));
    // The app gets a clean environment, never this one — see app_launch_env.
    let env: Vec<(String, String)> = std::env::vars().collect();
    let mut cmd = Proc::new(&open[0]);
    cmd.args(&open[1..])
        .env_clear()
        .envs(app_launch_env(app, &env, platform))
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null());
    detach(&mut cmd);
    // A failed start shows as the app not coming up below, as the TS's unhandled spawn error did not stop it either.
    let _ = cmd.spawn();
    let up_by = Instant::now() + Duration::from_secs(120);
    let mut up = false;
    while Instant::now() < up_by {
        up = app_ready(app);
        if up {
            break;
        }
        sleep_ms(1000);
    }
    if !up {
        wlog(format!("{label} did not come up within 120s of starting it. Open a tab yourself and run: cctabs restore --pending"));
        std::process::exit(1);
    }
    wlog(format!("{label} is up."));
    bring_app_to_front(app, platform);
    // A moment for the app to finish its own startup before a tab is added.
    sleep_ms(2000);

    let shell = resolve_tab_shell();
    let body = restore_body(&self_exe(), shell.posix);
    let fresh = worker_adapter(app);
    let cwd = match (app, ctx.str("cwd").filter(|s| !s.is_empty())) {
        (RestartableApp::Orca, Some(c)) => c.to_string(),
        _ => home_dir().to_string_lossy().to_string(),
    };
    let opts = OpenTabOpts {
        cwd,
        title: "cctabs restore".into(),
        command: shell.command.clone(),
        args: tab_launch_argv(&shell, &body),
        ..Default::default()
    };
    let opened = fresh
        .open_tab_direct(&opts)
        .unwrap_or_else(|| Err(anyhow::anyhow!("this terminal cannot open a tab directly")));
    match opened {
        Ok(tab) => {
            bring_app_to_front(app, platform);
            wlog(format!("Opened the restore tab {}. Done here.", short8(&tab.tab_id)));
            Ok(())
        }
        Err(err) => {
            wlog(format!("Could not open the restore tab: {err}. Open one yourself and run: cctabs restore --pending"));
            std::process::exit(1);
        }
    }
}

pub const RESTART_APP_WORKER: Command = Command {
    name: "restart-app-worker",
    description: "(internal) The detached half of `restart-app`. Not for running by hand.",
    args: WORKER_ARGS,
    run: run_worker,
};

/// The old worker name: a worker started by an older CLI is never this one, but keep the door.
pub const RESTART_TABBY_WORKER: Command = Command {
    name: "restart-tabby-worker",
    description: "(internal) The old name of `restart-app-worker`.",
    args: WORKER_ARGS,
    run: run_worker,
};

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn worker_args_carry_app_tab_and_optional_cwd() {
        assert_eq!(worker_args("t1", RestartableApp::Tabby, None), ["restart-app-worker", "--app", "tabby", "--self-tab", "t1"]);
        assert_eq!(
            worker_args("t2", RestartableApp::Orca, Some("C:\\w")),
            ["restart-app-worker", "--app", "orca", "--self-tab", "t2", "--cwd", "C:\\w"]
        );
    }

    #[test]
    fn worker_args_parse_back_into_the_worker_command() {
        let mut argv = worker_args("t2", RestartableApp::Orca, Some("/w"));
        argv[0] = "restart-app-worker".into();
        match crate::cli::parse("restart-app-worker", RESTART_APP_WORKER.args, &argv) {
            crate::cli::Parsed::Run(ctx) => {
                assert_eq!(ctx.str("app"), Some("orca"));
                assert_eq!(ctx.str("self-tab"), Some("t2"));
                assert_eq!(ctx.str("cwd"), Some("/w"));
            }
            other => panic!("{other:?}"),
        }
    }

    #[test]
    fn launcher_vbs_quotes_for_cmd_then_for_vbscript() {
        let vbs = launcher_vbs(
            "C:\\bin\\cctabs.exe",
            &["restart-app-worker".into(), "--app".into(), "orca".into()],
            "C:\\f\\restart-1.log",
            &[("CCTABS_FLEET_DIR".into(), "C:\\f".into())],
        );
        assert_eq!(
            vbs,
            "Set sh = CreateObject(\"WScript.Shell\")\r\n\
             sh.Environment(\"Process\")(\"CCTABS_FLEET_DIR\") = \"C:\\f\"\r\n\
             sh.Run \"cmd.exe /d /s /c \"\"\"\"C:\\bin\\cctabs.exe\"\" \"\"restart-app-worker\"\" \"\"--app\"\" \"\"orca\"\" >> \"\"C:\\f\\restart-1.log\"\" 2>&1\"\"\", 0, False\r\n"
        );
    }

    #[test]
    fn cim_rows_are_an_array_or_one_object() {
        let one = parse_cim_rows(r#"{"pid":12,"ppid":4,"path":"C:\\Orca\\Orca.exe","command":"Orca.exe"}"#).unwrap();
        assert_eq!(one, vec![WinProc { pid: 12, ppid: Some(4), path: Some("C:\\Orca\\Orca.exe".into()), command: Some("Orca.exe".into()) }]);
        let many = parse_cim_rows(r#"[{"pid":1,"path":null},{"pid":"x"},{"pid":2}]"#).unwrap();
        assert_eq!(many.iter().map(|p| p.pid).collect::<Vec<_>>(), [1, 2]);
        assert_eq!(parse_cim_rows("").unwrap(), vec![]);
        assert!(parse_cim_rows("Get-CimInstance : not recognised").is_none());
    }

    #[test]
    fn a_refusal_over_a_tab_without_a_folder_says_how_to_get_past_it() {
        use crate::core::dead_tabs::DeadFate;
        use crate::core::session_lookup::SessionLookup;
        let rows = [
            SessionRow::new("b1", "t1", "herder", "", "idle", SessionLookup::NoCwd),
            SessionRow::new("b2", "t2", "api", "/w", "idle", SessionLookup::NotFound),
        ];
        assert!(with_folderless_hint("No.".into(), &rows, &[]).contains("no folder for: herder. "));
        let dead = [DeadTab { name: "herder".into(), fate: DeadFate::NoConversation }];
        assert_eq!(with_folderless_hint("No.".into(), &rows, &dead), "No.");
    }

    #[test]
    fn restore_body_quotes_for_the_tab_shell() {
        assert_eq!(restore_body("/opt/cc tabs/cctabs", true), format!("{} restore --pending", shell_quote_arg("/opt/cc tabs/cctabs")));
        assert_eq!(restore_body("C:\\cctabs.exe", false), "\"C:\\cctabs.exe\" restore --pending");
    }

    #[test]
    fn restart_commands_share_args_and_names() {
        assert_eq!(RESTART_APP.name, "restart-app");
        assert_eq!(RESTART_TABBY.name, "restart-tabby");
        assert_eq!(PREPARE_REBOOT.name, "prepare-reboot");
        assert_eq!(RESTART_TABBY_WORKER.name, "restart-tabby-worker");
        let names: Vec<&str> = RESTART_APP.args.iter().map(|a| a.name).collect();
        assert_eq!(names, ["yes", "suspend-older-than", "all-running"]);
        assert_eq!(RESTART_APP.args[0].short, Some('y'));
    }
}
