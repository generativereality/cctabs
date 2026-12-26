//! Port of `src/commands/restore.ts`: resume Claude sessions in terminal-state tabs (e.g. after a reboot), or drive a
//! restore from an explicit manifest.
//!
//! Differences from the TS that are only mechanics:
//!   - The TS kept outcomes in a `Map<PlannedEntry, …>` keyed by object identity; here they are vectors parallel to
//!     the plan ([`RestoreReport`]).
//!   - `process.exitCode = 1` on a tab that did not come back is [`RestoreReport::failed`]: the caller (this command,
//!     `restart`) exits 1 once it is done.
//!   - `RESTORE_TIMING`, which a test can shorten, is a set of atomics.
//!   - An error the TS would have thrown out of a planning callback (a tab-list or session-lookup failure) is kept by
//!     a [`PlanError`] and returned once planning is done, since the planner's callbacks cannot fail.

use std::cell::RefCell;
use std::collections::{HashMap, HashSet};
use std::io::{IsTerminal, Read};
use std::path::Path;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Mutex;
use std::time::{Duration, Instant};

use anyhow::Result;

use crate::cli::{Arg, Command, Ctx};
use crate::commands::loops::set_loops_again;
use crate::core::resume_report::typed_line;
use crate::core::account_question::account_question;
use crate::core::adapter::{require_adapter, AdapterMethod, TerminalAdapter};
use crate::core::backends::resolve_backend;
use crate::core::orca_accounts::launch_env_for_session;
use crate::core::claude_procs::{live_session_pids, read_process_table, rows_or_unknown, ProcRow, ProcTab};
use crate::core::codex::{codex_status, CodexArgs, Engine};
use crate::core::codex_sessions::{codex_live_session_pids, match_codex_tabs, read_codex_sessions, CodexSession};
use crate::core::colors::{apply_tab_color, resolve_color_preference};
use crate::core::config::{home_dir, load_config};
use crate::core::config_dirs::{list_claude_config_dirs, resolve_path, ClaudeConfigDir, ConfigDirScope};
use crate::core::fleet_state::{
    bring_app_to_front, clear_pending, fleet_dir, pending_reason_text, read_pending, write_pending, PendingRestore, Platform, RestartableApp,
};
use crate::core::loop_timers::{labels, WaitingLoop};
use crate::core::manifest::parse_manifest;
use crate::core::open_codex::{codex_launch_body, open_codex_session, OpenCodexOptions};
use crate::core::open_session::{open_session, read_tab, OpenSessionOptions};
use crate::core::restore_age::{now_ms, parse_age_cutoff, suspend_older_than};
use crate::core::restore_plan::{build_desired_order, plan_restore, PlanDeps, PlannedEntry, ResolvedSession, RestoreAction, RestoreEntry};
use crate::core::session::{locate_session_by_id, reset_title_index_cache, resolve_tab_session, NamedSessionSearch};
use crate::core::session_dir::session_dir_from_transcript;
use crate::core::session_rows::collect_session_rows;
use crate::core::shell::{platform_name, posix_env_prefix, resolve_tab_shell, shell_quote_arg};
use crate::core::suspend::{placeholder_sessions, read_records, SuspendRecord};
use crate::core::suspend_ops::{
    install_placeholder_in_shell, open_placeholder_tab, placeholder_shell_or_throw, suspended_tabs_in, CAP_SUSPEND_BY_NEW_TAB,
    PLACEHOLDER_WAIT_MS,
};
use crate::core::tab_exit::{pid_alive, wait_for_tab_exit};
use crate::core::tab_gone::gone_tabs;
use crate::core::terminal::{detect_terminal, KnownTerminal};
use crate::core::transcript::{locate_transcript_file, read_last_message_at, LocatedTranscript};
use crate::log;
use crate::types::{AllData, Block, Config, SessionStatus};

/// Settle after each direct-spawn recreate when the backend can't guarantee the new tab's process has started before
/// it answers (see the `spawn-waits-for-pty` capability). A freshly created tab only spawns its PTY once it has been
/// the active tab long enough for its terminal frontend to attach, and each new tab steals activation from the
/// previous one — so without this gap the tabs that lose the race never launch Claude at all. One second is
/// comfortably longer than a PTY fork + shell exec.
///
/// Backends that DO advertise the capability serialise and confirm the spawn themselves, so restore skips both the
/// settle and the serialisation.
const SPAWN_SETTLE_MS: u64 = 1000;

/// Backend capability that makes parallel tab creation safe.
const CAP_SPAWN_WAITS_FOR_PTY: &str = "spawn-waits-for-pty";

fn read_stdin_sync() -> String {
    // Synchronous stdin read; restore is one-shot CLI so this is acceptable. Falls back to empty string if stdin is a
    // TTY.
    if std::io::stdin().is_terminal() {
        return String::new();
    }
    let mut s = String::new();
    match std::io::stdin().read_to_string(&mut s) {
        Ok(_) => s,
        Err(_) => String::new(),
    }
}

pub const COMMAND: Command = Command {
    name: "restore",
    description: "Resume Claude sessions in terminal-state tabs (e.g. after a reboot). With --manifest, drive from an explicit list and optionally spawn missing tabs.",
    args: &[
        Arg::boolean("dry", "Show what would be resumed without actually doing it").short('n'),
        Arg::string("manifest", "Path to a JSON manifest of {name, dir, session_id?, suspended?} entries (use \"-\" for stdin). Accepts `cctabs manifest` and `cctabs sessions --json` output directly. Tabs already in the bar keep their places; tabs it creates are appended after them in manifest order — so order the manifest the way you want the new tabs. An entry with \"suspended\": true comes back as a placeholder, so one run can mix running and suspended tabs.").short('m'),
        Arg::boolean("create-missing", "When using --manifest, spawn new tabs for entries that have no existing tab").short('c'),
        Arg::boolean("suspended", "Bring tabs back SUSPENDED: named, knowing their session, but running a small placeholder instead of Claude. Takes seconds for a whole fleet. A suspended tab wakes on Enter, on `cctabs resume <tab>`, or when `cctabs send` targets it.").short('s'),
        Arg::boolean("pending", "Restore the fleet that `cctabs restart-tabby` or `cctabs prepare-reboot` saved. Implies --manifest <that save> --create-missing, and its --suspend-older-than unless you give one. Cleared once the restore has nothing that failed.").short('p'),
        Arg::string("suspend-older-than", "With --manifest: bring back SUSPENDED only the entries whose session was last active before this — an age (90m, 12h, 3d, 2w) or a date (2026-10-10). The rest come back running, in the same run and in manifest order."),
    ],
    run,
};

/// en-US `Date.prototype.toLocaleString()` of an epoch-ms time: `12/14/2026, 3:04:05 PM`, local time.
fn locale_ms(ms: i64) -> String {
    use chrono::TimeZone;
    match chrono::Local.timestamp_millis_opt(ms).single() {
        Some(t) => t.format("%-m/%-d/%Y, %-I:%M:%S %p").to_string(),
        None => "Invalid Date".into(),
    }
}

/// The same, of an ISO time.
fn locale_iso(iso: &str) -> String {
    match chrono::DateTime::parse_from_rfc3339(iso) {
        Ok(t) => locale_ms(t.timestamp_millis()),
        Err(_) => "Invalid Date".into(),
    }
}

fn entries_word(n: usize) -> &'static str {
    if n == 1 {
        "y"
    } else {
        "ies"
    }
}

fn run(ctx: &Ctx) -> Result<()> {
    let dry_run = ctx.flag("dry");
    let mut manifest_path = ctx.str("manifest").map(str::to_string);
    let mut create_missing = ctx.flag("create-missing");
    let suspended = ctx.flag("suspended");
    let mut older_than = ctx.str("suspend-older-than").map(str::to_string);
    let use_pending = ctx.flag("pending");
    let pending = if use_pending { read_pending(None) } else { None };
    // `process.exitCode = 1`: finish, then exit 1.
    let mut exit_one = false;
    if use_pending {
        if manifest_path.is_some() {
            log::fail("--pending restores the saved fleet; it does not combine with --manifest.");
        }
        let Some(p) = &pending else {
            log::fail(format!(
                "No pending restore in {}. `cctabs restart-tabby` and `cctabs prepare-reboot` leave one.",
                fleet_dir()
            ));
        };
        log::info(format!(
            "Pending restore: {} session(s), saved {} before {}.",
            p.sessions,
            locale_iso(&p.saved_at),
            pending_reason_text(p.reason)
        ));
        manifest_path = Some(p.manifest.clone());
        create_missing = true;
        if older_than.as_deref().is_none_or(str::is_empty) && !suspended {
            older_than = p.suspend_older_than.clone();
        }
    }
    let older_than = older_than.filter(|s| !s.is_empty());
    let manifest_path = manifest_path.filter(|s| !s.is_empty());
    if older_than.is_some() && suspended {
        log::fail("--suspend-older-than and --suspended contradict each other: the first splits the manifest, the second suspends all of it. Pick one.");
    }
    if older_than.is_some() && manifest_path.is_none() {
        log::fail("--suspend-older-than needs --manifest: it decides per manifest entry.");
    }

    if let Some(manifest_path) = manifest_path {
        let mut manifest = read_manifest_or_exit(&manifest_path);
        if let Some(older_than) = &older_than {
            let cutoff = match parse_age_cutoff(older_than, now_ms()) {
                Ok(c) => c,
                Err(e) => log::fail(e.to_string()),
            };
            // By the last message in each transcript, not its mtime: closing a tab stamps the file (see
            // last_message_at).
            let codex_files: HashMap<String, String> = read_codex_sessions(None).into_iter().map(|s| (s.id, s.file)).collect();
            let split = suspend_older_than(&manifest, cutoff, |id| {
                let file = codex_files
                    .get(id)
                    .cloned()
                    .or_else(|| locate_transcript_file(id, &ConfigDirScope::All).ok().flatten().map(|l| l.file));
                // A session waiting on a /loop timer is not idle, and asleep it could not take the timer up again.
                if pending.as_ref().is_some_and(|p| p.loops.iter().any(|l| l.session_id == id)) {
                    return Some(i64::MAX);
                }
                file.and_then(|f| read_last_message_at(&f))
            });
            manifest = split.entries;
            log::info(format!(
                "{} of {} entr{} last active before {} → suspended; the rest come back running",
                split.suspended,
                manifest.len(),
                entries_word(manifest.len()),
                locale_ms(cutoff)
            ));
            if !split.unknown.is_empty() {
                log::warn(format!(
                    "No transcript to date {} entr{}, so left running: {}",
                    split.unknown.len(),
                    entries_word(split.unknown.len()),
                    split.unknown.join(", ")
                ));
            }
        }
        // Checked against the final entries, so a manifest that marks entries suspended itself gets the same up-front
        // refusal as --suspended.
        if suspended
            || manifest.iter().any(|e| e.suspended == Some(true) && e.session_id.as_deref().is_some_and(|s| !s.is_empty()))
        {
            if let Err(e) = placeholder_shell_or_throw() {
                log::fail(e.to_string());
            }
        }
        let req = RestoreRequest {
            manifest: Some(manifest),
            scoped_dir: None,
            create_missing,
            dry_run,
            suspended,
            restored_first: pending.is_some(),
        };
        let mut report = run_restore(&req)?;
        exit_one |= report.as_ref().is_some_and(RestoreReport::failed);
        let not_up = |r: &Option<RestoreReport>| {
            r.as_ref().map_or(0, |r| {
                r.outcomes.iter().filter(|o| matches!(o, RestoreOutcome::Failed | RestoreOutcome::Unverified)).count()
            })
        };
        // A pending restore gets one more pass on its own. It runs into a Tabby that has only just started, and there
        // the first tab it spawned can miss the focus it needs to start at all: measured on Windows, 2026-10-15, one
        // of two tabs came up with no process. The next pass sees exactly that (a tab with no process) and recreates
        // it; tabs already up are left alone.
        if pending.is_some() && !dry_run && not_up(&report) > 0 {
            let n = not_up(&report);
            log::info(format!("{n} entr{} did not come up — one more pass…", entries_word(n)));
            report = run_restore(&req)?;
            exit_one |= report.as_ref().is_some_and(RestoreReport::failed);
        }
        // Before the marker is cleared: a timer that could not be set again stays in it for the next run.
        let mut loops_left: Vec<WaitingLoop> = Vec::new();
        if let Some(p) = pending.as_ref().filter(|p| !p.loops.is_empty()) {
            if dry_run {
                log::info(format!("Would then ask for these /loop timers to be set again: {}", labels(&p.loops)));
            } else {
                let back = |l: &WaitingLoop| report.as_ref().is_some_and(|r| came_back(r, &l.session_id));
                let (ready, absent): (Vec<_>, Vec<_>) = p.loops.iter().cloned().partition(back);
                if !absent.is_empty() {
                    log::warn(format!("Not back yet, so their /loop timer is not set again: {}", labels(&absent)));
                }
                loops_left = absent;
                loops_left.extend(set_loops_again(&ready));
                exit_one |= !loops_left.is_empty();
            }
        }
        if let (Some(p), false) = (&pending, dry_run) {
            let failed = report.as_ref().map_or(0, |r| r.outcomes.iter().filter(|o| **o == RestoreOutcome::Failed).count());
            // The fleet is back: make sure it is the window in front (macOS).
            let app = match detect_terminal() {
                KnownTerminal::Orca => Some(RestartableApp::Orca),
                // Both Herdrs are where the person typed this.
                KnownTerminal::Herdr | KnownTerminal::HerdrApp => None,
                _ => Some(RestartableApp::Tabby),
            };
            if let Some(app) = app.filter(|_| cfg!(target_os = "macos")) {
                bring_app_to_front(app, Platform::Darwin);
            }
            if report.is_some() && failed == 0 {
                clear_pending(None);
                log::success("Pending restore done and cleared.");
            } else {
                // The timers that are set again are not asked for twice.
                if loops_left != p.loops {
                    write_pending(&PendingRestore { loops: loops_left, ..p.clone() }, None)?;
                }
                log::warn(format!(
                    "The pending restore is kept{}: run `cctabs restore --pending` again to retry; tabs already back are left alone.",
                    if failed > 0 { format!(" ({failed} failed)") } else { String::new() }
                ));
            }
        }
        if exit_one {
            std::process::exit(1);
        }
        return Ok(());
    }

    if create_missing {
        log::warn("--create-missing has no effect without --manifest; ignoring.");
    }

    if suspended {
        if let Err(e) = placeholder_shell_or_throw() {
            log::fail(e.to_string());
        }
    }
    let scoped_dir = ctx.pos(1).filter(|s| !s.is_empty()).map(|raw| {
        let expanded = match raw.strip_prefix('~') {
            Some(rest) => format!("{}{rest}", home_dir().to_string_lossy()),
            None => raw.to_string(),
        };
        resolve_path(&expanded)
    });
    let report = run_restore(&RestoreRequest { manifest: None, scoped_dir, create_missing: false, dry_run, suspended, restored_first: false })?;
    if report.as_ref().is_some_and(RestoreReport::failed) {
        std::process::exit(1);
    }
    Ok(())
}

/// Whether the restore left this session running in a tab: brought back, or up already.
fn came_back(report: &RestoreReport, session_id: &str) -> bool {
    report.plan.iter().zip(&report.outcomes).any(|(p, o)| {
        let id = p.session_id.as_deref().or(p.entry.session_id.as_deref());
        id == Some(session_id)
            && !is_suspended(p)
            && (matches!(o, RestoreOutcome::Restored | RestoreOutcome::Unverified) || matches!(p.action, RestoreAction::AlreadyRunning | RestoreAction::SessionLive))
    })
}

fn read_manifest_or_exit(manifest_path: &str) -> Vec<RestoreEntry> {
    let raw = if manifest_path == "-" {
        let raw = read_stdin_sync();
        if raw.trim().is_empty() {
            log::fail("--manifest - was given but stdin is empty");
        }
        raw
    } else {
        if !Path::new(manifest_path).exists() {
            log::fail(format!("Manifest file not found: {manifest_path}"));
        }
        match std::fs::read_to_string(manifest_path) {
            Ok(s) => s,
            Err(e) => log::fail(e.to_string()),
        }
    };

    let entries = match parse_manifest(&raw) {
        Ok(e) => e,
        Err(err) => log::fail(err.to_string()),
    };
    if entries.is_empty() {
        log::fail("Manifest contained no usable entries (need at minimum {name, dir} per entry).");
    }
    log::info(format!("Manifest: {} entry/entries", entries.len()));
    entries
}

#[derive(Debug, Clone, Default, PartialEq)]
pub struct RestoreRequest {
    /// Manifest entries, or `None` to scan the window's own tabs.
    pub manifest: Option<Vec<RestoreEntry>>,
    /// Scan mode: restrict session lookups to this directory.
    pub scoped_dir: Option<String>,
    pub create_missing: bool,
    pub dry_run: bool,
    /// Restore every entry that has a session as a suspended placeholder.
    pub suspended: bool,
    /// Put the manifest's tabs first, in manifest order, and anything else in the bar after them. For `--pending`:
    /// after a restart the bar is the restore tab and Tabby's own startup tab, which kept the front and pushed the
    /// fleet back a place (the demo clip's "tabs come back in order", 2026-10-26).
    pub restored_first: bool,
}

/// What a restore did, for a caller that has to act on it (`restart`). `outcomes[i]` is `plan[i]`'s.
#[derive(Debug, Clone, PartialEq)]
pub struct RestoreReport {
    pub plan: Vec<PlannedEntry>,
    pub outcomes: Vec<RestoreOutcome>,
}

impl RestoreReport {
    /// Some entry the restore acted on did not come back: the TS set `process.exitCode = 1` for it. A caller scripting
    /// a fleet restart has to be able to notice, and a restore that lost a tab is not a success — exit 1 when done.
    pub fn failed(&self) -> bool {
        self.plan
            .iter()
            .zip(&self.outcomes)
            .any(|(p, o)| planned_outcome(p.action) != RestoreOutcome::Skipped && *o == RestoreOutcome::Failed)
    }
}

/// The spawn function a restore opens new Claude tabs with ([`open_session`] in production).
pub type SpawnSession<'a> = &'a (dyn Fn(&OpenSessionOptions) -> Result<String> + Sync);

/// The one restore implementation, against the running terminal ([`require_adapter`]) and [`open_session`]. `Ok(None)`
/// when a scan found no tabs to restore. See [`run_restore_with`].
pub fn run_restore(req: &RestoreRequest) -> Result<Option<RestoreReport>> {
    let adapter = require_adapter();
    // Read once for planning: which sessions a live Claude is already running.
    let proc_rows = read_process_table();
    let known = rows_or_unknown(proc_rows.clone()).is_some();
    refuse_blind(req.dry_run, known)?;
    run_restore_with(req, adapter.as_ref(), &open_session, proc_rows)
}

/// A process list that didn't answer can't say which conversations already run, and a restore could open one twice.
fn refuse_blind(dry_run: bool, known: bool) -> Result<()> {
    if !dry_run && !known {
        anyhow::bail!("Nothing restored: without the list of running programs, a conversation that is already running could be opened a second time. Try again in a while.");
    }
    Ok(())
}

/// The one restore implementation.
///
/// Manifest mode and the bare `cctabs restore [dir]` scan differ only in where their entries come from — everything
/// downstream (resolve → attach → spawn → reorder → summary) is shared, so the two can't drift apart again.
///
/// `--dry` stops immediately after planning. Planning itself performs no mutations, so a dry run reports exactly the
/// decisions a real run would act on.
///
/// `adapter`, `spawn_session` and the process list are injectable so a whole restore can be exercised against a fake terminal — the
/// only way to test what it does to a bar without doing it to a real one. (open_session talks to the terminal through
/// its own adapter lookup, so the fake-terminal test has to be able to replace it too.)
pub fn run_restore_with(
    req: &RestoreRequest,
    adapter: &dyn TerminalAdapter,
    spawn_session: SpawnSession,
    proc_rows: Option<Vec<ProcRow>>,
) -> Result<Option<RestoreReport>> {
    let dry_run = req.dry_run;
    // A tab the terminal has not started yet has no shell to look at, so it would be missing from everything below.
    if let Some(unloaded) = adapter.load_tabs(dry_run) {
        let names = unloaded?;
        if dry_run && !names.is_empty() {
            log::warn(format!(
                "Not started since the terminal was opened, so not in this list: {}. A real restore starts them first.",
                names.join(", ")
            ));
        }
    }
    let data = adapter.get_all_data()?;
    let current_tab = adapter.current_tab_id()?;

    // Manifest mode restores into the current workspace. The scan restores what it can see.
    let scope_tab_ids: HashSet<String>;
    let mut entries: Vec<RestoreEntry>;
    let base_order: Vec<String>;

    if let Some(manifest) = &req.manifest {
        let current_ws = adapter.current_workspace_id()?;
        let current_ws_data = data.workspaces.iter().find(|w| w.workspacedata.oid == current_ws);
        scope_tab_ids = match current_ws_data {
            Some(w) => w.workspacedata.tabids.iter().cloned().collect(),
            None => data.tab_order.iter().cloned().collect(),
        };
        // The bar as it stands — so the tabs already in it, the invoking one above all, keep their places and new
        // tabs are appended after them.
        base_order = if req.restored_first {
            vec![]
        } else {
            match current_ws_data {
                Some(w) => w.workspacedata.tabids.clone(),
                None => data.tab_order.clone(),
            }
        };
        entries = rehome_entries(
            manifest,
            &list_claude_config_dirs(),
            &|id: &str, scope: Option<&[ClaudeConfigDir]>| {
                let scope = scope.map(|s| ConfigDirScope::Dirs(s.to_vec())).unwrap_or(ConfigDirScope::All);
                locate_transcript_file(id, &scope).ok().flatten()
            },
            &mut |m| log::warn(m),
        );
        if req.suspended {
            entries = entries.into_iter().map(|e| RestoreEntry { suspended: Some(true), ..e }).collect();
        }
    } else {
        let codex_rows: Vec<_> = collect_session_rows(adapter, read_process_table().as_deref())?
            .into_iter()
            .flat_map(|w| w.sessions)
            .filter(|r| r.engine == Some(Engine::Codex))
            .collect();
        // Scan: one entry per terminal tab, in bar order, each bound to its tab. Live tabs are included so they're
        // reported and so they claim their name against a same-named empty tab elsewhere in the bar.
        let mut scope = HashSet::new();
        let mut order = Vec::new();
        entries = Vec::new();
        for wsp in &data.workspaces {
            for tab_id in &wsp.workspacedata.tabids {
                order.push(tab_id.clone());
                scope.insert(tab_id.clone());
                if *tab_id == current_tab {
                    continue;
                }
                let blocks = data.tabs_by_id.get(tab_id).map(Vec::as_slice).unwrap_or(&[]);
                // Carry the tab's current colour into the entry. After a reboot Tabby has recovered these tabs *with*
                // their colours but with dead shells, and restore replaces a dead tab rather than reviving it — so
                // without this the recreated tab comes back uncoloured.
                let Some(term_block) = blocks.iter().find(|b| b.view == "term") else { continue };
                let cx = codex_rows.iter().find(|r| r.tab_id == *tab_id);
                entries.push(RestoreEntry {
                    engine: cx.and_then(|r| r.engine),
                    session_id: cx.and_then(|r| r.session_id.clone()),
                    name: data.tab_names.get(tab_id).cloned().unwrap_or_else(|| head(tab_id, 8)),
                    dir: req.scoped_dir.clone().or_else(|| cx.map(|r| r.cwd.clone())),
                    tab_id: Some(tab_id.clone()),
                    color: term_block.color.clone(),
                    suspended: if req.suspended { Some(true) } else { None },
                    ..Default::default()
                });
            }
        }
        scope_tab_ids = scope;
        base_order = order;
        if entries.is_empty() {
            log::info("No tabs to restore.");
            adapter.close_socket();
            return Ok(None);
        }
    }

    let plan_error = PlanError::default();
    let plan = {
        let deps = build_plan_deps(
            adapter,
            PlanDepsOpts {
                data: &data,
                scope_tab_ids,
                current_tab_id: current_tab.clone(),
                create_missing: req.create_missing,
                session_scope: ConfigDirScope::All,
                proc_rows: proc_rows.as_deref(),
            },
            &plan_error,
        );
        plan_restore(&entries, &deps)
    };
    plan_error.into_result()?;

    let running: Vec<&str> = plan.iter().filter(|p| p.action == RestoreAction::AlreadyRunning).map(|p| p.entry.name.as_str()).collect();
    if !running.is_empty() {
        log::info(format!("Already running: {}", running.join(", ")));
    }
    let asleep: Vec<&str> = plan.iter().filter(|p| p.action == RestoreAction::Suspended).map(|p| p.entry.name.as_str()).collect();
    if !asleep.is_empty() {
        log::info(format!("Suspended, left asleep: {}", asleep.join(", ")));
    }

    let actionable: Vec<&PlannedEntry> = plan
        .iter()
        .filter(|p| matches!(p.action, RestoreAction::Attach | RestoreAction::Recreate | RestoreAction::Spawn))
        .collect();
    // Falling back to the configured flags is the right default, but it must not be silent: a tab that was
    // deliberately in plan mode coming back able to bypass permissions is exactly the surprise this reports.
    let without_mode = actionable.iter().filter(|p| p.entry.engine != Some(Engine::Codex) && p.permission_mode.is_none()).count();
    if without_mode > 0 {
        let flags = load_config().claude.flags;
        let flags = flags.join(" ");
        log::warn(format!(
            "{without_mode} of {} tab(s) recorded no permission mode — they will launch with the configured claude.flags ({}). \
             Modes are captured by `cctabs sessions --json`; a scan-mode restore has no live footer to read.",
            actionable.len(),
            if flags.is_empty() { "none" } else { flags.as_str() }
        ));
    }

    log::info(format!("{} tab(s) to restore{}:", actionable.len(), if dry_run { " (dry run)" } else { "" }));
    for p in &plan {
        // Already-running and suspended tabs are covered by the one-line lists above; repeating them here buries the
        // entries that need a decision.
        if p.action == RestoreAction::AlreadyRunning || p.action == RestoreAction::Suspended {
            continue;
        }
        log::log(format!("  {} {}", p.entry.name, describe_decision(p, dry_run)));
    }

    let mut results: Vec<String> = plan.iter().map(|p| summarize_decision(p, dry_run)).collect();
    let mut outcomes: Vec<RestoreOutcome> = plan.iter().map(|p| planned_outcome(p.action)).collect();

    if !dry_run {
        execute_plan(adapter, &plan, &mut results, &mut outcomes, &base_order, &data.tabs_by_id, spawn_session)?;
    }

    adapter.close_socket();

    println!("\nRestore summary:");
    for (p, r) in plan.iter().zip(&results) {
        println!("  {}: {r}", p.entry.name);
    }

    if dry_run {
        return Ok(Some(RestoreReport { plan, outcomes }));
    }

    // The count, from what was verified rather than from what was attempted.
    let acted: Vec<usize> = (0..plan.len()).filter(|&i| planned_outcome(plan[i].action) != RestoreOutcome::Skipped).collect();
    let final_outcomes: Vec<RestoreOutcome> = acted.iter().map(|&i| outcomes[i]).collect();
    println!("\n{} tab(s) acted on: {}", acted.len(), summarize_outcomes(&final_outcomes));

    let failed: Vec<&str> = acted.iter().filter(|&&i| outcomes[i] == RestoreOutcome::Failed).map(|&i| plan[i].entry.name.as_str()).collect();
    if !failed.is_empty() {
        // Non-zero exit (RestoreReport::failed): a caller scripting a fleet restart has to be able to notice, and a
        // restore that lost a tab is not a success.
        log::error(format!("{} tab(s) did not come back: {}", failed.len(), failed.join(", ")));
    }
    let unconfirmed: Vec<&str> =
        acted.iter().filter(|&&i| outcomes[i] == RestoreOutcome::Unverified).map(|&i| plan[i].entry.name.as_str()).collect();
    if !unconfirmed.is_empty() {
        log::warn(format!(
            "{} tab(s) could not be confirmed either way: {}. Read them with `cctabs transcript <tab>` before briefing anything from them.",
            unconfirmed.len(),
            unconfirmed.join(", ")
        ));
    }
    Ok(Some(RestoreReport { plan, outcomes }))
}

/// JS `s.slice(0, n)` on characters.
fn head(s: &str, n: usize) -> String {
    s.chars().take(n).collect()
}

/// Correct a manifest entry whose recorded Claude account doesn't hold its session, when another account on this
/// machine does.
///
/// A manifest's `backend` normally wins over what discovery infers — it is a deliberate statement, and it may name an
/// account whose transcript hasn't reached this machine yet. But measured: a manifest recorded three sessions under an
/// account that held only metadata-only trailers for them, after the conversations had moved to the default account,
/// and restore launched all three into "No conversation found". So the claim is kept only when it can't be checked
/// (no local copy anywhere) or checks out. Pure: lookups injected (`locate(id, None)` searches every account).
pub fn rehome_entries(
    entries: &[RestoreEntry],
    dirs: &[ClaudeConfigDir],
    locate: &dyn Fn(&str, Option<&[ClaudeConfigDir]>) -> Option<LocatedTranscript>,
    warn: &mut dyn FnMut(String),
) -> Vec<RestoreEntry> {
    entries
        .iter()
        .map(|e| {
            if e.engine == Some(Engine::Codex) {
                return RestoreEntry { backend: None, config_dir: None, ..e.clone() };
            }
            let set = |v: &Option<String>| v.as_deref().filter(|s| !s.is_empty()).map(str::to_string);
            let (backend, config_dir) = (set(&e.backend), set(&e.config_dir));
            let Some(session_id) = e.session_id.as_deref().filter(|s| !s.is_empty()) else { return e.clone() };
            if backend.is_none() && config_dir.is_none() {
                return e.clone();
            }
            let claimed = dirs.iter().find(|d| {
                config_dir.as_deref().is_some_and(|c| d.root == c) || backend.is_some() && d.backend == backend
            });
            let Some(claimed) = claimed else { return e.clone() };
            if locate(session_id, Some(std::slice::from_ref(claimed))).is_some() {
                return e.clone();
            }
            let Some(actual) = locate(session_id, None) else { return e.clone() };
            let claim = match &backend {
                Some(b) => format!("backend {b}"),
                None => e.config_dir.clone().unwrap_or_default(),
            };
            let there = match (&actual.origin.backend, &actual.origin.config_dir) {
                (Some(b), _) if !b.is_empty() => format!("backend {b}"),
                (_, Some(c)) => c.clone(),
                _ => "the default account".to_string(),
            };
            warn(format!(
                "{}: the manifest says {claim}, but session {}… is only there as a trailer — resuming it from {there}, where the conversation is",
                e.name,
                head(session_id, 8)
            ));
            RestoreEntry { backend: actual.origin.backend.clone(), config_dir: actual.origin.config_dir.clone(), ..e.clone() }
        })
        .collect()
}

/// An error a planning callback ran into. The TS threw it out of the planner; the Rust planner's callbacks cannot
/// fail, so it is kept here (the first one) and returned by [`PlanError::into_result`] once planning is done.
#[derive(Default)]
pub struct PlanError(RefCell<Option<anyhow::Error>>);

impl PlanError {
    fn keep(&self, e: anyhow::Error) {
        let mut slot = self.0.borrow_mut();
        if slot.is_none() {
            *slot = Some(e);
        }
    }
    pub fn into_result(self) -> Result<()> {
        match self.0.into_inner() {
            Some(e) => Err(e),
            None => Ok(()),
        }
    }
}

/// What [`build_plan_deps`] reads from.
pub struct PlanDepsOpts<'a> {
    /// The terminal snapshot taken before planning (`tabsById`, `tabNames`).
    pub data: &'a AllData,
    pub scope_tab_ids: HashSet<String>,
    pub current_tab_id: String,
    pub create_missing: bool,
    /// Which Claude config dirs to search. `All`: every one on the machine (the TS default).
    pub session_scope: ConfigDirScope,
    /// The process table, or `None` where there isn't one to read.
    pub proc_rows: Option<&'a [ProcRow]>,
}

/// Wire an adapter up as the planner's read-only view of the terminal.
///
/// Every dependency here is a read. Dry and real runs share this wiring verbatim, which is what makes `--dry`
/// faithful: the same lookups, the same status probes, the same empty-scrollback confirmations, the same decisions — a
/// dry run simply stops before anything is executed.
pub fn build_plan_deps<'a>(adapter: &'a dyn TerminalAdapter, opts: PlanDepsOpts<'a>, error: &'a PlanError) -> PlanDeps<'a> {
    let data = opts.data;
    let tabs_by_id = &data.tabs_by_id;
    let codex_sessions = read_codex_sessions(None);
    let mut live: Option<HashMap<String, Vec<u32>>> = opts.proc_rows.map(|rows| {
        let mut m = live_session_pids(rows);
        m.extend(codex_live_session_pids(rows));
        m
    });
    // A placeholder waiting on a session holds it as surely as a running Claude does: restoring that session again
    // elsewhere would put two tabs on it, and waking either would start a second Claude on one transcript.
    if let (Some(live), Some(rows)) = (live.as_mut(), opts.proc_rows) {
        for (id, ph) in placeholder_sessions(rows) {
            if !ph.woken {
                live.entry(id).or_default().push(ph.pid);
            }
        }
    }
    let term_of = move |tab_id: &str| -> Option<&'a Block> { tabs_by_id.get(tab_id).and_then(|bs| bs.iter().find(|b| b.view == "term")) };
    // Tabs that are suspended right now, by positive evidence. A dormant one — registered, but with no placeholder
    // process — is deliberately NOT reported as suspended here: its tab holds nothing wakeable, so the planner must
    // see it for what it is (a dead or bare tab) and recreate it, which `registered_suspended` turns into recreating
    // it as a placeholder.
    let suspended_now = suspended_tabs_in(adapter, data, opts.proc_rows);
    let suspended_blocks: HashSet<String> = suspended_now
        .iter()
        .filter(|(_, m)| !m.dormant)
        .filter_map(|(tab_id, _)| term_of(tab_id).map(|b| b.blockid.clone()))
        .collect();
    let registered: HashSet<String> = read_records(None).into_iter().map(|r| r.session_id.to_lowercase()).collect();
    // Whether this backend reports pids at all. Asked of the whole snapshot rather than per tab, so we can tell "this
    // tab has no process" from "this plugin is too old to say" without a capability probe: if any tab reports a pid,
    // the ones that don't are genuinely process-less.
    let reports_pids = tabs_by_id.values().any(|blocks| blocks.iter().any(|b| b.pid.is_some()));
    // Terminal blocks with a live Codex in them. The screen alone would also read as Codex after Codex had exited, so
    // it only counts with a process under it.
    let codex_blocks: HashSet<String> = match opts.proc_rows {
        Some(rows) => {
            let tabs: Vec<ProcTab> = data
                .tab_order
                .iter()
                .filter_map(|tab_id| {
                    let b = term_of(tab_id)?;
                    Some(ProcTab {
                        tab_id: tab_id.clone(),
                        name: data.tab_names.get(tab_id).cloned().unwrap_or_default(),
                        shell_pid: b.shell_pid,
                        cwd: b.meta_get("cmd:cwd").map(str::to_string),
                    })
                })
                .collect();
            match_codex_tabs(&tabs, rows, &codex_sessions).keys().filter_map(|tab_id| term_of(tab_id).map(|b| b.blockid.clone())).collect()
        }
        None => HashSet::new(),
    };
    let has_rows = opts.proc_rows.is_some();
    // Looked at twice, so one pid a busy computer failed to report can't get a live tab closed.
    let gone = gone_tabs(adapter, data, opts.proc_rows);
    let unsure = gone.unsure.clone();
    let tab_of_block: HashMap<String, String> =
        data.tab_order.iter().filter_map(|t| term_of(t).map(|b| (b.blockid.clone(), t.clone()))).collect();
    let scope = opts.session_scope;
    let by_name = RefCell::new(None);

    PlanDeps {
        current_tab_id: opts.current_tab_id,
        scope_tab_ids: opts.scope_tab_ids,
        has_live_process: Box::new(move |tab_id| {
            if unsure.contains(tab_id) {
                return Some(true);
            }
            let blocks = tabs_by_id.get(tab_id).map(Vec::as_slice).unwrap_or(&[]);
            // `stable-pid`: the tab's own shell, so alive-or-not is a real answer.
            if let Some(shell) = blocks.iter().find_map(|b| b.shell_pid) {
                return Some(pid_alive(shell));
            }
            if !reports_pids {
                return None;
            }
            Some(blocks.iter().any(|b| b.pid.is_some()))
        }),
        // Exact-name only: a longer-named live tab (`work-login`) must never be taken as proof that
        // `work`'s tab already exists.
        match_tabs: Box::new(move |name| match adapter.resolve_tab(name, &data.tab_order, &data.tab_names, true) {
            Ok(ids) => ids,
            Err(e) => {
                error.keep(e);
                vec![]
            }
        }),
        term_block_of: Box::new(move |tab_id| term_of(tab_id).map(|b| b.blockid.clone())),
        status_of: Box::new(move |block_id| {
            if suspended_blocks.contains(block_id) {
                return SessionStatus::Suspended;
            }
            let status = match adapter.detect_session_status(block_id) {
                Ok(s) => s,
                Err(e) => {
                    error.keep(e);
                    return SessionStatus::Unreadable;
                }
            };
            // A Codex tab is "already running" as a Claude one is; it used to read as a session live "in another
            // tab" — its own (restart-tabby, 2026-10-26).
            if status != SessionStatus::Active && status != SessionStatus::Idle && codex_blocks.contains(block_id) {
                if let Some(cx) = codex_status(&adapter.scrollback(block_id, 80)) {
                    return cx;
                }
            }
            // The on-screen marker alone, contradicted by the process table (no placeholder anywhere for that tab),
            // is a stale screen — let the planner treat the tab as the shell it now is.
            let status = if status == SessionStatus::Suspended && has_rows { SessionStatus::Terminal } else { status };
            tab_of_block.get(block_id).map(|t| gone.status(t, status)).unwrap_or(status)
        }),
        confirm_empty: Box::new(move |block_id| adapter.confirm_scrollback_empty(block_id, 3, 500)),
        resolve_session: Box::new(move |entry| match resolve_entry_session(entry, &scope, &codex_sessions, &by_name) {
            Ok(s) => s,
            Err(e) => {
                error.keep(e);
                None
            }
        }),
        live_session_pids: live.map(|live| Box::new(move |id: &str| live.get(id).cloned().unwrap_or_default()) as Box<dyn Fn(&str) -> Vec<u32>>),
        create_missing: opts.create_missing,
        registered_suspended: Some(Box::new(move |id| registered.contains(&id.to_lowercase()))),
    }
}

/// Find the session an entry should resume, and which Claude config dir it lives in. Every shape reports its origin:
/// a session found in a backend's own config dir has to be relaunched with that backend's env, or
/// `claude --resume <id>` quietly starts a new conversation because the id isn't there.
///
/// Three shapes, in descending order of confidence:
///   - an explicit id from a manifest (expanded from a prefix if needed, and located on disk so its config dir is
///     known even when the manifest didn't record one);
///   - a directory, which resolves worktree-aware and newest-first, so a `--worktree` tab picks its worktree session
///     over a stale repo-root one;
///   - name only, which searches every project in every config dir and takes the newest match. `by_name` keeps that
///     search from one entry to the next.
fn resolve_entry_session(
    entry: &RestoreEntry,
    scope: &ConfigDirScope,
    codex_sessions: &[CodexSession],
    by_name: &RefCell<Option<NamedSessionSearch>>,
) -> Result<Option<ResolvedSession>> {
    if entry.engine == Some(Engine::Codex) {
        let hit = codex_sessions.iter().find(|s| Some(&s.id) == entry.session_id.as_ref());
        return Ok(hit.map(|h| ResolvedSession {
            id: h.id.clone(),
            dir: entry.dir.clone().unwrap_or_else(|| h.cwd.clone()),
            backend: None,
            config_dir: None,
        }));
    }
    let dir = entry.dir.as_deref().filter(|s| !s.is_empty());
    if let Some(session_id) = entry.session_id.as_deref().filter(|s| !s.is_empty()) {
        let located = match locate_session_by_id(session_id, dir, scope)? {
            Some(l) => Some(l),
            None => locate_session_by_id(session_id, None, scope)?,
        };
        let id = located.as_ref().map(|l| l.id.clone()).unwrap_or_else(|| session_id.to_string());
        // The manifest's dir is a snapshot of a tab's cwd, and can be wrong in a way that repeats itself every
        // restart. The transcript says where the conversation ran (session_dir.rs).
        let transcript = locate_transcript_file(&id, scope)?.map(|t| t.file);
        let where_ = session_dir_from_transcript(transcript.as_deref(), dir);
        if let Some(overruled) = where_.as_ref().and_then(|w| w.overruled.as_ref()) {
            log::warn(format!(
                "  {} — the manifest says {overruled}, but session {} ran in {}; resuming it there.",
                entry.name,
                short_id(Some(&id)),
                where_.as_ref().map(|w| w.dir.as_str()).unwrap_or("")
            ));
        }
        let (backend, config_dir) = match located {
            Some(l) => (l.origin.backend, l.origin.config_dir),
            None => (None, None),
        };
        return Ok(Some(ResolvedSession {
            id,
            dir: where_.map(|w| w.dir).unwrap_or_else(|| std::env::current_dir().map(|d| d.to_string_lossy().to_string()).unwrap_or_default()),
            backend,
            config_dir,
        }));
    }

    if let Some(dir) = dir {
        let hit = resolve_tab_session(dir, &entry.name, scope)?;
        return Ok(hit.map(|h| ResolvedSession { id: h.id, dir: h.dir, backend: h.origin.backend, config_dir: h.origin.config_dir }));
    }

    let mut by_name = by_name.borrow_mut();
    let search = match by_name.as_mut() {
        Some(s) => s,
        None => {
            // Said before the reading starts: on a long history this can take a while.
            log::info("Looking for each tab's session by name, newest first…");
            by_name.insert(NamedSessionSearch::new(scope)?)
        }
    };
    let Some(hit) = search.find(&entry.name) else { return Ok(None) };
    // Say where it ran: a name can exist in several projects, and with several Claude accounts in play "newest" can
    // be a different one than the user expected.
    let where_ = match &hit.origin.backend {
        Some(b) if !b.is_empty() => format!("{}, backend {b}", hit.dir),
        _ => hit.dir.clone(),
    };
    log::log(format!("  {} — newest session with this name: {} ({where_})", entry.name, short_id(Some(&hit.id))));
    Ok(Some(ResolvedSession { id: hit.id, dir: hit.dir, backend: hit.origin.backend, config_dir: hit.origin.config_dir }))
}

/// `abcdef01…`, or `fresh` for no session. Shared with `restart`.
pub fn short_id(id: Option<&str>) -> String {
    match id.filter(|s| !s.is_empty()) {
        Some(id) => format!("{}…", head(id, 8)),
        None => "fresh".to_string(),
    }
}

/// Which Claude account a decision will use, when it isn't the default one. Shown because "resumed the right session
/// under the wrong account" is otherwise indistinguishable from success until you look inside the tab.
pub fn origin_note(p: &PlannedEntry) -> String {
    if let Some(b) = p.backend.as_deref().filter(|s| !s.is_empty()) {
        return format!(" [backend: {b}]");
    }
    if let Some(c) = p.config_dir.as_deref().filter(|s| !s.is_empty()) {
        return format!(" [config dir: {c}]");
    }
    String::new()
}

/// The permission mode a decision will relaunch with, when the entry recorded one. Shown because it overrides the
/// configured `claude.flags` for that tab, and a tab silently coming back in a different mode than it was in is the
/// whole reason this is captured.
pub fn mode_note(p: &PlannedEntry) -> String {
    match p.permission_mode {
        Some(m) => format!(" [mode: {}]", m.as_str()),
        None => String::new(),
    }
}

fn sid(p: &PlannedEntry) -> String {
    short_id(p.session_id.as_deref())
}

/// `${p.dir}` (JS prints `undefined` for a missing one).
fn dir_text(p: &PlannedEntry) -> &str {
    p.dir.as_deref().unwrap_or("undefined")
}

fn is_suspended(p: &PlannedEntry) -> bool {
    p.suspended == Some(true)
}

/// The per-entry decision line, worded for a dry run or a real one.
pub fn describe_decision(p: &PlannedEntry, dry: bool) -> String {
    match p.action {
        RestoreAction::CurrentTab => "— current tab, already present".into(),
        RestoreAction::AlreadyRunning => "— already running, skipping".into(),
        RestoreAction::Ambiguous => "— multiple matching tabs, skipping".into(),
        RestoreAction::NoTerminal => "— no terminal block in tab, skipping".into(),
        RestoreAction::NoSession => format!(
            "— no session found{}, skipping",
            p.entry.dir.as_deref().filter(|s| !s.is_empty()).map(|d| format!(" in {d}")).unwrap_or_default()
        ),
        RestoreAction::Unreadable => "— could not read this tab, but its process is running; leaving it alone".into(),
        RestoreAction::Attach => {
            if is_suspended(p) {
                format!(
                    "→ {} {} into existing tab (placeholder){}",
                    if dry { "would suspend" } else { "suspending" },
                    sid(p),
                    origin_note(p)
                )
            } else {
                format!(
                    "→ {} {} in existing tab{}{}",
                    if dry { "would resume" } else { "resuming" },
                    sid(p),
                    origin_note(p),
                    mode_note(p)
                )
            }
        }
        RestoreAction::Recreate => format!(
            "→ {} empty tab (no process) with {} in {}{}{}{}",
            if dry { "would recreate" } else { "recreating" },
            sid(p),
            dir_text(p),
            if is_suspended(p) { ", suspended" } else { "" },
            origin_note(p),
            mode_note(p)
        ),
        RestoreAction::Duplicate => {
            if p.close_tab_id.is_some() {
                format!("— duplicate empty tab, {} (already restoring one)", if dry { "would close" } else { "closing" })
            } else {
                "— duplicate entry, skipping (already restoring one)".into()
            }
        }
        RestoreAction::Spawn => format!(
            "→ {} new {}tab in {} ({}){}{}",
            if dry { "would spawn" } else { "spawning" },
            if is_suspended(p) { "SUSPENDED " } else { "" },
            dir_text(p),
            sid(p),
            origin_note(p),
            mode_note(p)
        ),
        RestoreAction::Missing => "— no existing tab; pass --create-missing to spawn one".into(),
        RestoreAction::DuplicateSession => {
            format!("— session {} is already being restored by an earlier entry, skipping", sid(p))
        }
        RestoreAction::SessionLive => format!(
            "— session {} is already running (or suspended) in another tab, skipping (a second Claude on one transcript)",
            sid(p)
        ),
        RestoreAction::Suspended => "— suspended, leaving it asleep".into(),
    }
}

/// Initial summary text. Execution overwrites it for entries it acts on.
pub fn summarize_decision(p: &PlannedEntry, dry: bool) -> String {
    match p.action {
        RestoreAction::CurrentTab => "current tab — already present".into(),
        RestoreAction::AlreadyRunning => "already running".into(),
        RestoreAction::Ambiguous => "ambiguous (multiple tabs)".into(),
        RestoreAction::NoTerminal => "no terminal block in tab".into(),
        RestoreAction::NoSession => "no matching session".into(),
        RestoreAction::Unreadable => "unreadable, process alive — left alone".into(),
        RestoreAction::Attach => {
            if dry {
                format!("dry run: attach {}{}", sid(p), origin_note(p))
            } else {
                "sent".into()
            }
        }
        RestoreAction::Recreate => {
            if dry {
                format!("dry run: recreate ({}){}", sid(p), origin_note(p))
            } else {
                "queued for recreate".into()
            }
        }
        RestoreAction::Duplicate => {
            if p.close_tab_id.is_some() {
                if dry { "dry run: close duplicate empty tab" } else { "duplicate empty tab — closed" }.into()
            } else {
                "duplicate entry — skipped".into()
            }
        }
        RestoreAction::Spawn => {
            if dry {
                format!("dry run: spawn ({}){}", sid(p), origin_note(p))
            } else {
                "queued for spawn".into()
            }
        }
        RestoreAction::Missing => "missing (skipped, no --create-missing)".into(),
        RestoreAction::DuplicateSession => format!("duplicate of session {} — skipped", sid(p)),
        RestoreAction::SessionLive => format!("session {} already live elsewhere — skipped", sid(p)),
        RestoreAction::Suspended => "suspended — left asleep".into(),
    }
}

/// What actually became of one entry. Distinct from the display string so the final count is derived from facts
/// rather than parsed back out of prose.
///
/// `Unverified` is a first-class outcome and not a rounding error: a tab can be up with its process running while its
/// session is not yet confirmable, and calling that either "restored" or "failed" is a lie in one direction or the
/// other. It is the honest third answer.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum RestoreOutcome {
    Restored,
    Failed,
    Unverified,
    Skipped,
}

/// The outcome an action implies before execution — pending, or never acted on.
pub fn planned_outcome(action: RestoreAction) -> RestoreOutcome {
    match action {
        RestoreAction::Attach | RestoreAction::Recreate | RestoreAction::Spawn => RestoreOutcome::Unverified,
        _ => RestoreOutcome::Skipped,
    }
}

/// The count line, built from outcomes rather than from hope.
///
/// The line this replaces read "78 spawned, 0 failed" while one tab was absent entirely and another had come back
/// with no session — a summary computed from "did the spawn call return?", which cannot report a failure that happens
/// after it returns. Every category is printed, including the zeroes, because "0 failed" only means something when it
/// was possible for it to say otherwise.
pub fn summarize_outcomes(outcomes: &[RestoreOutcome]) -> String {
    let n = |o: RestoreOutcome| outcomes.iter().filter(|x| **x == o).count();
    let mut parts = vec![
        format!("{} verified", n(RestoreOutcome::Restored)),
        format!("{} unconfirmed", n(RestoreOutcome::Unverified)),
        format!("{} failed", n(RestoreOutcome::Failed)),
    ];
    let skipped = n(RestoreOutcome::Skipped);
    if skipped > 0 {
        parts.push(format!("{skipped} not acted on"));
    }
    parts.join(", ")
}

/// What a post-spawn check found out about one tab.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct SpawnEvidence {
    /// Is the tab still in the tab list at all?
    pub tab_present: bool,
    /// Does it hold a terminal block?
    pub has_term_block: bool,
    /// Whether a process is running — `None` when the backend can't say.
    pub has_process: Option<bool>,
    /// The session this entry asked to resume, if any.
    pub requested_session_id: Option<String>,
    /// The session now resolvable for the tab's name and directory, if any.
    pub resolved_session_id: Option<String>,
    /// Whether a live Claude's argv says `--resume <requested_session_id>`. `None` where there is no process table to
    /// read.
    pub launched_live: Option<bool>,
}

#[derive(Debug, Clone, PartialEq)]
pub struct SpawnVerdict {
    pub outcome: RestoreOutcome,
    /// The per-entry line, replacing the optimistic one written at spawn time.
    pub note: String,
}

/// Judge a spawned tab from what the terminal and the transcripts say afterwards.
///
/// Pure, because these are the rules that decide whether a restore is reported as successful, and they should be
/// readable and testable without a terminal or a 78-tab fleet. Each branch is a failure that has actually been
/// observed and reported as success.
pub fn judge_spawn(e: &SpawnEvidence) -> SpawnVerdict {
    let v = |outcome, note: String| SpawnVerdict { outcome, note };
    if !e.tab_present {
        return v(RestoreOutcome::Failed, "✘ spawn returned but the tab is not in the tab list".into());
    }
    if !e.has_term_block {
        return v(RestoreOutcome::Failed, "✘ tab exists but has no terminal in it".into());
    }
    if e.has_process == Some(false) {
        return v(RestoreOutcome::Failed, "✘ tab exists but nothing is running in it".into());
    }
    let requested = e.requested_session_id.as_deref().filter(|s| !s.is_empty());
    let resolved = e.resolved_session_id.as_deref().filter(|s| !s.is_empty());

    // A resume that quietly started a NEW conversation is the loss that hurts: the tab looks perfect and the context
    // is gone. It shows up as a different session id now answering to this tab's name.
    if let (Some(req), Some(res)) = (requested, resolved) {
        if res != req {
            return v(
                RestoreOutcome::Failed,
                format!(
                    "✘ came back as a DIFFERENT session ({}…, asked for {}…) — it started a fresh conversation instead of resuming, so the context is not restored",
                    head(res, 8),
                    head(req, 8)
                ),
            );
        }
    }

    // The process was launched on the id we asked for, and nothing on disk contradicts it (the check above). No need
    // to wait for a title to be written.
    if let (Some(true), Some(req)) = (e.launched_live, requested) {
        return v(RestoreOutcome::Restored, format!("✔ verified running {}… (from its process)", head(req, 8)));
    }

    let Some(resolved) = resolved else {
        return v(
            RestoreOutcome::Unverified,
            if e.has_process == Some(true) {
                "? running, but no session is on disk for it yet — check it before relying on its context".into()
            } else {
                "? tab is there; neither its process nor its session could be confirmed".into()
            },
        );
    };

    v(RestoreOutcome::Restored, format!("✔ verified running {}…", head(resolved, 8)))
}

/// How long a Claude launched on the requested id must stay alive before that counts as proof. Measured: three tabs
/// were reported "✔ verified running … (from its process)" by a check that saw `claude --resume <id>` in the process
/// table — and every one of them printed "No conversation found with session ID" and exited a second later, because
/// its session was in a different Claude account. A process that has appeared proves the launch, not the resume.
pub const LAUNCH_SUSTAIN_MS: i64 = 6000;

/// What the process table has shown for one entry across verification rounds.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct LaunchObservation {
    /// Is a Claude launched on the id running now? `None`: no process table.
    pub live: Option<bool>,
    /// When it was first seen running in the current unbroken stretch.
    pub first_seen_at: Option<i64>,
    /// Was it ever seen running during this verification?
    pub ever_seen: bool,
    pub now: i64,
    /// Last round before the deadline: a verdict is required.
    pub final_round: bool,
    /// Recent screen text, only to explain a failure — never to decide one.
    pub screen: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum LaunchJudgement {
    Ok,
    Wait,
    Unknown,
    Failed(String),
}

/// Has the Claude this entry launched actually stayed up? Pure.
///
/// The screen never decides it: a tab resumed in place still carries the old "No conversation found" in its
/// scrollback above a healthy Claude. It is only quoted when the process is gone, to say why.
pub fn judge_launch(o: &LaunchObservation, session_id: &str) -> LaunchJudgement {
    let Some(live) = o.live else { return LaunchJudgement::Unknown };
    if live {
        let sustained = o.first_seen_at.is_some_and(|at| o.now - at >= LAUNCH_SUSTAIN_MS);
        return if sustained || o.final_round { LaunchJudgement::Ok } else { LaunchJudgement::Wait };
    }
    let why = if o.screen.as_deref().is_some_and(|s| s.contains("No conversation found")) {
        format!(
            " — Claude said \"No conversation found\": session {}… is not in the Claude account it was launched under",
            head(session_id, 8)
        )
    } else {
        String::new()
    };
    if o.ever_seen {
        return LaunchJudgement::Failed(format!("✘ Claude started on {}… and then exited{why}", head(session_id, 8)));
    }
    if o.final_round {
        return LaunchJudgement::Failed(format!(
            "✘ no Claude running {}… after {}s{why}",
            head(session_id, 8),
            VERIFY_DEADLINE_MS / 1000
        ));
    }
    LaunchJudgement::Wait
}

/// The verdict for a tab whose Claude runs, but stands on *This session belongs to another account*: the process is
/// there and the session is on disk, so every other check calls it restored.
fn waits_on_account_question(adapter: &dyn TerminalAdapter, block_id: Option<&str>) -> Option<SpawnVerdict> {
    account_question(&read_tab(adapter, block_id?, 40)).map(|_| SpawnVerdict {
        outcome: RestoreOutcome::Unverified,
        note: "? waiting on you: this conversation belongs to another account than the one signed in there — answer in the tab".into(),
    })
}

/// How long to let a freshly spawned tab settle before verifying it.
///
/// Two things have to have happened: the process has to exist (immediate when the backend advertises
/// `spawn-waits-for-pty`, a second or so otherwise), and Claude has to have written its `custom-title` line, which is
/// what makes the session findable by name. Too short a wait turns healthy tabs into `unconfirmed`, which is noise;
/// this is deliberately generous because the check runs once for the whole fleet, not once per tab.
const VERIFY_SETTLE_MS: u64 = 4000;

/// How long verification keeps re-checking an entry that isn't confirmed yet.
///
/// Measured: a restore under load (load average 35–65, 50+ Claude processes) reported a tab as "did not come back"
/// that was running, with `--resume`, the whole time — a single look at 4s saw no process for a tab whose PTY had not
/// attached yet, and the plugin itself only waits 20s for that. So nothing is declared failed before this has passed,
/// and the check re-reads every few seconds rather than once.
const VERIFY_DEADLINE_MS: u64 = 45_000;
const VERIFY_POLL_MS: u64 = 3000;

/// Initial wait before the first attach check.
const ATTACH_SETTLE_MS: u64 = 10_000;

/// The waits above, in one place a test can shorten. Production never changes them; the fake-terminal test of a whole
/// restore would otherwise spend a minute sleeping through verification it doesn't care about.
pub struct RestoreTiming {
    pub verify_settle_ms: AtomicU64,
    pub verify_deadline_ms: AtomicU64,
    pub verify_poll_ms: AtomicU64,
    pub attach_settle_ms: AtomicU64,
}

pub static RESTORE_TIMING: RestoreTiming = RestoreTiming {
    verify_settle_ms: AtomicU64::new(VERIFY_SETTLE_MS),
    verify_deadline_ms: AtomicU64::new(VERIFY_DEADLINE_MS),
    verify_poll_ms: AtomicU64::new(VERIFY_POLL_MS),
    attach_settle_ms: AtomicU64::new(ATTACH_SETTLE_MS),
};

fn timing(v: &AtomicU64) -> u64 {
    v.load(Ordering::Relaxed)
}

fn sleep(ms: u64) {
    std::thread::sleep(Duration::from_millis(ms));
}

/// What spawning one entry came to.
struct SpawnDone {
    result: String,
    outcome: RestoreOutcome,
    new_tab_id: Option<String>,
}

/// Carry out a plan. Only ever called for a real (non-dry) run. `base_order` is the bar as it was before the restore
/// (see build_desired_order); `tabs_by_id` the snapshot taken before planning.
fn execute_plan(
    adapter: &dyn TerminalAdapter,
    plan: &[PlannedEntry],
    results: &mut [String],
    outcomes: &mut [RestoreOutcome],
    base_order: &[String],
    tabs_by_id: &HashMap<String, Vec<Block>>,
    spawn_session: SpawnSession,
) -> Result<()> {
    let config = load_config();
    let extra_flags = config.claude.flags.iter().map(|f| shell_quote_arg(f)).collect::<Vec<_>>().join(" ");

    // Probe before any socket teardown; adapters without the notion report none.
    let capabilities = adapter.backend_capabilities().unwrap_or_default();
    let spawn_waits_for_pty = capabilities.iter().any(|c| c == CAP_SPAWN_WAITS_FOR_PTY);

    // old tab id → the tab that replaced it, or None when it just went away.
    let mut replacements: HashMap<String, Option<String>> = HashMap::new();
    let mut final_tab_id: HashMap<usize, String> = HashMap::new();
    for (i, p) in plan.iter().enumerate() {
        if let Some(t) = &p.tab_id {
            if p.action != RestoreAction::Recreate && p.action != RestoreAction::Duplicate {
                final_tab_id.insert(i, t.clone());
            }
        }
    }

    // -- attach: send the resume into tabs that still have a live shell --
    // Suspended attaches get the placeholder instead, and are verified from the process table below rather than by
    // waiting for a Claude to start.
    let asleep: Vec<usize> = (0..plan.len()).filter(|&i| plan[i].action == RestoreAction::Attach && is_suspended(&plan[i])).collect();
    let by_new_tab = capabilities.iter().any(|c| c == CAP_SUSPEND_BY_NEW_TAB);
    for &i in &asleep {
        let p = &plan[i];
        let color = color_for_entry(p, &config);
        let block_id = p.block_id.clone().unwrap_or_default();
        let tab_id = p.tab_id.clone().unwrap_or_default();
        let attempt = (|| -> Result<Option<String>> {
            if by_new_tab {
                // Not typed into the tab's shell where that is not dependable (see CAP_SUSPEND_BY_NEW_TAB): the tab
                // is replaced by one running the placeholder as its launch command.
                adapter.delete_block(&block_id)?;
                wait_for_tab_exit(adapter, &tab_id, None, 10_000, 250);
                return Ok(Some(open_placeholder_tab(adapter, &placeholder_record_of(p), false, color.clone())?));
            }
            if let Some(c) = &color {
                apply_tab_color(adapter, &tab_id, c.as_deref())?;
            }
            install_placeholder_in_shell(adapter, &block_id, &tab_id, &placeholder_record_of(p))?;
            Ok(None)
        })();
        match attempt {
            Ok(Some(new_tab)) => {
                final_tab_id.insert(i, new_tab);
                results[i] = "… placeholder tab opened, not yet verified".into();
            }
            Ok(None) => results[i] = "… placeholder sent, not yet verified".into(),
            Err(err) => {
                results[i] = format!("✘ could not suspend: {err}");
                outcomes[i] = RestoreOutcome::Failed;
            }
        }
    }
    let attached: Vec<usize> = (0..plan.len()).filter(|&i| plan[i].action == RestoreAction::Attach && !is_suspended(&plan[i])).collect();
    for &i in &attached {
        let p = &plan[i];
        // Colour these too, not just the recreated ones. Whether a tab is attached or recreated turns on whether its
        // shell happens to be alive, which after a terminal restart comes down to which tabs got focused first — so
        // colouring only the recreate path makes a restored fleet come back half-coloured, in an order the user has
        // no reason to predict.
        if let Some(c) = color_for_entry(p, &config) {
            apply_tab_color(adapter, p.tab_id.as_deref().unwrap_or(""), c.as_deref())?;
        }
        adapter.send_input(p.block_id.as_deref().unwrap_or(""), &(typed_line(adapter, &build_resume_command(p, &extra_flags)?) + "\r"))?;
        sleep(500);
    }

    // -- close the tabs we're replacing or dropping --
    for p in plan {
        let Some(close) = &p.close_tab_id else { continue };
        for b in tabs_by_id.get(close).map(Vec::as_slice).unwrap_or(&[]) {
            adapter.delete_block(&b.blockid)?;
        }
        replacements.insert(close.clone(), None);
    }

    // -- verify the attaches actually started Claude --
    if !attached.is_empty() {
        log::info("Waiting for sessions to start…");
        sleep(timing(&RESTORE_TIMING.attach_settle_ms));
        let mut launches = LaunchTracker::new(adapter);
        poll_until_settled(
            &attached,
            |i, final_round| {
                let p = &plan[i];
                if let Some(waiting) = waits_on_account_question(adapter, p.block_id.as_deref()) {
                    return Ok(Some(waiting));
                }
                // The process's own argv is the strongest answer — once it has stayed up (see LAUNCH_SUSTAIN_MS). It
                // needs no readable screen and no title on disk.
                if let Some(sid) = p.session_id.as_deref().filter(|s| !s.is_empty()) {
                    match launches.judge(i, sid, p.block_id.as_deref(), final_round) {
                        LaunchJudgement::Failed(note) => return Ok(Some(SpawnVerdict { outcome: RestoreOutcome::Failed, note })),
                        LaunchJudgement::Ok => {
                            return Ok(Some(SpawnVerdict {
                                outcome: RestoreOutcome::Restored,
                                note: format!("✔ resumed {}, running", short_id(Some(sid))),
                            }))
                        }
                        // A screen reading "idle" is not enough while the process is unproven: it can be the frame
                        // the exiting Claude left behind.
                        LaunchJudgement::Wait => return Ok(None),
                        LaunchJudgement::Unknown => {}
                    }
                }
                let status = adapter.detect_session_status(p.block_id.as_deref().unwrap_or(""))?;
                if status == SessionStatus::Active || status == SessionStatus::Idle {
                    return Ok(Some(SpawnVerdict { outcome: RestoreOutcome::Restored, note: "✔ running".into() }));
                }
                if !final_round {
                    return Ok(None);
                }
                if status == SessionStatus::Unreadable {
                    // Readability is not liveness (see session_status.rs) — an empty capture is a statement about the
                    // capture. Neither pass nor fail.
                    return Ok(Some(SpawnVerdict { outcome: RestoreOutcome::Unverified, note: "? no output captured — check it yourself".into() }));
                }
                Ok(Some(SpawnVerdict {
                    outcome: RestoreOutcome::Failed,
                    note: format!("✘ no Claude started within {}s", VERIFY_DEADLINE_MS / 1000),
                }))
            },
            results,
            outcomes,
            reset_title_index_cache,
        )?;
    }

    adapter.close_socket();

    // -- spawn: recreated empty tabs and brand-new ones, in plan order --
    let to_spawn: Vec<usize> =
        (0..plan.len()).filter(|&i| matches!(plan[i].action, RestoreAction::Recreate | RestoreAction::Spawn)).collect();
    if !to_spawn.is_empty() {
        let recreates = to_spawn.iter().filter(|&&i| plan[i].action == RestoreAction::Recreate).count();
        if recreates > 0 {
            log::info(format!("Recreating {recreates} empty tab(s)…"));
        }

        let spawn_one = |p: &PlannedEntry| -> SpawnDone {
            if is_suspended(p) {
                return match open_placeholder_tab(adapter, &placeholder_record_of(p), false, color_for_entry(p, &config)) {
                    Ok(new_tab_id) => SpawnDone {
                        result: format!(
                            "… {} suspended [{}], not yet verified",
                            if p.action == RestoreAction::Recreate { "recreated" } else { "spawned" },
                            head(&new_tab_id, 8)
                        ),
                        outcome: RestoreOutcome::Unverified,
                        new_tab_id: Some(new_tab_id),
                    },
                    Err(err) => SpawnDone {
                        result: format!("✘ {} (suspended) failed: {err}", p.action.as_str()),
                        outcome: RestoreOutcome::Failed,
                        new_tab_id: None,
                    },
                };
            }
            let opened = (|| -> Result<String> {
                let claude_cmd = match p.session_id.as_deref().filter(|s| !s.is_empty()) {
                    Some(id) => format!("claude --resume {id} --name {}{}", json_str(&p.entry.name), permission_mode_flag(p)),
                    // A fresh Claude still honours the captured mode: the manifest asked for this tab, and the mode
                    // is part of what it asked for.
                    None => format!("claude{}", permission_mode_flag(p)),
                };
                let launch = launch_env_for_session(p.backend.as_deref(), p.config_dir.as_deref(), p.session_id.as_deref());
                if p.entry.engine == Some(Engine::Codex) {
                    return open_codex_session(&OpenCodexOptions {
                        tab_name: p.entry.name.clone(),
                        dir: p.dir.clone().unwrap_or_default(),
                        resume_id: p.session_id.clone(),
                        color: color_for_entry(p, &config),
                        ..Default::default()
                    });
                }
                spawn_session(&OpenSessionOptions {
                    tab_name: p.entry.name.clone(),
                    dir: p.dir.clone().unwrap_or_default(),
                    claude_cmd,
                    env_vars: launch.env,
                    model_override: launch.model,
                    color: color_for_entry(p, &config),
                    // Spawned tabs append; the whole bar is reordered below, so don't insert after-active here.
                    tail_delay_ms: Some(500),
                    ..Default::default()
                })
            })();
            match opened {
                Ok(new_tab_id) => {
                    let verb = if p.action == RestoreAction::Recreate { "recreated" } else { "spawned" };
                    // Provisional: the spawn call returning is not the tab working, which is the whole reason for the
                    // verification pass below.
                    SpawnDone {
                        result: format!("… {verb} [{}] ({}), not yet verified", head(&new_tab_id, 8), sid(p)),
                        outcome: RestoreOutcome::Unverified,
                        new_tab_id: Some(new_tab_id),
                    }
                }
                Err(err) => SpawnDone {
                    result: format!("✘ {} failed: {err}", p.action.as_str()),
                    outcome: RestoreOutcome::Failed,
                    new_tab_id: None,
                },
            }
        };

        let mut apply = |i: usize, done: SpawnDone| {
            if let Some(new_tab_id) = done.new_tab_id {
                final_tab_id.insert(i, new_tab_id.clone());
                if let Some(close) = &plan[i].close_tab_id {
                    replacements.insert(close.clone(), Some(new_tab_id));
                }
            }
            results[i] = done.result;
            outcomes[i] = done.outcome;
        };

        // Tabs opened all at once land in the bar in whatever order the terminal took them. That is fine only where
        // the bar can be put in order afterwards.
        let can_reorder = adapter.implements(AdapterMethod::ReorderTabs);
        if spawn_waits_for_pty && can_reorder {
            // The backend serialises creates and doesn't answer until each tab's process is running, so firing them
            // all at once is safe and much faster.
            let spawn_one = &spawn_one;
            let done: Vec<SpawnDone> = std::thread::scope(|s| {
                let handles: Vec<_> = to_spawn.iter().map(|&i| s.spawn(move || spawn_one(&plan[i]))).collect();
                handles.into_iter().map(|h| h.join().expect("spawn thread panicked")).collect()
            });
            for (&i, d) in to_spawn.iter().zip(done) {
                apply(i, d);
            }
        } else {
            // Create one at a time. On the direct-spawn path a new tab needs to stay active long enough to attach its
            // frontend and fork its PTY before the next one steals activation (see SPAWN_SETTLE_MS). The osascript
            // path must be serial regardless — concurrent Cmd+T keystrokes would land in the wrong tab — and
            // self-paces via wait_for_new_block, so it needs no gap. Nor does a backend that answers only once the
            // tab's process runs (Orca, Herdr): it comes here for the order alone.
            let uses_direct_spawn = adapter.implements(AdapterMethod::OpenTabDirect);
            for &i in &to_spawn {
                let d = spawn_one(&plan[i]);
                apply(i, d);
                if uses_direct_spawn && !spawn_waits_for_pty {
                    sleep(SPAWN_SETTLE_MS);
                }
            }
        }
    }

    // -- verify what we just spawned, before claiming any of it worked --
    let awake: Vec<(usize, String)> = to_spawn
        .iter()
        .filter(|&&i| !is_suspended(&plan[i]))
        .filter_map(|&i| final_tab_id.get(&i).map(|t| (i, t.clone())))
        .collect();
    if to_spawn.iter().any(|&i| !is_suspended(&plan[i])) {
        verify_spawns(adapter, plan, &awake, results, outcomes)?;
    }
    let placeholders: Vec<usize> = asleep
        .iter()
        .copied()
        .chain(to_spawn.iter().copied().filter(|&i| is_suspended(&plan[i])))
        .filter(|&i| outcomes[i] != RestoreOutcome::Failed)
        .collect();
    verify_placeholders(plan, &placeholders, results, outcomes);

    // -- rebuild the tab bar --
    // Best-effort: adapters without reorder_tabs keep the append order, and reorder_tabs leaves unlisted tabs in their
    // relative slot, sorted after.
    if adapter.implements(AdapterMethod::ReorderTabs) {
        let finals: Vec<Option<String>> = (0..plan.len()).map(|i| final_tab_id.get(&i).cloned()).collect();
        let desired_order = build_desired_order(&finals, &replacements, base_order);
        if !desired_order.is_empty() {
            if let Some(Err(err)) = adapter.reorder_tabs(&desired_order) {
                log::warn(format!("Could not restore tab order: {err}"));
            }
        }
    }
    Ok(())
}

/// Re-read the terminal after spawning and decide what actually came up.
///
/// This is the fix for a restore that reported "78 spawned, 0 failed" with one tab missing and one stripped of its
/// context. Nothing here trusts the spawn call: the tab list is fetched again, the process is looked for, and the
/// session is resolved from disk — with the title-index cache dropped first, because the cache was built while
/// planning and would happily confirm the pre-restore world.
///
/// One fleet-wide settle, then one round of reads. A per-tab wait would turn a 78-tab restore's verification into
/// minutes.
fn verify_spawns(
    adapter: &dyn TerminalAdapter,
    plan: &[PlannedEntry],
    spawned: &[(usize, String)],
    results: &mut [String],
    outcomes: &mut [RestoreOutcome],
) -> Result<()> {
    if spawned.is_empty() {
        return Ok(());
    }

    log::info(format!("Verifying {} spawned tab(s)…", spawned.len()));
    sleep(timing(&RESTORE_TIMING.verify_settle_ms));

    let tab_of: HashMap<usize, &str> = spawned.iter().map(|(i, t)| (*i, t.as_str())).collect();
    // Names more than one spawn shares. Resolving one of those by name finds the newest session carrying it — the
    // other entry's, as often as not — which judge_spawn would read as "came back as a DIFFERENT session". Their
    // process is the evidence instead.
    let mut name_count: HashMap<&str, usize> = HashMap::new();
    for (i, _) in spawned {
        *name_count.entry(plan[*i].entry.name.as_str()).or_default() += 1;
    }
    let mut launches = LaunchTracker::new(adapter);
    // Re-read the terminal once per round, not once per tab.
    let snapshot: RefCell<Option<HashMap<String, Vec<Block>>>> = RefCell::new(None);
    let indices: Vec<usize> = spawned.iter().map(|(i, _)| *i).collect();

    poll_until_settled(
        &indices,
        |i, final_round| {
            let p = &plan[i];
            let snap = snapshot.borrow();
            // Losing the terminal tells us nothing about the tabs, so they stay `unverified` — reporting them as
            // failed would be as wrong as reporting them as restored.
            let Some(tabs_by_id) = snap.as_ref() else {
                return Ok(if final_round {
                    Some(SpawnVerdict { outcome: RestoreOutcome::Unverified, note: "? could not re-read the tab list".into() })
                } else {
                    None
                });
            };
            let tab_id = tab_of[&i];
            let blocks = tabs_by_id.get(tab_id).map(Vec::as_slice).unwrap_or(&[]);
            let term = blocks.iter().find(|b| b.view == "term");

            let mut resolved_session_id = None;
            if p.entry.engine != Some(Engine::Codex) && name_count.get(p.entry.name.as_str()) == Some(&1) {
                if let Some(dir) = p.dir.as_deref().filter(|s| !s.is_empty()) {
                    // An unreadable projects dir leaves the session unconfirmed, which judge_spawn already treats as
                    // its own answer.
                    resolved_session_id = resolve_tab_session(dir, &p.entry.name, &ConfigDirScope::All).ok().flatten().map(|s| s.id);
                }
            }

            let launch = match p.session_id.as_deref().filter(|s| !s.is_empty()) {
                Some(sid) => launches.judge(i, sid, term.map(|b| b.blockid.as_str()), final_round),
                None => LaunchJudgement::Unknown,
            };
            if let LaunchJudgement::Failed(note) = &launch {
                return Ok(Some(SpawnVerdict { outcome: RestoreOutcome::Failed, note: format!("{note} [{}]", head(tab_id, 8)) }));
            }

            let verdict = judge_spawn(&SpawnEvidence {
                tab_present: !blocks.is_empty(),
                has_term_block: term.is_some(),
                has_process: process_of(term, tabs_by_id),
                requested_session_id: p.session_id.clone(),
                resolved_session_id,
                launched_live: if launch == LaunchJudgement::Ok { Some(true) } else { None },
            });
            // A transcript on disk says the session exists, not that this tab is running it. While the process is
            // unproven, "restored" has to wait.
            if verdict.outcome == RestoreOutcome::Restored && launch == LaunchJudgement::Wait {
                return Ok(None);
            }
            if verdict.outcome == RestoreOutcome::Restored {
                if let Some(w) = waits_on_account_question(adapter, term.map(|b| b.blockid.as_str())) {
                    return Ok(Some(SpawnVerdict { outcome: w.outcome, note: format!("{} [{}]", w.note, head(tab_id, 8)) }));
                }
            }
            // Anything short of confirmed is re-checked until the deadline. A tab that has not attached its PTY yet —
            // which under load can take longer than the plugin's own 20s wait — reads exactly like one that never
            // will, and a false "failed" on a fleet command invites a second restore pass over a healthy tab. Only
            // the deadline turns silence into a verdict.
            if verdict.outcome != RestoreOutcome::Restored && !final_round {
                return Ok(None);
            }
            Ok(Some(SpawnVerdict { outcome: verdict.outcome, note: format!("{} [{}]", verdict.note, head(tab_id, 8)) }))
        },
        results,
        outcomes,
        || {
            reset_title_index_cache();
            let read = match adapter.blocks_list() {
                Ok(blocks) => {
                    let mut m: HashMap<String, Vec<Block>> = HashMap::new();
                    for b in blocks {
                        m.entry(b.tabid.clone()).or_default().push(b);
                    }
                    Some(m)
                }
                Err(err) => {
                    log::warn(format!("Could not re-read the tab list to verify the restore: {err}"));
                    None
                }
            };
            *snapshot.borrow_mut() = read;
        },
    )
}

/// The registry record a suspended restore entry becomes.
fn placeholder_record_of(p: &PlannedEntry) -> SuspendRecord {
    SuspendRecord {
        engine: p.entry.engine,
        session_id: p.session_id.clone().unwrap_or_default(),
        name: p.entry.name.clone(),
        dir: p.dir.clone().unwrap_or_default(),
        backend: p.backend.clone(),
        config_dir: p.config_dir.clone(),
        permission_mode: p.permission_mode,
        ..Default::default()
    }
}

/// Confirm each suspended entry has a placeholder waiting on its session.
///
/// The process table is the whole check: a placeholder names its session in its own argv, so nothing here depends on
/// a tab's screen being readable — which, for a fleet of freshly spawned background tabs, it mostly isn't. Where there
/// is no process table, the entries stay `unverified`, which is the truth.
fn verify_placeholders(plan: &[PlannedEntry], entries: &[usize], results: &mut [String], outcomes: &mut [RestoreOutcome]) {
    if entries.is_empty() {
        return;
    }
    log::info(format!("Verifying {} suspended tab(s)…", entries.len()));
    // Returns as soon as each is seen, so the limit only costs time on a real failure. 20s was too short for Orca on
    // Windows (2026-11-04): it types the launch line 5-10s after the pane's prompt, and the placeholder was up and
    // waiting after the check had already reported it missing.
    let deadline = Instant::now() + Duration::from_millis(PLACEHOLDER_WAIT_MS);
    let mut pending: Vec<usize> = entries.to_vec();
    while !pending.is_empty() {
        let Some(rows) = read_process_table() else {
            for &i in &pending {
                results[i] = "? suspended — no process table to confirm the placeholder".into();
            }
            return;
        };
        let waiting = placeholder_sessions(&rows);
        let final_round = Instant::now() >= deadline;
        pending.retain(|&i| {
            let p = &plan[i];
            let id = p.session_id.clone().unwrap_or_default().to_lowercase();
            if let Some(ph) = waiting.get(&id).filter(|ph| !ph.woken) {
                results[i] = format!("⏸ suspended {} (placeholder pid {})", sid(p), ph.pid);
                outcomes[i] = RestoreOutcome::Restored;
                return false;
            }
            if final_round {
                results[i] = format!("✘ no placeholder for {} appeared within {}s", sid(p), PLACEHOLDER_WAIT_MS / 1000);
                outcomes[i] = RestoreOutcome::Failed;
                return false;
            }
            true
        });
        if !pending.is_empty() {
            sleep(1000);
        }
    }
}

/// Whether a tab has a running process, from the best evidence the backend has. `stable-pid` backends report the
/// tab's own shell, which is alive or not; an older plugin reports a spawn-time pid whose mere presence is the only
/// signal.
fn process_of(term: Option<&Block>, tabs_by_id: &HashMap<String, Vec<Block>>) -> Option<bool> {
    if let Some(shell) = term.and_then(|t| t.shell_pid) {
        return Some(pid_alive(shell));
    }
    let reports_pids = tabs_by_id.values().any(|blocks| blocks.iter().any(|b| b.pid.is_some()));
    if reports_pids {
        Some(term.is_some_and(|t| t.pid.is_some()))
    } else {
        None
    }
}

/// The process table's launched sessions, cached for a second: one verification round asks [`session_launched`] of
/// every entry, and a 60-tab round should cost one `ps`, not sixty.
type LaunchedCache = Option<(Instant, Option<HashMap<String, Vec<u32>>>)>;
static LAUNCHED_CACHE: Mutex<LaunchedCache> = Mutex::new(None);

/// Is some live Claude process launched on this session id? `None` where there is no process table.
fn session_launched(session_id: &str) -> Option<bool> {
    let mut cache = LAUNCHED_CACHE.lock().unwrap_or_else(|e| e.into_inner());
    if cache.as_ref().is_none_or(|(at, _)| at.elapsed() > Duration::from_millis(1000)) {
        let ids = read_process_table().map(|rows| {
            let mut m = live_session_pids(&rows);
            m.extend(codex_live_session_pids(&rows));
            m
        });
        *cache = Some((Instant::now(), ids));
    }
    cache.as_ref().and_then(|(_, ids)| ids.as_ref()).map(|ids| ids.contains_key(session_id))
}

/// Carries [`LaunchObservation`] state across rounds, one entry (by plan index) at a time.
struct LaunchTracker<'a> {
    seen: HashMap<usize, (Option<i64>, bool)>,
    adapter: &'a dyn TerminalAdapter,
}

impl<'a> LaunchTracker<'a> {
    fn new(adapter: &'a dyn TerminalAdapter) -> Self {
        LaunchTracker { seen: HashMap::new(), adapter }
    }

    fn judge(&mut self, i: usize, session_id: &str, block_id: Option<&str>, final_round: bool) -> LaunchJudgement {
        let now = now_ms();
        let live = session_launched(session_id);
        let (prev_first, prev_ever) = self.seen.get(&i).copied().unwrap_or((None, false));
        let next = if live == Some(true) { (Some(prev_first.unwrap_or(now)), true) } else { (None, prev_ever) };
        self.seen.insert(i, next);
        let mut screen = None;
        if live == Some(false) {
            if let Some(b) = block_id {
                // Explanation only.
                screen = Some(self.adapter.scrollback(b, 15));
            }
        }
        judge_launch(
            &LaunchObservation { live, first_seen_at: next.0, ever_seen: next.1, now, final_round, screen },
            session_id,
        )
    }
}

/// Re-check entries until each has a verdict or the deadline passes.
///
/// `check` returns `None` for "not yet". On the last round it is called with `final_round = true` and must decide.
fn poll_until_settled(
    entries: &[usize],
    mut check: impl FnMut(usize, bool) -> Result<Option<SpawnVerdict>>,
    results: &mut [String],
    outcomes: &mut [RestoreOutcome],
    mut before_round: impl FnMut(),
) -> Result<()> {
    let deadline = Instant::now() + Duration::from_millis(timing(&RESTORE_TIMING.verify_deadline_ms));
    let mut pending: Vec<usize> = entries.iter().copied().filter(|&i| outcomes[i] != RestoreOutcome::Failed).collect();
    while !pending.is_empty() {
        let final_round = Instant::now() >= deadline;
        before_round();
        let mut still = Vec::new();
        for &i in &pending {
            match check(i, final_round)? {
                None => still.push(i),
                Some(v) => {
                    results[i] = v.note;
                    outcomes[i] = v.outcome;
                }
            }
        }
        pending = still;
        if !pending.is_empty() {
            let left = deadline.saturating_duration_since(Instant::now());
            std::thread::sleep(Duration::from_millis(timing(&RESTORE_TIMING.verify_poll_ms)).min(left));
        }
    }
    Ok(())
}

/// `JSON.stringify` of a string.
fn json_str(s: &str) -> String {
    serde_json::to_string(s).unwrap_or_default()
}

/// The `claude --resume` line typed into a tab that still has a live shell.
///
/// A session from a non-default Claude config dir needs that dir — and its backend's base URL and model — on the
/// command line, exactly as `resume -b` would set them. Without it the id resolves to nothing and Claude opens a fresh
/// conversation in the tab, which looks like a successful restore.
pub fn build_resume_command(p: &PlannedEntry, extra_flags: &str) -> Result<String> {
    let dir = p.dir.clone().unwrap_or_default();
    if p.entry.engine == Some(Engine::Codex) {
        let shell = resolve_tab_shell();
        let d = Path::new(&dir);
        let body = codex_launch_body(
            &CodexArgs {
                resume_id: p.session_id.clone(),
                cwd: p.dir.clone(),
                read_claude_md: d.join("CLAUDE.md").exists() && !d.join("AGENTS.md").exists(),
                ..Default::default()
            },
            None,
            shell.posix,
            platform_name(),
        )?;
        return Ok(if shell.posix { format!("cd {} && {body}", shell_quote_arg(&dir)) } else { body });
    }
    let launch = launch_env_for_session(p.backend.as_deref(), p.config_dir.as_deref(), p.session_id.as_deref());
    let env_prefix = launch.env.as_deref().map(shell_quote_env).unwrap_or_default();
    let model_part = launch.model.as_deref().map(|m| format!(" --model {}", json_str(m))).unwrap_or_default();
    Ok(format!(
        "cd {} && {env_prefix}claude{} --resume {} --name {}{model_part}{}",
        p.dir.as_deref().map(json_str).unwrap_or_else(|| "undefined".into()),
        if extra_flags.is_empty() { String::new() } else { format!(" {extra_flags}") },
        p.session_id.as_deref().unwrap_or("undefined"),
        json_str(&p.entry.name),
        permission_mode_flag(p)
    ))
}

/// The per-tab `--permission-mode`, which overrides whatever the global `claude.flags` would otherwise settle on.
///
/// Appended last so it wins over the configured flags. It composes with `--allow-dangerously-skip-permissions` rather
/// than conflicting with it — that flag only makes bypass *available*, it doesn't select a mode — so a tab captured in
/// plan mode comes back in plan mode even under the usual config.
pub fn permission_mode_flag(p: &PlannedEntry) -> String {
    match p.permission_mode {
        Some(m) => format!(" --permission-mode {}", m.as_str()),
        None => String::new(),
    }
}

/// The colour a restored tab should come back with, with the backend's colour read from the config. See
/// [`color_for_entry_with`].
pub fn color_for_entry(p: &PlannedEntry, config: &Config) -> Option<Option<String>> {
    color_for_entry_with(p, config, &|name| resolve_backend(name).and_then(|b| b.color))
}

/// The colour a restored tab should come back with.
///
/// A recorded colour wins — that's the tab as it actually was, whether captured from a live tab in scan mode or
/// round-tripped through a manifest. `Some(None)` is a real answer there (deliberately uncoloured) and is honoured.
///
/// Nothing recorded falls back to what the config implies for this entry's backend: `[backends.<name>] color`, else
/// `[defaults] color`. That's what makes a rule like "the enterprise account's tabs are blue" hold after a reboot even
/// for manifests written before colours existed — the backend is already inferred from the config dir the session was
/// found in, so the colour follows it.
///
/// `backend_color_of` is injectable so the fallback chain is testable without a real config file on disk.
pub fn color_for_entry_with(
    p: &PlannedEntry,
    config: &Config,
    backend_color_of: &dyn Fn(&str) -> Option<String>,
) -> Option<Option<String>> {
    if p.color.is_some() {
        return p.color.clone();
    }
    let backend_color = p.backend.as_deref().filter(|b| !b.is_empty()).and_then(backend_color_of);
    // A bad colour in config must not take a 60-tab restore down with it.
    resolve_color_preference(None, backend_color.as_deref(), Some(&config.defaults.color)).unwrap_or_default()
}

/// `KEY="value" ` prefix for a shell command, matching how `resume` builds it.
fn shell_quote_env(env: &[(String, String)]) -> String {
    posix_env_prefix(&resolve_tab_shell().command, env, &json_str)
}


#[cfg(test)]
mod tests {
    use super::*;
    use crate::core::backends::launch_env_for;

    #[test]
    fn refuses_to_restore_without_knowing_what_already_runs() {
        assert!(refuse_blind(false, false).unwrap_err().to_string().contains("Nothing restored"));
        assert!(refuse_blind(true, false).is_ok()); // --dry changes nothing
        assert!(refuse_blind(false, true).is_ok());
    }
    use crate::core::adapter::{NewBlock, WorkspaceMatch};
    use crate::core::config_dirs::default_config_root;
    use crate::core::config_dirs::SessionOrigin;
    use crate::core::session::path_to_project_slug;
    use crate::core::session::test_support::tmp;
    use crate::core::suspend_ops::test_support::isolate_state;
    use crate::types::{Defaults, FlagsSection, PermissionMode, Workspace, WorkspaceData};
    use serde_json::json;

    fn term_block(id: &str, tab: &str) -> Block {
        Block { blockid: id.into(), tabid: tab.into(), view: "term".into(), ..Default::default() }
    }

    /// An adapter that answers reads and panics on every mutation.
    ///
    /// This is the dry-run guarantee under test: `--dry` runs the exact same planning wiring a real restore does, so
    /// if planning could mutate anything, these calls would blow up here.
    struct StubAdapter {
        status_by_id: HashMap<String, SessionStatus>,
    }

    fn stub_adapter(tabs: &[(&str, &str, SessionStatus)]) -> (StubAdapter, AllData) {
        let mut data = AllData::default();
        for (id, name, _) in tabs {
            data.tabs_by_id.insert(id.to_string(), vec![term_block(&format!("block-{id}"), id)]);
            data.tab_order.push(id.to_string());
            data.tab_names.insert(id.to_string(), name.to_string());
        }
        let status_by_id = tabs.iter().map(|(id, _, s)| (format!("block-{id}"), *s)).collect();
        (StubAdapter { status_by_id }, data)
    }

    fn mutation(name: &str) -> ! {
        panic!("planning must not mutate: {name}")
    }

    impl TerminalAdapter for StubAdapter {
        fn get_all_data(&self) -> Result<AllData> {
            unimplemented!()
        }
        fn close_socket(&self) {}
        fn blocks_list(&self) -> Result<Vec<Block>> {
            Ok(vec![])
        }
        fn scrollback(&self, _: &str, _: usize) -> String {
            String::new()
        }
        fn confirm_scrollback_empty(&self, _: &str, _: u32, _: u64) -> bool {
            true
        }
        fn detect_session_status(&self, block_id: &str) -> Result<SessionStatus> {
            Ok(self.status_by_id.get(block_id).copied().unwrap_or(SessionStatus::Unreadable))
        }
        fn delete_block(&self, _: &str) -> Result<()> {
            mutation("deleteBlock")
        }
        fn new_tab(&self, _: Option<&str>) -> Result<bool> {
            mutation("newTab")
        }
        fn wait_for_new_block(&self, _: &HashSet<String>, _: u64) -> Result<Option<NewBlock>> {
            mutation("waitForNewBlock")
        }
        fn rename_tab(&self, _: &str, _: &str) -> Result<()> {
            mutation("renameTab")
        }
        fn send_input(&self, _: &str, _: &str) -> Result<serde_json::Value> {
            mutation("sendInput")
        }
        fn implements(&self, m: AdapterMethod) -> bool {
            matches!(m, AdapterMethod::OpenTabDirect | AdapterMethod::ReorderTabs)
        }
        fn open_tab_direct(&self, _: &crate::core::adapter::OpenTabOpts) -> Option<Result<NewBlock>> {
            mutation("openTabDirect")
        }
        fn reorder_tabs(&self, _: &[String]) -> Option<Result<()>> {
            mutation("reorderTabs")
        }
        fn resolve_tab(&self, query: &str, tab_ids: &[String], names: &HashMap<String, String>, exact: bool) -> Result<Vec<String>> {
            let q = query.to_lowercase();
            let name = |t: &String| names.get(t).cloned().unwrap_or_default().to_lowercase();
            let hits: Vec<String> = tab_ids.iter().filter(|t| name(t) == q).cloned().collect();
            if !hits.is_empty() || exact {
                return Ok(hits);
            }
            Ok(tab_ids.iter().filter(|t| name(t).starts_with(&q)).cloned().collect())
        }
        fn resolve_block(&self, _: &str, _: &[Block]) -> Vec<Block> {
            vec![]
        }
        fn resolve_workspace(&self, _: &[Workspace], _: &str) -> Vec<WorkspaceMatch> {
            vec![]
        }
        fn current_tab_id(&self) -> Result<String> {
            Ok("current".into())
        }
        fn current_block_id(&self) -> Result<String> {
            Ok("block-current".into())
        }
        fn current_workspace_id(&self) -> Result<String> {
            Ok("ws".into())
        }
    }

    fn opts(data: &AllData, create_missing: bool, session_scope: ConfigDirScope) -> PlanDepsOpts<'_> {
        PlanDepsOpts {
            data,
            scope_tab_ids: data.tab_order.iter().cloned().collect(),
            current_tab_id: "current".into(),
            create_missing,
            session_scope,
            proc_rows: None,
        }
    }

    fn entry(name: &str, dir: &str) -> RestoreEntry {
        RestoreEntry { name: name.into(), dir: Some(dir.into()), ..Default::default() }
    }

    // -- buildPlanDeps --

    #[test]
    fn plans_against_a_live_adapter_without_mutating_anything() {
        isolate_state();
        let (adapter, data) = stub_adapter(&[("t1", "alpha", SessionStatus::Terminal), ("t2", "beta", SessionStatus::Active)]);
        let err = PlanError::default();
        let plan = {
            let deps = build_plan_deps(&adapter, opts(&data, false, ConfigDirScope::All), &err);
            // A directory with no Claude project dir behind it, so session lookup resolves to "none" without touching
            // the user's real sessions.
            plan_restore(&[entry("alpha", "/nonexistent/cctabs-test"), entry("beta", "/nonexistent/cctabs-test")], &deps)
        };
        err.into_result().unwrap();
        let actions: Vec<RestoreAction> = plan.iter().map(|p| p.action).collect();
        assert_eq!(actions, vec![RestoreAction::NoSession, RestoreAction::AlreadyRunning]);
    }

    #[test]
    fn matches_tabs_by_exact_name_only() {
        isolate_state();
        let (adapter, data) = stub_adapter(&[("t1", "work-login", SessionStatus::Active)]);
        let err = PlanError::default();
        let deps = build_plan_deps(&adapter, opts(&data, false, ConfigDirScope::All), &err);
        assert_eq!((deps.match_tabs)("work"), Vec::<String>::new());
        assert_eq!((deps.match_tabs)("work-login"), vec!["t1".to_string()]);
    }

    // -- restore output parity --

    const ALL_ACTIONS: [RestoreAction; 10] = [
        RestoreAction::CurrentTab,
        RestoreAction::AlreadyRunning,
        RestoreAction::Ambiguous,
        RestoreAction::NoTerminal,
        RestoreAction::NoSession,
        RestoreAction::Attach,
        RestoreAction::Recreate,
        RestoreAction::Duplicate,
        RestoreAction::Spawn,
        RestoreAction::Missing,
    ];

    /// Actions a real run actually carries out; everything else is just reported.
    const EXECUTED: [RestoreAction; 3] = [RestoreAction::Attach, RestoreAction::Recreate, RestoreAction::Spawn];

    fn planned(action: RestoreAction) -> PlannedEntry {
        PlannedEntry {
            entry: entry("alpha", "/dir/alpha"),
            action,
            tab_id: None,
            block_id: None,
            close_tab_id: None,
            session_id: Some("abcdef0123456789".into()),
            permission_mode: None,
            color: None,
            dir: Some("/dir/alpha".into()),
            suspended: None,
            backend: None,
            config_dir: None,
        }
    }

    #[test]
    fn describes_and_summarises_every_action() {
        for action in ALL_ACTIONS {
            for dry in [true, false] {
                assert!(!describe_decision(&planned(action), dry).is_empty());
                assert!(!summarize_decision(&planned(action), dry).is_empty());
            }
        }
    }

    #[test]
    fn reports_skipped_entries_identically_in_a_dry_run_and_a_real_one() {
        for action in ALL_ACTIONS.into_iter().filter(|a| !EXECUTED.contains(a)) {
            let p = planned(action);
            // The duplicate line is only conditional on whether a tab gets closed.
            if action == RestoreAction::Duplicate {
                continue;
            }
            assert_eq!(summarize_decision(&p, true), summarize_decision(&p, false));
            assert_eq!(describe_decision(&p, true), describe_decision(&p, false));
        }
    }

    #[test]
    fn marks_the_entries_a_real_run_would_act_on_as_dry_run_decisions() {
        for action in EXECUTED {
            let p = planned(action);
            assert!(summarize_decision(&p, true).starts_with("dry run:"));
            assert!(!summarize_decision(&p, false).starts_with("dry run:"));
            assert!(describe_decision(&p, true).contains("would"));
        }
    }

    #[test]
    fn says_it_would_close_a_duplicate_tab_only_when_a_real_run_would_close_it() {
        let closes = PlannedEntry { close_tab_id: Some("t2".into()), ..planned(RestoreAction::Duplicate) };
        assert_eq!(summarize_decision(&closes, true), "dry run: close duplicate empty tab");
        assert_eq!(summarize_decision(&closes, false), "duplicate empty tab — closed");

        let keeps = planned(RestoreAction::Duplicate);
        assert_eq!(summarize_decision(&keeps, true), summarize_decision(&keeps, false));
    }

    #[test]
    fn names_the_session_it_would_resume() {
        assert!(describe_decision(&planned(RestoreAction::Attach), true).contains("abcdef01…"));
        assert!(describe_decision(&PlannedEntry { session_id: None, ..planned(RestoreAction::Spawn) }, true).contains("fresh"));
    }

    // -- restore session origin --
    //
    // End-to-end through restore's own session resolution: a manifest that carries nothing but a session id must
    // still relaunch that session in the Claude config dir it actually lives in. Getting this wrong is silent — the
    // id isn't in the default config dir, so `claude --resume` opens a fresh conversation.

    const SESSION_ID: &str = "c1ae54cf-728b-40e5-a4a1-c34ac017968b";

    struct Origin {
        _guards: Vec<tempfile::TempDir>,
        default_root: String,
        alt_root: String,
        repo: String,
        dirs: Vec<ClaudeConfigDir>,
    }

    fn origin_fixture() -> Origin {
        isolate_state();
        let (g1, default_root) = tmp("cctabs-default-");
        let (g2, alt_root) = tmp("cctabs-alt-");
        let (g3, repo) = tmp("cctabs-repo-");
        let pj = |r: &str| Path::new(r).join("projects").to_string_lossy().to_string();
        let dirs = vec![
            ClaudeConfigDir { root: default_config_root(), projects_root: pj(&default_root), backend: None },
            // A preset name deliberately absent from any real config.toml, so the assertions below don't depend on
            // this machine's presets.
            ClaudeConfigDir { root: alt_root.clone(), projects_root: pj(&alt_root), backend: Some("test-account".into()) },
        ];
        Origin { _guards: vec![g1, g2, g3], default_root, alt_root, repo, dirs }
    }

    impl Origin {
        fn write_session(&self, root: &str, id: &str, title: &str) {
            let project_dir = Path::new(root).join("projects").join(path_to_project_slug(&self.repo));
            std::fs::create_dir_all(&project_dir).unwrap();
            let lines = [
                json!({ "type": "summary", "customTitle": title }).to_string(),
                json!({ "type": "user", "cwd": self.repo, "message": { "role": "user", "content": "hi" } }).to_string(),
            ];
            std::fs::write(project_dir.join(format!("{id}.jsonl")), lines.join("\n") + "\n").unwrap();
        }

        fn plan_for(&self, e: RestoreEntry) -> PlannedEntry {
            let (adapter, data) = stub_adapter(&[]);
            let err = PlanError::default();
            let plan = {
                let deps = build_plan_deps(&adapter, opts(&data, true, ConfigDirScope::Dirs(self.dirs.clone())), &err);
                plan_restore(&[e], &deps)
            };
            err.into_result().unwrap();
            plan.into_iter().next().unwrap()
        }
    }

    #[test]
    fn never_plans_a_plain_no_backend_spawn_for_an_id_only_in_a_non_default_config_dir() {
        let o = origin_fixture();
        o.write_session(&o.alt_root, SESSION_ID, "work-login");

        // A manifest that says nothing about accounts — the shape `sessions --json` emitted before it learned to
        // record one.
        let p = o.plan_for(RestoreEntry { session_id: Some(SESSION_ID.into()), ..entry("work-login", &o.repo) });

        assert_eq!(p.action, RestoreAction::Spawn);
        assert_eq!(p.session_id.as_deref(), Some(SESSION_ID));
        assert_eq!(p.backend.as_deref(), Some("test-account"));
        assert_eq!(p.config_dir.as_deref(), Some(o.alt_root.as_str()));
        // …and that survives into the launch env, which is what actually matters.
        let launch = launch_env_for(p.backend.as_deref(), p.config_dir.as_deref());
        let vars = launch.env.unwrap_or_default();
        assert_eq!(vars.iter().find(|(k, _)| k == "CLAUDE_CONFIG_DIR").map(|(_, v)| v.as_str()), Some(o.alt_root.as_str()));
        assert!(describe_decision(&p, true).contains("[backend: test-account]"));
    }

    #[test]
    fn infers_the_account_from_the_name_alone_with_no_session_id() {
        let o = origin_fixture();
        o.write_session(&o.alt_root, SESSION_ID, "work-login");
        let p = o.plan_for(entry("work-login", &o.repo));
        assert_eq!(p.action, RestoreAction::Spawn);
        assert_eq!(p.session_id.as_deref(), Some(SESSION_ID));
        assert_eq!(p.backend.as_deref(), Some("test-account"));
    }

    #[test]
    fn leaves_a_default_config_dir_session_with_no_env_at_all() {
        let o = origin_fixture();
        let id = "aaaaaaaa-0000-0000-0000-00000000000c";
        o.write_session(&o.default_root, id, "plain");
        let p = o.plan_for(RestoreEntry { session_id: Some(id.into()), ..entry("plain", &o.repo) });
        assert_eq!(p.backend, None);
        assert_eq!(p.config_dir, None);
        assert_eq!(launch_env_for(p.backend.as_deref(), p.config_dir.as_deref()), Default::default());
        assert!(!describe_decision(&p, true).contains("backend"));
    }

    #[test]
    fn honours_a_backend_the_manifest_states_even_when_the_transcript_is_not_here_yet() {
        // Restoring onto a fresh machine: nothing to infer from, so the manifest's own record is all there is.
        let o = origin_fixture();
        let p = o.plan_for(RestoreEntry {
            session_id: Some(SESSION_ID.into()),
            backend: Some("test-account".into()),
            ..entry("work-login", &o.repo)
        });
        assert_eq!(p.backend.as_deref(), Some("test-account"));
        assert_eq!(p.session_id.as_deref(), Some(SESSION_ID));
    }

    // -- buildResumeCommand --

    fn base() -> PlannedEntry {
        PlannedEntry {
            entry: RestoreEntry { name: "work-login".into(), dir: Some("/repo".into()), ..Default::default() },
            session_id: Some("c1ae54cf-728b-40e5-a4a1-c34ac017968b".into()),
            dir: Some("/repo".into()),
            ..planned(RestoreAction::Attach)
        }
    }

    #[test]
    fn cds_and_resumes_by_id_under_the_default_account() {
        assert_eq!(
            build_resume_command(&base(), "--flag").unwrap(),
            "cd \"/repo\" && claude --flag --resume c1ae54cf-728b-40e5-a4a1-c34ac017968b --name \"work-login\""
        );
    }

    // The whole point of carrying the origin: without CLAUDE_CONFIG_DIR this line runs fine and quietly opens a NEW
    // conversation, because the id isn't in the default config dir.
    #[test]
    fn exports_the_config_dir_for_a_session_from_another_account() {
        let cmd = build_resume_command(&PlannedEntry { config_dir: Some("/home/x/.claude-work".into()), ..base() }, "").unwrap();
        assert!(cmd.starts_with("cd \"/repo\" && CLAUDE_CONFIG_DIR=\"/home/x/.claude-work\" claude --resume "), "{cmd}");
    }

    #[test]
    fn applies_a_backend_preset_env_and_its_model() {
        let cmd = build_resume_command(&PlannedEntry { backend: Some("kimi".into()), ..base() }, "").unwrap();
        assert!(cmd.contains("CCTABS_ACTIVE_BACKEND=\"kimi\""), "{cmd}");
        assert!(cmd.contains("ANTHROPIC_BASE_URL="), "{cmd}");
        assert!(cmd.ends_with("--model \"kimi-k2.6:cloud\""), "{cmd}");
    }

    #[test]
    fn quotes_a_directory_containing_spaces() {
        let cmd = build_resume_command(&PlannedEntry { dir: Some("/Users/x/My Project".into()), ..base() }, "").unwrap();
        assert!(cmd.starts_with("cd \"/Users/x/My Project\" &&"), "{cmd}");
    }

    #[test]
    fn hands_the_tab_back_its_own_permission_mode_after_the_global_flags() {
        // Verified against a live session: --permission-mode composes with --allow-dangerously-skip-permissions (which
        // only makes bypass available rather than selecting it) and wins, so a plan-mode tab comes back in plan mode
        // under the usual config.
        let cmd = build_resume_command(
            &PlannedEntry { permission_mode: Some(PermissionMode::Plan), ..base() },
            "--allow-dangerously-skip-permissions",
        )
        .unwrap();
        assert!(cmd.ends_with("--permission-mode plan"), "{cmd}");
        assert!(cmd.contains("--allow-dangerously-skip-permissions"));
    }

    #[test]
    fn omits_the_flag_entirely_when_no_mode_was_recorded() {
        assert!(!build_resume_command(&base(), "--flag").unwrap().contains("--permission-mode"));
    }

    #[test]
    fn codex_attach_commands_use_codex_flags_and_quote_the_saved_cwd() {
        if !resolve_tab_shell().posix {
            // The TS case assumed a POSIX tab shell (its expected `cd '…'`); cmd.exe gets no `cd` prefix.
            return;
        }
        let p = PlannedEntry {
            entry: RestoreEntry { name: "cx".into(), engine: Some(Engine::Codex), ..Default::default() },
            action: RestoreAction::Attach,
            session_id: Some("12345678-1234-1234-1234-123456789abc".into()),
            dir: Some("/scratch/with spaces".into()),
            ..planned(RestoreAction::Attach)
        };
        let cmd = build_resume_command(&p, "--claude-only-flag").unwrap();
        assert!(cmd.contains("cd '/scratch/with spaces'"), "{cmd}");
        // On Windows (Git Bash) cctabs itself launches Codex, with the arguments encoded (open_codex::LAUNCH_ARG).
        if cfg!(windows) {
            assert!(cmd.contains(crate::core::open_codex::LAUNCH_ARG), "{cmd}");
        } else {
            assert!(cmd.contains("codex 'resume'"), "{cmd}");
        }
        assert!(!cmd.contains("--claude-only-flag"));
    }

    // -- colorForEntry --

    fn cfg(color: &str) -> Config {
        Config {
            claude: FlagsSection { flags: vec![] },
            codex: FlagsSection { flags: vec![] },
            defaults: Defaults { workspace: String::new(), prefix: String::new(), color: color.into(), background: false },
        }
    }

    fn centry(color: Option<Option<&str>>, backend: Option<&str>) -> PlannedEntry {
        PlannedEntry {
            entry: RestoreEntry { name: "a".into(), ..Default::default() },
            color: color.map(|c| c.map(String::from)),
            backend: backend.map(String::from),
            session_id: None,
            dir: None,
            ..planned(RestoreAction::Spawn)
        }
    }

    /// Stands in for `[backends.enterprise] color = "blue"`.
    fn presets(name: &str) -> Option<String> {
        (name == "enterprise").then(|| "blue".to_string())
    }

    fn some(s: &str) -> Option<Option<String>> {
        Some(Some(s.to_string()))
    }

    #[test]
    fn honours_a_recorded_colour_over_anything_in_config() {
        // The tab as it actually was, captured from the live tab or a manifest.
        assert_eq!(color_for_entry_with(&centry(Some(Some("#d9534f")), Some("enterprise")), &cfg("orange"), &presets), some("#d9534f"));
    }

    #[test]
    fn honours_a_recorded_null() {
        // A deliberately uncoloured tab is not recoloured.
        assert_eq!(color_for_entry(&centry(Some(None), None), &cfg("orange")), Some(None));
    }

    #[test]
    fn falls_back_to_the_backend_presets_colour_when_nothing_was_recorded() {
        // This is what makes "the enterprise account's tabs are blue" hold after a reboot even for a manifest written
        // before colours existed: the backend is inferred from the config dir the session was found in, so the
        // colour follows it without anything having been recorded.
        assert_eq!(color_for_entry_with(&centry(None, Some("enterprise")), &cfg("orange"), &presets), some("#0275d8"));
    }

    #[test]
    fn falls_back_to_defaults_color_for_an_entry_with_no_backend() {
        assert_eq!(color_for_entry_with(&centry(None, None), &cfg("orange"), &presets), some("#f0ad4e"));
    }

    #[test]
    fn falls_back_to_defaults_color_for_a_preset_that_names_no_colour() {
        assert_eq!(color_for_entry_with(&centry(None, Some("kimi")), &cfg("orange"), &presets), some("#f0ad4e"));
    }

    #[test]
    fn leaves_an_uncoloured_install_alone() {
        assert_eq!(color_for_entry_with(&centry(None, None), &cfg(""), &presets), None);
    }

    #[test]
    fn does_not_take_a_restore_down_over_a_bad_colour_in_config() {
        assert_eq!(color_for_entry_with(&centry(None, None), &cfg("chartreuse"), &presets), None);
    }

    // -- plannedOutcome --

    #[test]
    fn marks_the_three_acting_actions_as_pending_not_done() {
        for a in [RestoreAction::Attach, RestoreAction::Recreate, RestoreAction::Spawn] {
            assert_eq!(planned_outcome(a), RestoreOutcome::Unverified);
        }
    }

    #[test]
    fn marks_everything_it_never_touches_as_not_acted_on() {
        for a in [
            RestoreAction::CurrentTab,
            RestoreAction::AlreadyRunning,
            RestoreAction::Ambiguous,
            RestoreAction::NoTerminal,
            RestoreAction::NoSession,
            RestoreAction::Unreadable,
            RestoreAction::Duplicate,
            RestoreAction::Missing,
        ] {
            assert_eq!(planned_outcome(a), RestoreOutcome::Skipped);
        }
    }

    // -- summarizeOutcomes --
    // The point of the line: it has to be able to say something other than "0 failed". The old one was computed from
    // "did the spawn call return?".

    use RestoreOutcome::{Failed, Restored, Skipped};

    #[test]
    fn counts_each_category_printing_the_zeroes_too() {
        assert_eq!(summarize_outcomes(&[Restored, Restored, Failed]), "2 verified, 0 unconfirmed, 1 failed");
    }

    #[test]
    fn mentions_skipped_entries_only_when_there_are_some() {
        assert_eq!(summarize_outcomes(&[Restored]), "1 verified, 0 unconfirmed, 0 failed");
        assert_eq!(summarize_outcomes(&[Restored, Skipped]), "1 verified, 0 unconfirmed, 0 failed, 1 not acted on");
    }

    #[test]
    fn handles_an_empty_restore() {
        assert_eq!(summarize_outcomes(&[]), "0 verified, 0 unconfirmed, 0 failed");
    }

    // -- judgeSpawn --

    fn ev() -> SpawnEvidence {
        SpawnEvidence { tab_present: true, has_term_block: true, has_process: Some(true), ..Default::default() }
    }
    fn s(v: &str) -> Option<String> {
        Some(v.to_string())
    }

    #[test]
    fn verifies_from_the_process_argv_before_any_title_has_been_written() {
        // The false failure this replaces: a running, resumed tab was reported as "did not come back" because nothing
        // on disk confirmed it yet.
        let v = judge_spawn(&SpawnEvidence { requested_session_id: s("sess-1234abcd"), launched_live: Some(true), ..ev() });
        assert_eq!(v.outcome, Restored);
    }

    #[test]
    fn still_fails_a_resume_that_came_back_as_a_different_session_whatever_argv_says() {
        // `claude --resume X` can open a fresh conversation while its argv still says X — argv proves what was asked
        // for, not what happened.
        let v = judge_spawn(&SpawnEvidence {
            requested_session_id: s("sess-1234abcd"),
            resolved_session_id: s("sess-other000"),
            launched_live: Some(true),
            ..ev()
        });
        assert_eq!(v.outcome, Failed);
    }

    #[test]
    fn verifies_a_tab_that_is_present_running_and_holding_the_session_it_asked_for() {
        let v = judge_spawn(&SpawnEvidence { requested_session_id: s("sess-1234abcd"), resolved_session_id: s("sess-1234abcd"), ..ev() });
        assert_eq!(v.outcome, Restored);
    }

    // The tab that was "spawned, 0 failed" and simply wasn't there.
    #[test]
    fn fails_a_tab_that_is_missing_from_the_tab_list() {
        let v = judge_spawn(&SpawnEvidence { tab_present: false, ..ev() });
        assert_eq!(v.outcome, Failed);
        assert!(v.note.contains("not in the tab list"));
    }

    #[test]
    fn fails_a_tab_with_no_terminal_in_it() {
        assert_eq!(judge_spawn(&SpawnEvidence { has_term_block: false, ..ev() }).outcome, Failed);
    }

    #[test]
    fn fails_a_tab_whose_process_is_gone() {
        assert_eq!(judge_spawn(&SpawnEvidence { has_process: Some(false), ..ev() }).outcome, Failed);
    }

    // The other half of the observed failure: the tab looks perfect and the conversation is gone, because --resume
    // quietly started a fresh one.
    #[test]
    fn fails_a_tab_that_came_back_as_a_different_session_than_requested() {
        let v = judge_spawn(&SpawnEvidence { requested_session_id: s("wanted-1"), resolved_session_id: s("other-22"), ..ev() });
        assert_eq!(v.outcome, Failed);
        assert!(v.note.contains("DIFFERENT session"));
    }

    #[test]
    fn accepts_any_session_for_an_entry_that_asked_for_a_fresh_one() {
        assert_eq!(judge_spawn(&SpawnEvidence { resolved_session_id: s("brand-new-1"), ..ev() }).outcome, Restored);
    }

    // Not a failure: a running tab whose transcript has not appeared yet.
    #[test]
    fn leaves_a_running_tab_with_no_session_on_disk_unconfirmed() {
        let v = judge_spawn(&SpawnEvidence { requested_session_id: s("sess-1"), ..ev() });
        assert_eq!(v.outcome, RestoreOutcome::Unverified);
        assert!(v.note.contains("no session is on disk"));
    }

    // A backend that cannot report pids must not turn every tab into a failure.
    #[test]
    fn does_not_fail_a_tab_just_because_the_backend_cannot_report_processes() {
        let v = judge_spawn(&SpawnEvidence { has_process: None, resolved_session_id: s("sess-1"), ..ev() });
        assert_eq!(v.outcome, Restored);
    }

    #[test]
    fn is_unconfirmed_not_failed_when_neither_process_nor_session_can_be_read() {
        assert_eq!(judge_spawn(&SpawnEvidence { has_process: None, ..ev() }).outcome, RestoreOutcome::Unverified);
    }

    // -- judgeLaunch — a launch is not a resume until it stays up --

    const LID: &str = "abcdef01-2345-4678-89ab-cdef01234567";
    fn obs() -> LaunchObservation {
        LaunchObservation { live: Some(true), ever_seen: true, now: 10_000, final_round: false, ..Default::default() }
    }
    fn at(o: LaunchObservation) -> LaunchJudgement {
        judge_launch(&o, LID)
    }

    #[test]
    fn waits_on_a_claude_that_has_only_just_appeared() {
        // The measured false pass: seen in the process table once, exited a second later with "No conversation found".
        assert_eq!(at(LaunchObservation { first_seen_at: Some(10_000 - 1_000), ..obs() }), LaunchJudgement::Wait);
    }

    #[test]
    fn accepts_one_that_has_stayed_up_for_the_sustain_window() {
        assert_eq!(at(LaunchObservation { first_seen_at: Some(10_000 - LAUNCH_SUSTAIN_MS), ..obs() }), LaunchJudgement::Ok);
    }

    #[test]
    fn fails_one_that_was_running_and_is_gone_quoting_the_reason_when_the_screen_gives_it() {
        let g = at(LaunchObservation {
            live: Some(false),
            first_seen_at: None,
            screen: Some(format!("No conversation found with session ID: {LID}")),
            ..obs()
        });
        match g {
            LaunchJudgement::Failed(note) => assert!(note.contains("not in the Claude account"), "{note}"),
            other => panic!("expected failed, got {other:?}"),
        }
    }

    #[test]
    fn never_fails_on_screen_text_alone() {
        // Old scrollback sits above a healthy Claude.
        let g = at(LaunchObservation {
            first_seen_at: Some(10_000 - LAUNCH_SUSTAIN_MS),
            screen: Some("No conversation found with session ID: x".into()),
            ..obs()
        });
        assert_eq!(g, LaunchJudgement::Ok);
    }

    #[test]
    fn waits_for_a_claude_not_yet_seen_and_fails_it_at_the_deadline() {
        assert_eq!(at(LaunchObservation { live: Some(false), ever_seen: false, ..obs() }), LaunchJudgement::Wait);
        assert!(matches!(
            at(LaunchObservation { live: Some(false), ever_seen: false, final_round: true, ..obs() }),
            LaunchJudgement::Failed(_)
        ));
    }

    #[test]
    fn stands_aside_where_there_is_no_process_table() {
        assert_eq!(at(LaunchObservation { live: None, ..obs() }), LaunchJudgement::Unknown);
    }

    // -- rehomeEntries --

    fn rehome_fixture() -> (ClaudeConfigDir, ClaudeConfigDir, RestoreEntry) {
        let dflt = ClaudeConfigDir { root: "/h/.claude".into(), projects_root: "/h/.claude/projects".into(), backend: None };
        let other =
            ClaudeConfigDir { root: "/h/.claude-other".into(), projects_root: "/h/.claude-other/projects".into(), backend: Some("other".into()) };
        let e = RestoreEntry {
            name: "x".into(),
            dir: Some("/w".into()),
            session_id: Some(LID.into()),
            backend: Some("other".into()),
            config_dir: Some("/h/.claude-other".into()),
            ..Default::default()
        };
        (dflt, other, e)
    }

    fn located(file: &str, origin: SessionOrigin) -> LocatedTranscript {
        LocatedTranscript { file: file.into(), mtime: 1.0, origin }
    }

    #[test]
    fn moves_an_entry_to_the_account_that_actually_holds_the_conversation() {
        let (dflt, other, e) = rehome_fixture();
        let locate = |_: &str, scope: Option<&[ClaudeConfigDir]>| {
            scope.is_none().then(|| located("/h/.claude/projects/p/x.jsonl", SessionOrigin::default()))
        };
        let mut warnings: Vec<String> = vec![];
        let out = rehome_entries(&[e], &[dflt, other], &locate, &mut |m| warnings.push(m));
        assert_eq!(out[0].backend, None);
        assert_eq!(out[0].config_dir, None);
        assert_eq!(warnings.len(), 1);
    }

    #[test]
    fn keeps_the_recorded_account_when_it_holds_the_session() {
        let (dflt, other, e) = rehome_fixture();
        let locate = |_: &str, _: Option<&[ClaudeConfigDir]>| {
            Some(located(
                "/h/.claude-other/projects/p/x.jsonl",
                SessionOrigin { backend: Some("other".into()), config_dir: Some("/h/.claude-other".into()) },
            ))
        };
        assert_eq!(rehome_entries(std::slice::from_ref(&e), &[dflt, other], &locate, &mut |_| {})[0], e);
    }

    #[test]
    fn keeps_the_recorded_account_when_the_session_is_not_on_this_machine_at_all() {
        // An imported manifest whose transcript has not been copied yet: the claim is the only information there is.
        let (dflt, other, e) = rehome_fixture();
        assert_eq!(rehome_entries(std::slice::from_ref(&e), &[dflt, other], &|_, _| None, &mut |_| {})[0], e);
    }

    // -- restore --manifest leaves the bar in a sane order (restore-order.test.ts) --
    //
    // A whole manifest restore, run against a fake terminal, checked for the one thing a unit test of the order
    // helper can't see: what the bar looks like afterwards. The fake reorders the way the Tabby plugin does — listed
    // tabs first, in the listed order, then every unlisted tab in its existing order — which is precisely the
    // behaviour that turned the old manifest-only order into "this run's batch goes to the front".

    type Bar = (Vec<String>, HashMap<String, String>, usize);

    struct FakeBar {
        inner: Mutex<Bar>,
    }

    impl FakeBar {
        fn new(initial: &[&str]) -> Self {
            let bar = FakeBar { inner: Mutex::new((vec![], HashMap::new(), 0)) };
            for name in initial {
                bar.add(name);
            }
            bar
        }
        fn add(&self, name: &str) -> String {
            let mut g = self.inner.lock().unwrap();
            g.2 += 1;
            let id = format!("tab-{}-{name}", g.2);
            g.0.push(id.clone());
            g.1.insert(id.clone(), name.to_string());
            id
        }
        fn bar(&self) -> Vec<String> {
            let g = self.inner.lock().unwrap();
            g.0.iter().map(|id| g.1[id].clone()).collect()
        }
        fn block(id: &str) -> Block {
            Block { shell_pid: Some(std::process::id()), ..term_block(id, id) }
        }
    }

    struct FakeBarAdapter<'a> {
        bar: &'a FakeBar,
        current: String,
        /// False for a terminal whose CLI cannot reorder tabs (Orca, Herdr).
        reorders: bool,
    }

    impl TerminalAdapter for FakeBarAdapter<'_> {
        fn get_all_data(&self) -> Result<AllData> {
            let g = self.bar.inner.lock().unwrap();
            Ok(AllData {
                blocks: g.0.iter().map(|id| FakeBar::block(id)).collect(),
                tabs_by_id: g.0.iter().map(|id| (id.clone(), vec![FakeBar::block(id)])).collect(),
                tab_order: g.0.clone(),
                workspaces: vec![Workspace {
                    windowid: "w".into(),
                    workspacedata: WorkspaceData { oid: "ws".into(), name: "ws".into(), tabids: g.0.clone() },
                }],
                tab_names: g.1.clone(),
            })
        }
        fn close_socket(&self) {}
        fn blocks_list(&self) -> Result<Vec<Block>> {
            Ok(self.bar.inner.lock().unwrap().0.iter().map(|id| FakeBar::block(id)).collect())
        }
        fn scrollback(&self, _: &str, _: usize) -> String {
            String::new()
        }
        fn confirm_scrollback_empty(&self, _: &str, _: u32, _: u64) -> bool {
            false
        }
        fn detect_session_status(&self, _: &str) -> Result<SessionStatus> {
            Ok(SessionStatus::Idle)
        }
        fn delete_block(&self, _: &str) -> Result<()> {
            Ok(())
        }
        fn new_tab(&self, _: Option<&str>) -> Result<bool> {
            Ok(false)
        }
        fn wait_for_new_block(&self, _: &HashSet<String>, _: u64) -> Result<Option<NewBlock>> {
            Ok(None)
        }
        fn rename_tab(&self, _: &str, _: &str) -> Result<()> {
            Ok(())
        }
        fn send_input(&self, _: &str, _: &str) -> Result<serde_json::Value> {
            Ok(serde_json::Value::Null)
        }
        fn implements(&self, m: AdapterMethod) -> bool {
            m == AdapterMethod::BackendCapabilities || (m == AdapterMethod::ReorderTabs && self.reorders)
        }
        fn backend_capabilities(&self) -> Option<Vec<String>> {
            Some(vec!["spawn-waits-for-pty".into()])
        }
        fn reorder_tabs(&self, listed: &[String]) -> Option<Result<()>> {
            let mut g = self.bar.inner.lock().unwrap();
            let known: Vec<String> = listed.iter().filter(|id| g.0.contains(id)).cloned().collect();
            let rest: Vec<String> = g.0.iter().filter(|id| !known.contains(id)).cloned().collect();
            g.0 = known.into_iter().chain(rest).collect();
            Some(Ok(()))
        }
        fn resolve_tab(&self, query: &str, tab_ids: &[String], names: &HashMap<String, String>, _: bool) -> Result<Vec<String>> {
            Ok(tab_ids.iter().filter(|id| names.get(*id).map(String::as_str) == Some(query)).cloned().collect())
        }
        fn resolve_block(&self, _: &str, _: &[Block]) -> Vec<Block> {
            vec![]
        }
        fn resolve_workspace(&self, _: &[Workspace], _: &str) -> Vec<WorkspaceMatch> {
            vec![]
        }
        fn current_tab_id(&self) -> Result<String> {
            let g = self.bar.inner.lock().unwrap();
            Ok(g.0.iter().find(|id| g.1[*id] == self.current).cloned().unwrap_or_default())
        }
        fn current_block_id(&self) -> Result<String> {
            self.current_tab_id()
        }
        fn current_workspace_id(&self) -> Result<String> {
            Ok("ws".into())
        }
    }

    /// Verification is not what is under test; don't sleep through it. Production never changes these, and no other
    /// test reads them, so they are not put back.
    fn no_waits() {
        for t in [
            &RESTORE_TIMING.verify_settle_ms,
            &RESTORE_TIMING.verify_deadline_ms,
            &RESTORE_TIMING.verify_poll_ms,
            &RESTORE_TIMING.attach_settle_ms,
        ] {
            t.store(0, Ordering::Relaxed);
        }
    }

    fn order_req(dir: &str, names: &[&str], dry_run: bool) -> RestoreRequest {
        RestoreRequest {
            manifest: Some(names.iter().map(|n| entry(n, dir)).collect()),
            scoped_dir: None,
            create_missing: true,
            dry_run,
            ..Default::default()
        }
    }

    #[test]
    fn keeps_the_invoking_tab_first_and_appends_each_run_after_the_last() {
        isolate_state();
        no_waits();
        let (_g, dir) = tmp("cctabs-order-");
        // The measured sequence: only the coordinating tab open, then two restore runs. Before the fix the second
        // batch came back at the very front.
        let term = FakeBar::new(&["coord"]);
        let spawn = |o: &OpenSessionOptions| -> Result<String> { Ok(term.add(&o.tab_name)) };
        let adapter = || FakeBarAdapter { bar: &term, current: "coord".into(), reorders: true };

        run_restore_with(&order_req(&dir, &["a1", "a2"], true), &adapter(), &spawn, Some(vec![])).unwrap();
        assert_eq!(term.bar(), vec!["coord"]); // a dry run creates nothing

        run_restore_with(&order_req(&dir, &["a1", "a2"], false), &adapter(), &spawn, Some(vec![])).unwrap();
        assert_eq!(term.bar(), vec!["coord", "a1", "a2"]);

        run_restore_with(&order_req(&dir, &["b1", "b2"], false), &adapter(), &spawn, Some(vec![])).unwrap();
        assert_eq!(term.bar(), vec!["coord", "a1", "a2", "b1", "b2"]);
    }

    #[test]
    fn opens_tabs_in_manifest_order_where_the_bar_cannot_be_reordered() {
        isolate_state();
        no_waits();
        let (_g, dir) = tmp("cctabs-order-");
        let term = FakeBar::new(&["coord"]);
        // The first tab is the slowest to open, so opened all at once they would land in reverse.
        let spawn = |o: &OpenSessionOptions| -> Result<String> {
            let ms = match o.tab_name.as_str() {
                "n1" => 120,
                "n2" => 60,
                _ => 0,
            };
            std::thread::sleep(Duration::from_millis(ms));
            Ok(term.add(&o.tab_name))
        };
        let adapter = FakeBarAdapter { bar: &term, current: "coord".into(), reorders: false };
        run_restore_with(&order_req(&dir, &["n1", "n2", "n3"], false), &adapter, &spawn, Some(vec![])).unwrap();
        assert_eq!(term.bar(), vec!["coord", "n1", "n2", "n3"]);
    }

    #[test]
    fn does_not_move_tabs_the_restore_did_not_create() {
        isolate_state();
        no_waits();
        let (_g, dir) = tmp("cctabs-order-");
        let term = FakeBar::new(&["x", "coord", "y"]);
        let spawn = |o: &OpenSessionOptions| -> Result<String> { Ok(term.add(&o.tab_name)) };
        // 'y' already exists and is running; 'n' is new.
        run_restore_with(&order_req(&dir, &["n", "y"], false), &FakeBarAdapter { bar: &term, current: "coord".into(), reorders: true }, &spawn, Some(vec![])).unwrap();
        assert_eq!(term.bar(), vec!["x", "coord", "y", "n"]);
    }

    #[test]
    fn short_id_is_eight_chars_or_fresh() {
        assert_eq!(short_id(Some("abcdef0123")), "abcdef01…");
        assert_eq!(short_id(None), "fresh");
    }
}
