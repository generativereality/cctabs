//! Port of `src/commands/restart.ts`: restart the agent in every tab — snapshot, stop, restore with `--resume`, then
//! audit that every session came back. Never stops its own session.
//!
//! The TS had no `restart.test.ts`; the tests at the end cover the pure pieces split out of `run` (argument parsing,
//! the manifest checks, the saved manifest's shape, which process is "us").

use std::collections::{HashMap, HashSet};
use std::path::PathBuf;
use std::time::{Duration, Instant};

use serde_json::{json, Map, Value};

use crate::cli::{Arg, Command, Ctx};
use crate::commands::loops::{loops_of, set_loops_again, warn_of_loops};
use crate::commands::manifest::{gather_manifest, iso_now, manifest_json, report_manifest, GatherOpts};
use crate::commands::restore::{run_restore, short_id, RestoreRequest};
use crate::core::adapter::require_adapter;
use crate::core::claude_procs::{
    ancestors_of, claude_procs_of, launched_session_of, live_session_pids, no_process_list, own_claude_proc, read_process_table, rows_or_unknown, ProcMatchVia,
    ProcRow,
};
use crate::core::codex::{is_codex_command, Engine};
use crate::core::codex_sessions::codex_live_session_pids;
use crate::core::config::home_dir;
use crate::core::engine::caller_engine;
use crate::core::fleet_manifest::{without_invalid, ManifestResult, Severity};
use crate::core::loop_timers::labels;
use crate::core::manifest::parse_manifest;
use crate::core::restart_plan::{audit_restart, entries_to_restore, plan_restart, RestartInputs};
use crate::core::restore_plan::{RestoreAction, RestoreEntry};
use crate::core::session_rows::SessionSource;
use crate::core::tab_exit::pid_alive;
use crate::log;

/// Where each restart saves the manifest it acted on, for recovery.
fn restarts_dir() -> PathBuf {
    home_dir().join(".config").join("cctabs").join("restarts")
}

/// After the last Claude exits: let each tab's shell reach its prompt, which is what restore attaches to.
const SHELL_SETTLE_MS: u64 = 3000;

/// How long the audit waits for every restored session to show up in a process's argv.
const AUDIT_TIMEOUT_MS: u64 = 60_000;

fn sleep(ms: u64) {
    std::thread::sleep(Duration::from_millis(ms));
}

pub const COMMAND: Command = Command {
    name: "restart",
    description: "Restart the agent in every tab (e.g. to pick up a new Claude Code): snapshot, stop, restore with --resume, then check every session came back. Never stops its own session.",
    args: &[
        Arg::boolean(
            "all",
            "Restart every tab in the manifest (except this session). Without --all or --only, restart only prints its plan.",
        ),
        Arg::string("only", "Comma-separated tab names to restart, instead of all of them"),
        Arg::boolean("dry", "Print the plan — which pid is stopped for which tab — and stop").short('n'),
        Arg::string("manifest", "Drive from this manifest instead of snapshotting the fleet now").short('m'),
        Arg::string("repoint-missing-dirs", "As for `cctabs manifest`"),
        Arg::boolean("drop-invalid", "Leave out entries the manifest check rejects, instead of refusing to start"),
        Arg::string("kill-timeout", "Seconds to wait for each Claude to exit after SIGTERM (default: 20)"),
    ],
    run,
};

/// `--only a, b,,c` → `["a", "b", "c"]`.
fn parse_only(raw: Option<&str>) -> Vec<String> {
    raw.map(|s| s.split(',').map(|x| x.trim().to_string()).filter(|x| !x.is_empty()).collect()).unwrap_or_default()
}

/// JS `Number(s)`: trimmed, empty is 0, `0x`/`0o`/`0b` integers, otherwise a decimal literal. `None` for NaN.
fn js_number(s: &str) -> Option<f64> {
    let t = s.trim();
    if t.is_empty() {
        return Some(0.0);
    }
    for (prefix, radix) in [("0x", 16), ("0X", 16), ("0o", 8), ("0O", 8), ("0b", 2), ("0B", 2)] {
        if let Some(digits) = t.strip_prefix(prefix) {
            return u64::from_str_radix(digits, radix).ok().map(|n| n as f64);
        }
    }
    match t {
        "Infinity" | "+Infinity" => return Some(f64::INFINITY),
        "-Infinity" => return Some(f64::NEG_INFINITY),
        _ => {}
    }
    // Rust also reads `inf`/`nan`, which JS does not: those are NaN to JS.
    if t.chars().any(|c| c.is_ascii_alphabetic() && c != 'e' && c != 'E') {
        return None;
    }
    t.parse::<f64>().ok()
}

/// `--kill-timeout` in ms, or `None` when it isn't a positive finite number of seconds.
fn kill_timeout_ms(raw: Option<&str>) -> Option<f64> {
    let ms = js_number(raw.unwrap_or("20"))? * 1000.0;
    (ms.is_finite() && ms > 0.0).then_some(ms)
}

/// The agent process this command runs under: its pid and the name it shows in the plan.
#[derive(Debug, Clone, PartialEq)]
struct OwnProc {
    pid: u32,
    name: Option<String>,
}

/// The first Codex process (in table order) among `self_pid`'s ancestors, for a Codex caller; the nearest Claude
/// ancestor otherwise.
fn own_proc(engine: Engine, rows: &[ProcRow], self_pid: u32) -> Option<OwnProc> {
    if engine == Engine::Codex {
        let ancestors = ancestors_of(self_pid, rows, 64);
        rows.iter()
            .find(|r| ancestors.contains(&r.pid) && is_codex_command(&r.command))
            .map(|r| OwnProc { pid: r.pid, name: Some("codex".into()) })
    } else {
        own_claude_proc(rows, self_pid).map(|c| OwnProc { pid: c.pid, name: c.name })
    }
}

/// The checks a hand-given manifest must pass before anything is stopped: one entry per session, one per name.
fn check_given_manifest(entries: &[RestoreEntry]) -> Result<(), String> {
    let mut ids: HashMap<&str, &str> = HashMap::new();
    for e in entries {
        let Some(id) = e.session_id.as_deref().filter(|s| !s.is_empty()) else { continue };
        if let Some(prior) = ids.get(id) {
            return Err(format!(
                "\"{prior}\" and \"{}\" both name session {} — restoring both would put two Claudes on one transcript. Fix the manifest.",
                e.name,
                short_id(Some(id))
            ));
        }
        ids.insert(id, &e.name);
    }
    // Restore resolves an entry by name, so two with one name come back
    // ambiguous — neither restored, after restart has stopped both.
    let mut names: HashSet<&str> = HashSet::new();
    for e in entries {
        if !names.insert(&e.name) {
            return Err(format!("\"{}\" appears more than once — restore could bring back neither after they are stopped. Fix the manifest.", e.name));
        }
    }
    Ok(())
}

/// With `--only`, a problem on a tab nobody asked to restart must not block the ones that were asked for.
fn scope_result(result: &ManifestResult, only: &[String]) -> ManifestResult {
    let in_scope = |name: &str| only.is_empty() || only.iter().any(|n| n == name);
    ManifestResult {
        entries: result.entries.clone(),
        excluded: result.excluded.iter().filter(|x| in_scope(&x.name)).cloned().collect(),
        problems: result.problems.iter().filter(|p| in_scope(&p.name)).cloned().collect(),
    }
}

/// One entry as the saved manifest has it — the shape `restore --manifest` reads back.
fn to_manifest_shape(e: &RestoreEntry) -> Value {
    let mut m = Map::new();
    m.insert("name".into(), json!(e.name));
    m.insert("engine".into(), json!(e.engine.unwrap_or(Engine::Claude).as_str()));
    if let Some(dir) = &e.dir {
        m.insert("dir".into(), json!(dir));
    }
    if let Some(id) = e.session_id.as_deref().filter(|s| !s.is_empty()) {
        m.insert("session_id".into(), json!(id));
    }
    if let Some(b) = e.backend.as_deref().filter(|s| !s.is_empty()) {
        m.insert("backend".into(), json!(b));
    }
    if let Some(c) = e.config_dir.as_deref().filter(|s| !s.is_empty()) {
        m.insert("config_dir".into(), json!(c));
    }
    if let Some(p) = e.permission_mode {
        m.insert("permission_mode".into(), json!(p.as_str()));
    }
    if let Some(color) = &e.color {
        m.insert("color".into(), json!(color));
    }
    Value::Object(m)
}

/// The saved manifest file: `{ generated_at, sessions }`, two-space indented, newline-terminated.
fn saved_manifest_json(entries: &[RestoreEntry], generated_at: &str) -> String {
    let v = json!({ "generated_at": generated_at, "sessions": entries.iter().map(to_manifest_shape).collect::<Vec<_>>() });
    serde_json::to_string_pretty(&v).unwrap_or_default() + "\n"
}

/// `new Date().toISOString().replace(/[:.]/g, '-')`.
fn file_stamp(iso: &str) -> String {
    iso.replace([':', '.'], "-")
}

/// `process.kill(pid, 'SIGTERM')`; an error (already gone) is ignored.
fn terminate(pid: u32) {
    #[cfg(unix)]
    if let Ok(p) = libc::pid_t::try_from(pid) {
        // SAFETY: sends SIGTERM to one pid.
        unsafe {
            libc::kill(p, libc::SIGTERM);
        }
    }
    #[cfg(windows)]
    {
        // What Node's `process.kill` does on Windows (libuv's uv_kill): TerminateProcess, exit code 1.
        type Handle = *mut core::ffi::c_void;
        #[link(name = "kernel32")]
        extern "system" {
            fn OpenProcess(access: u32, inherit: i32, pid: u32) -> Handle;
            fn TerminateProcess(h: Handle, code: u32) -> i32;
            fn CloseHandle(h: Handle) -> i32;
        }
        const PROCESS_TERMINATE: u32 = 0x0001;
        // SAFETY: plain Win32 calls on a handle we own and close.
        unsafe {
            let h = OpenProcess(PROCESS_TERMINATE, 0, pid);
            if !h.is_null() {
                TerminateProcess(h, 1);
                CloseHandle(h);
            }
        }
    }
}

fn env_nonempty(k: &str) -> Option<String> {
    std::env::var(k).ok().filter(|v| !v.is_empty())
}

fn run(ctx: &Ctx) -> anyhow::Result<()> {
    let only = parse_only(ctx.str("only"));
    let all = ctx.flag("all");
    let dry = ctx.flag("dry") || (!all && only.is_empty());
    let Some(kill_timeout_ms) = kill_timeout_ms(ctx.str("kill-timeout")) else {
        log::fail("--kill-timeout must be a positive number of seconds");
    };
    // The TS set `process.exitCode = 1` along the way and finished; this exits 1 at the end instead.
    let mut failed = false;

    // -- preflight: refuse unless we know exactly which process is us --
    let engine = caller_engine();
    let self_session_id = if engine == Engine::Codex {
        env_nonempty("CODEX_THREAD_ID").or_else(|| env_nonempty("CODEX_SESSION_ID"))
    } else {
        env_nonempty("CLAUDE_CODE_SESSION_ID")
    };
    let Some(proc_rows) = read_process_table() else {
        log::fail(format!("restart needs a process table (`ps`) to tell which agent is which: {}.", no_process_list()));
    };
    let self_pid = std::process::id();
    let own = own_proc(engine, &proc_rows, self_pid);
    let (Some(self_session_id), Some(own)) = (self_session_id.clone(), own.clone()) else {
        log::fail(format!(
            "restart refuses to run without identifying its own session: {}. Run it from inside a Claude or Codex tab.",
            if self_session_id.is_none() {
                "the calling agent session ID is not set"
            } else {
                "no calling agent process among this process's ancestors"
            }
        ));
    };
    let self_pids: HashSet<u32> = ancestors_of(self_pid, &proc_rows, 64).into_iter().collect();

    // -- the manifest --
    let adapter = require_adapter();
    let repoint = ctx.str("repoint-missing-dirs").filter(|s| !s.is_empty()).map(|raw| match raw.strip_prefix('~') {
        Some(rest) => format!("{}{rest}", home_dir().to_string_lossy()),
        None => raw.to_string(),
    });
    let gathered = gather_manifest(adapter.as_ref(), &GatherOpts { include_self: false, repoint_missing_dirs: repoint, adopt_dead: false });
    adapter.close_socket();
    let gathered = gathered?;

    let mut entries: Vec<RestoreEntry>;
    if let Some(manifest_path) = ctx.str("manifest").filter(|s| !s.is_empty()) {
        if !std::path::Path::new(manifest_path).exists() {
            log::fail(format!("Manifest file not found: {manifest_path}"));
        }
        entries = parse_manifest(&std::fs::read_to_string(manifest_path)?)?;
        let before = entries.len();
        entries.retain(|e| e.session_id.as_deref() != Some(self_session_id.as_str()));
        if entries.len() < before {
            log::info("Excluded this session from the given manifest — it cannot restart itself.");
        }
        if let Err(m) = check_given_manifest(&entries) {
            log::fail(m);
        }
    } else {
        let scoped = scope_result(&gathered.result, &only);
        report_manifest(&scoped, false);
        let errors = scoped.problems.iter().filter(|p| p.severity == Severity::Error).count();
        if errors > 0 && !ctx.flag("drop-invalid") {
            log::fail(format!(
                "{errors} manifest problem(s) — nothing stopped. Fix them, or pass --drop-invalid to leave those tabs alone."
            ));
        }
        entries = parse_manifest(&manifest_json(&without_invalid(&gathered.result)))?;
    }

    if !only.is_empty() {
        let unknown: Vec<&str> = only.iter().filter(|n| !entries.iter().any(|e| &e.name == *n)).map(|s| s.as_str()).collect();
        if !unknown.is_empty() {
            log::fail(format!("Not in the manifest: {}", unknown.join(", ")));
        }
        entries.retain(|e| only.contains(&e.name));
    }

    // Suspended tabs have no Claude to restart, and restoring them would wake
    // them — the opposite of what suspending asked for. They pick up a new
    // Claude Code on their own the next time they wake.
    let asleep: Vec<&str> = entries.iter().filter(|e| e.suspended == Some(true)).map(|e| e.name.as_str()).collect();
    if !asleep.is_empty() {
        log::info(format!(
            "Suspended, left asleep (they start the current Claude Code when woken): {}",
            asleep.join(", ")
        ));
        entries.retain(|e| e.suspended != Some(true));
    }

    // -- map entries to processes --
    // Tab → Claude pairings, with the session each tab resolved to.
    let rows: Vec<(u32, Option<ProcMatchVia>, Option<&str>)> = gathered
        .rows
        .iter()
        .filter_map(|r| r.claude_pid.map(|pid| (pid, r.claude_pid_via, r.session_id.as_deref())))
        .collect();
    let plan = plan_restart(
        &entries,
        &RestartInputs {
            live_session_pids: live_session_pids(&proc_rows),
            codex_live_session_pids: Some(codex_live_session_pids(&proc_rows)),
            codex_shell_pid: Some(
                gathered
                    .rows
                    .iter()
                    .filter(|r| r.engine == Some(Engine::Codex))
                    .filter_map(|r| match (r.codex_pid.filter(|p| *p != 0), r.session_id.as_deref().filter(|s| !s.is_empty())) {
                        (Some(pid), Some(id)) => Some((id.to_string(), pid)),
                        _ => None,
                    })
                    .collect(),
            ),
            shell_pid_claude: rows
                .iter()
                .filter(|(_, via, _)| *via == Some(ProcMatchVia::ShellPid))
                .filter_map(|(pid, _, id)| id.filter(|s| !s.is_empty()).map(|id| (id.to_string(), *pid)))
                .collect(),
            name_only: rows
                .iter()
                .filter(|(_, via, _)| *via == Some(ProcMatchVia::ArgvName))
                .filter_map(|(_, _, id)| id.filter(|s| !s.is_empty()).map(str::to_string))
                .collect(),
            self_pids: self_pids.clone(),
            launched_session: Some({
                let mut m: HashMap<u32, String> =
                    claude_procs_of(&proc_rows).iter().filter_map(|p| launched_session_of(p).map(|id| (p.pid, id))).collect();
                // Where Claude's registry names the session it is on now, that is the answer, not its argv.
                m.extend(
                    gathered
                        .rows
                        .iter()
                        .filter(|r| r.session_source == Some(SessionSource::Registry))
                        .filter_map(|r| Some((r.claude_pid?, r.session_id.clone()?))),
                );
                m
            }),
        },
    );

    log::info(format!("This session: {} [pid {}] — excluded.", own.name.as_deref().unwrap_or("(unnamed)"), own.pid));
    for t in &plan.targets {
        let pids = t.pids.iter().map(|p| p.to_string()).collect::<Vec<_>>().join(", ");
        log::log(format!(
            "  {}: stop pid {pids} ({}), then resume {}",
            t.entry.name,
            t.via.as_str(),
            short_id(t.entry.session_id.as_deref())
        ));
    }
    for e in &plan.not_running {
        log::log(format!("  {}: not running — restore brings up {}", e.name, short_id(e.session_id.as_deref())));
    }
    for e in &plan.hand_only {
        log::warn(format!(
            "  {}: its agent can't be tied to {} (matched only by name, or its argv resumes a different session) — restart it by hand",
            e.name,
            short_id(e.session_id.as_deref())
        ));
    }
    for e in &plan.no_session {
        log::warn(format!("  {}: no session id — left alone, since restarting would lose its context", e.name));
    }
    for e in &plan.protected {
        log::warn(format!("  {}: would mean stopping this session's own process tree — left alone", e.name));
    }

    // Only a Claude that is stopped loses its timer.
    let loops = loops_of(
        plan.targets
            .iter()
            .filter(|t| t.entry.engine != Some(Engine::Codex))
            .filter_map(|t| Some((t.entry.name.as_str(), t.entry.session_id.as_deref()?))),
    );
    warn_of_loops(&loops);

    if dry {
        if !all && only.is_empty() && !ctx.flag("dry") {
            log::info("Plan only. Pass --all to restart all of the above, or --only a,b to pick tabs.");
        }
        return Ok(());
    }

    // -- save what we are about to act on, before touching anything --
    let to_restore = entries_to_restore(&plan, &[]);
    let dir = restarts_dir();
    std::fs::create_dir_all(&dir)?;
    let saved = dir.join(format!("{}.json", file_stamp(&iso_now()))).to_string_lossy().to_string();
    std::fs::write(&saved, saved_manifest_json(&to_restore, &iso_now()))?;
    log::info(format!("Manifest saved: {saved}  (recover with: cctabs restore --manifest {saved} -c)"));

    // -- stop --
    let all_pids: Vec<u32> = plan.targets.iter().flat_map(|t| t.pids.iter().copied()).collect();
    for &pid in &all_pids {
        if self_pids.contains(&pid) {
            continue; // belt and braces: plan_restart already refused these
        }
        terminate(pid);
    }
    log::info(format!("Sent SIGTERM to {} agent process(es); waiting for them to exit…", all_pids.len()));
    let deadline = Instant::now() + Duration::from_millis(kill_timeout_ms as u64);
    while Instant::now() < deadline && all_pids.iter().any(|p| pid_alive(*p)) {
        sleep(250);
    }
    let stuck: Vec<&RestoreEntry> =
        plan.targets.iter().filter(|t| t.pids.iter().any(|p| pid_alive(*p))).map(|t| &t.entry).collect();
    if !stuck.is_empty() {
        log::error(format!(
            "Still running after {}s, so not restored: {}",
            kill_timeout_ms / 1000.0,
            stuck.iter().map(|e| e.name.as_str()).collect::<Vec<_>>().join(", ")
        ));
        failed = true;
    }
    sleep(SHELL_SETTLE_MS);

    // -- restore --
    let restore_set = entries_to_restore(&plan, &stuck);
    if restore_set.is_empty() {
        log::warn("Nothing to restore.");
        if failed {
            std::process::exit(1);
        }
        return Ok(());
    }
    let report = run_restore(&RestoreRequest {
        manifest: Some(restore_set.clone()),
        scoped_dir: None,
        create_missing: true,
        dry_run: false,
        ..Default::default()
    })?;
    if report.as_ref().is_some_and(|r| r.failed()) {
        failed = true;
    }
    // A tab restore found suspended was left asleep on purpose; auditing it for
    // a running Claude would report it as lost. Matched by name, not object
    // identity: restore may re-home an entry into a new object, and names are
    // unique here (checked above).
    let left_asleep: HashSet<String> = report
        .as_ref()
        .map(|r| r.plan.iter().filter(|p| p.action == RestoreAction::Suspended).map(|p| p.entry.name.clone()).collect())
        .unwrap_or_default();
    let audited: Vec<RestoreEntry> = restore_set.into_iter().filter(|e| !left_asleep.contains(&e.name)).collect();

    // -- audit: every restored session has a Claude launched on its id --
    log::info("Checking every restored tab is running its own session…");
    let audit_deadline = Instant::now() + Duration::from_millis(AUDIT_TIMEOUT_MS);
    let audit_now = || {
        let rows = rows_or_unknown(read_process_table())?;
        Some(audit_restart(&audited, &live_session_pids(&rows), &codex_live_session_pids(&rows)))
    };
    let mut audit = audit_now();
    while audit.as_ref().is_none_or(|a| !a.missing.is_empty()) && Instant::now() < audit_deadline {
        sleep(3000);
        audit = audit_now();
    }
    let Some(audit) = audit else {
        log::fail("Could not check the restored tabs: the list of running programs can't be read. `cctabs sessions` shows them once it can.");
    };
    println!(
        "\nRestart audit: {} running their session, {} missing, {} doubled",
        audit.ok.len(),
        audit.missing.len(),
        audit.doubled.len()
    );
    if !audit.missing.is_empty() {
        log::error(format!(
            "No agent is running these sessions — a tab may look alive but be EMPTY: {}. Re-run: cctabs restore --manifest {saved} -c",
            audit
                .missing
                .iter()
                .map(|e| format!("{} ({})", e.name, short_id(e.session_id.as_deref())))
                .collect::<Vec<_>>()
                .join(", ")
        ));
        failed = true;
    }
    if !audit.doubled.is_empty() {
        log::error(format!(
            "More than one agent on one transcript: {} — close the extra tab.",
            audit.doubled.iter().map(|e| e.name.as_str()).collect::<Vec<_>>().join(", ")
        ));
        failed = true;
    }
    let ok: HashSet<&str> = audit.ok.iter().filter_map(|e| e.session_id.as_deref()).collect();
    let (back, lost): (Vec<_>, Vec<_>) = loops.into_iter().partition(|l| ok.contains(l.session_id.as_str()));
    if !lost.is_empty() {
        log::warn(format!("Not running, so their /loop has STOPPED: {}", labels(&lost)));
    }
    failed |= !set_loops_again(&back).is_empty();
    if failed {
        std::process::exit(1);
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::core::fleet_manifest::{Excluded, ManifestProblem, ProblemCode};
    use crate::types::PermissionMode;

    fn entry(name: &str, id: Option<&str>) -> RestoreEntry {
        RestoreEntry { name: name.into(), dir: Some(format!("/work/{name}")), session_id: id.map(str::to_string), ..Default::default() }
    }

    #[test]
    fn command_shape() {
        assert_eq!(COMMAND.name, "restart");
        let names: Vec<&str> = COMMAND.args.iter().map(|a| a.name).collect();
        assert_eq!(names, ["all", "only", "dry", "manifest", "repoint-missing-dirs", "drop-invalid", "kill-timeout"]);
        assert_eq!(COMMAND.args[2].short, Some('n'));
        assert_eq!(COMMAND.args[3].short, Some('m'));
    }

    #[test]
    fn only_is_split_trimmed_and_blank_free() {
        assert_eq!(parse_only(Some(" a, b,,c ,")), vec!["a", "b", "c"]);
        assert!(parse_only(Some(" , ")).is_empty());
        assert!(parse_only(None).is_empty());
    }

    #[test]
    fn kill_timeout_reads_like_js_number() {
        assert_eq!(kill_timeout_ms(None), Some(20_000.0));
        assert_eq!(kill_timeout_ms(Some("2.5")), Some(2500.0));
        assert_eq!(kill_timeout_ms(Some(" 7 ")), Some(7000.0));
        assert_eq!(kill_timeout_ms(Some("0x10")), Some(16_000.0));
        assert_eq!(kill_timeout_ms(Some("1e1")), Some(10_000.0));
        for bad in ["0", "", "-3", "abc", "inf", "nan", "Infinity", "5s"] {
            assert_eq!(kill_timeout_ms(Some(bad)), None, "{bad}");
        }
    }

    #[test]
    fn given_manifest_refuses_two_entries_on_one_session() {
        let id = "abcdef0123456789";
        let err = check_given_manifest(&[entry("a", Some(id)), entry("b", Some(id))]).unwrap_err();
        assert_eq!(
            err,
            "\"a\" and \"b\" both name session abcdef01… — restoring both would put two Claudes on one transcript. Fix the manifest."
        );
    }

    #[test]
    fn given_manifest_refuses_a_repeated_name() {
        let err = check_given_manifest(&[entry("a", Some("s1")), entry("a", None)]).unwrap_err();
        assert_eq!(err, "\"a\" appears more than once — restore could bring back neither after they are stopped. Fix the manifest.");
        assert!(check_given_manifest(&[entry("a", Some("s1")), entry("b", None), entry("c", None)]).is_ok());
    }

    #[test]
    fn only_scopes_excluded_and_problems() {
        let problem = |name: &str| ManifestProblem {
            name: name.into(),
            severity: Severity::Error,
            code: ProblemCode::MissingDir,
            message: "x".into(),
        };
        let r = ManifestResult {
            entries: vec![],
            excluded: vec![Excluded { name: "me".into(), reason: "self".into() }],
            problems: vec![problem("a"), problem("b")],
        };
        let s = scope_result(&r, &["a".to_string()]);
        assert!(s.excluded.is_empty());
        assert_eq!(s.problems, vec![problem("a")]);
        assert_eq!(scope_result(&r, &[]), r);
    }

    #[test]
    fn saved_manifest_has_the_ts_shape() {
        let full = RestoreEntry {
            name: "full".into(),
            engine: Some(Engine::Codex),
            dir: Some("/w".into()),
            session_id: Some("s1".into()),
            backend: Some("work".into()),
            config_dir: Some("/c".into()),
            permission_mode: Some(PermissionMode::AcceptEdits),
            color: Some(None),
            suspended: Some(false),
            tab_id: Some("t".into()),
        };
        let bare = RestoreEntry { name: "bare".into(), ..Default::default() };
        let out = saved_manifest_json(&[full, bare], "2026-12-14T10:00:00.000Z");
        assert_eq!(
            out,
            r#"{
  "generated_at": "2026-12-14T10:00:00.000Z",
  "sessions": [
    {
      "name": "full",
      "engine": "codex",
      "dir": "/w",
      "session_id": "s1",
      "backend": "work",
      "config_dir": "/c",
      "permission_mode": "acceptEdits",
      "color": null
    },
    {
      "name": "bare",
      "engine": "claude"
    }
  ]
}
"#
        );
        // What restore reads back.
        let back = parse_manifest(&out).unwrap();
        assert_eq!(back[0].session_id.as_deref(), Some("s1"));
    }

    #[test]
    fn file_stamp_replaces_colons_and_dots() {
        assert_eq!(file_stamp("2026-12-14T10:00:00.000Z"), "2026-12-14T10-00-00-000Z");
    }

    #[test]
    fn own_proc_is_the_codex_or_claude_ancestor() {
        let row = |pid: u32, ppid: u32, command: &str| ProcRow { pid, ppid, command: command.into(), ..Default::default() };
        let rows = vec![
            row(10, 2, "/usr/local/bin/codex"),
            row(20, 10, "/bin/zsh"),
            row(30, 20, "claude --resume abc"),
            row(40, 30, "cctabs restart"),
        ];
        assert_eq!(own_proc(Engine::Codex, &rows, 40), Some(OwnProc { pid: 10, name: Some("codex".into()) }));
        assert_eq!(own_proc(Engine::Claude, &rows, 40).map(|p| p.pid), Some(30));
        assert_eq!(own_proc(Engine::Claude, &rows, 20), None);
    }
}
