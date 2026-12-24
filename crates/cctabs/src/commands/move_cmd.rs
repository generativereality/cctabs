//! `cctabs move --to herdr-app`: every Claude tab of Herdr TUI into the Herdr app, or back. Each conversation is
//! resumed under its own name, in the same order, on the account it was on.
//!
//! One conversation never runs in both. For each tab: stop its Claude and see it gone, close the tab, open it on the
//! other side, and see the same conversation running there. A Claude that won't stop leaves its tab as it was; a tab
//! that doesn't come up on the other side is put back where it came from. Everything that stayed is named, with why.

use std::collections::{HashMap, HashSet};
use std::io::{BufRead, IsTerminal, Write};
use std::sync::{Condvar, Mutex};
use std::time::{Duration, Instant};

use anyhow::{anyhow, bail, Result};

use crate::cli::{Arg, Command, Ctx};
use crate::commands::sessions::tilde_home;
use crate::commands::manifest::{gather_manifest, manifest_json, GatherOpts};
use crate::core::adapter::{NewBlock, TerminalAdapter};
use crate::core::orca_accounts::launch_env_for_session;
use crate::core::claude_procs::{claude_procs_of, descendants_of, live_session_of, live_session_pids, read_process_table, registered_session_of, rows_or_unknown};
use crate::core::codex::Engine;
use crate::core::config_dirs::default_config_root;
use crate::core::fleet_manifest::{ManifestEntry, ManifestResult, Severity};
use crate::core::fleet_state::{fleet_dir, stamped_manifest_path};
use crate::core::herdr::{herdr_server_responds, HerdrAdapter};
use crate::core::herdr_app::{herdr_app_responds, HerdrAppAdapter};
use crate::core::open_session::{open_session_on, OpenSessionOptions};
use crate::core::input_draft::DraftState;
use crate::core::session_rows::{PromptView, SessionRow};
use crate::core::suspend::{read_records, SuspendRecord};
use crate::core::suspend_ops::{open_placeholder_tab_in, terminate, wait_for_placeholder};
use crate::core::tab_exit::{pid_alive, wait_for_tab_exit};
use crate::core::terminal::{detect_terminal, KnownTerminal};
use crate::log;

/// How many tabs are on their way at once.
const AT_ONCE: usize = 8;
const STOP_MS: u64 = 20_000;
const START_MS: u64 = 60_000;

/// Why a shell, an editor or a server stays: nothing to act on, so these are told in one line.
const NO_CLAUDE: &str = "no Claude is running in it";

pub const COMMAND: Command = Command {
    name: "move",
    description: "Move every Claude tab from Herdr TUI to the Herdr app, or back: same conversations, names, order and Claude accounts. A tab that can't move stays open and is named",
    args: &[
        Arg::string("to", "Where the tabs go: herdr-app (the Herdr app) or herdr (Herdr TUI)").required(),
        Arg::string("only", "Comma-separated tab names to move, instead of all of them"),
        Arg::boolean("dry", "Print what would move and what would stay, and stop").short('n'),
        Arg::boolean("yes", "Skip the confirmation").short('y'),
    ],
    run,
};

fn terminal_named(raw: &str) -> Option<KnownTerminal> {
    match raw.trim().to_lowercase().as_str() {
        "herdr-app" | "app" => Some(KnownTerminal::HerdrApp),
        "herdr" | "herdr-tui" | "tui" => Some(KnownTerminal::Herdr),
        _ => None,
    }
}

fn open_adapter(t: KnownTerminal) -> Box<dyn TerminalAdapter> {
    if t == KnownTerminal::HerdrApp { Box::new(HerdrAppAdapter::new()) } else { Box::new(HerdrAdapter::new()) }
}

/// A tab to move, with everything needed to open it again.
#[derive(Debug, Clone, PartialEq)]
struct Traveller {
    row: SessionRow,
    dir: String,
    session_id: String,
    workspace: String,
    suspended: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct Stays {
    name: String,
    why: String,
}

/// Why a Claude can't be stopped right now without losing something: it is working, it waits for an answer, or there is
/// unsent text in its box. Pure. `prompt` is what is in the input box, `None` when no box is on screen; the terminal
/// itself calls a Claude that shows a question idle.
fn mid_thought(status: &str, prompt: Option<&PromptView>) -> Option<String> {
    if status == "active" {
        return Some("Claude is working in it; run the command again when it is done".into());
    }
    let Some(prompt) = prompt else {
        return Some("it shows a question or a menu instead of its input box; answer or close it first".into());
    };
    let typed = prompt.typed.trim();
    if typed.is_empty() {
        return None;
    }
    let shown: String = typed.chars().take(40).collect();
    Some(format!("it has unsent text (\"{shown}\") that would be lost; send or clear it"))
}

/// [`mid_thought`], read off the tab as it is now.
fn mid_thought_now(here: &dyn TerminalAdapter, block_id: &str) -> Result<Option<String>> {
    let prompt = match here.input_draft(block_id) {
        Some(DraftState::Empty { suggestion }) => Some(PromptView { typed: String::new(), suggestion }),
        Some(DraftState::Draft { text, suggestion }) => Some(PromptView { typed: text, suggestion }),
        _ => None,
    };
    Ok(mid_thought(here.detect_session_status(block_id)?.as_str(), prompt.as_ref()))
}

/// Which tabs move, and which stay and why. Pure. `rows` are the tabs with their workspace's name, in the bar's order;
/// `taken` are the names already in use on the other side.
fn plan(rows: &[(String, SessionRow)], m: &ManifestResult, only: &[String], taken: &HashSet<String>) -> (Vec<Traveller>, Vec<Stays>) {
    let mut go = vec![];
    let mut stay = vec![];
    for (workspace, row) in rows {
        if !only.is_empty() && !only.iter().any(|n| n == &row.name) {
            continue;
        }
        let excluded = m.excluded.iter().find(|x| x.name == row.name).map(|_| "you are running this from it; run `cctabs move` from another terminal to move it too".to_string());
        let error = m.problems.iter().find(|p| p.name == row.name && p.severity == Severity::Error).map(|p| p.message.clone());
        let entry: Option<&ManifestEntry> = m.entries.iter().find(|e| e.name == row.name);
        let id = row.session_id.clone().filter(|s| !s.is_empty());
        let suspended = row.status == "suspended";
        let why = if row.current && excluded.is_some() {
            excluded
        } else if row.engine == Some(Engine::Codex) {
            Some("it runs Codex; only Claude tabs move".into())
        } else if row.claude_pid.is_none() && !suspended {
            Some(NO_CLAUDE.into())
        } else if error.is_some() {
            error
        } else if id.is_none() || entry.is_none() {
            Some("its conversation has nothing in it yet, so there is nothing to resume".into())
        } else if let Some(why) = mid_thought(&row.status, row.prompt.as_ref()).filter(|_| !suspended) {
            Some(why)
        } else if taken.contains(&row.name) {
            Some("the other side already has a tab with this name; rename one".into())
        } else {
            None
        };
        match (why, id, entry) {
            (None, Some(session_id), Some(e)) => {
                go.push(Traveller { row: row.clone(), dir: e.dir.clone(), session_id, workspace: workspace.clone(), suspended })
            }
            (why, ..) => stay.push(Stays { name: row.name.clone(), why: why.unwrap_or_else(|| "its conversation could not be read".into()) }),
        }
    }
    (go, stay)
}

/// Tabs are created one after another, in the order they had, while everything before and after runs side by side.
#[derive(Default)]
struct Turns {
    next: Mutex<usize>,
    changed: Condvar,
}

/// A place in the order. Dropped, or passed on, it lets the next one go: a tab that fails never blocks the rest.
struct Turn<'a> {
    turns: &'a Turns,
    n: usize,
    done: Mutex<bool>,
}

impl Turns {
    fn take(&self, n: usize) -> Turn<'_> {
        Turn { turns: self, n, done: Mutex::new(false) }
    }
}

impl Turn<'_> {
    fn wait(&self) {
        let next = self.turns.next.lock().unwrap_or_else(|e| e.into_inner());
        drop(self.turns.changed.wait_while(next, |next| *next < self.n).unwrap_or_else(|e| e.into_inner()));
    }
    fn pass(&self) {
        let mut done = self.done.lock().unwrap_or_else(|e| e.into_inner());
        if *done {
            return;
        }
        self.wait();
        *self.turns.next.lock().unwrap_or_else(|e| e.into_inner()) += 1;
        *done = true;
        self.turns.changed.notify_all();
    }
}

impl Drop for Turn<'_> {
    fn drop(&mut self) {
        self.pass();
    }
}

fn sleep(ms: u64) {
    std::thread::sleep(Duration::from_millis(ms));
}

/// Open the tab in `there`. Returns its id once it exists; `passed` hears of it first.
fn open_in(there: &dyn TerminalAdapter, t: &Traveller, records: &[SuspendRecord], on_open: &dyn Fn(&NewBlock)) -> Result<String> {
    if t.suspended {
        let rec = records.iter().find(|r| r.session_id.eq_ignore_ascii_case(&t.session_id)).cloned().unwrap_or_else(|| SuspendRecord {
            session_id: t.session_id.clone(),
            backend: t.row.backend.clone(),
            config_dir: t.row.config_dir.clone(),
            ..Default::default()
        });
        let rec = SuspendRecord { name: t.row.name.clone(), dir: t.dir.clone(), ..rec };
        let id = open_placeholder_tab_in(there, &rec, false, None, Some(&t.workspace))?;
        on_open(&NewBlock { block_id: id.clone(), tab_id: id.clone() });
        return Ok(id);
    }
    let launch = launch_env_for_session(t.row.backend.as_deref(), t.row.config_dir.as_deref(), Some(&t.session_id));
    let mode = t.row.permission_mode.as_deref().filter(|m| !m.is_empty()).map(|m| format!(" --permission-mode {m}")).unwrap_or_default();
    let name = serde_json::to_string(&t.row.name)?;
    let opened = open_session_on(
        there,
        &OpenSessionOptions {
            tab_name: t.row.name.clone(),
            dir: t.dir.clone(),
            claude_cmd: format!("claude --resume {} --name {name}{mode}", t.session_id),
            env_vars: launch.env,
            model_override: launch.model,
            tail_delay_ms: Some(0),
            background: true,
            workspace: Some(t.workspace.clone()),
            ..Default::default()
        },
        on_open,
    )?;
    Ok(opened.tab_id)
}

/// The conversation is up in that tab: a Claude under the tab's own shell, on this session, that has stayed up.
fn confirm(there: &dyn TerminalAdapter, tab_id: &str, t: &Traveller) -> Result<()> {
    if t.suspended {
        return match wait_for_placeholder(&t.session_id, START_MS) {
            Some(false) => bail!("the sleeping tab did not come up"),
            _ => Ok(()),
        };
    }
    let deadline = Instant::now() + Duration::from_millis(START_MS);
    let mut up: Option<(u32, Instant)> = None;
    let mut seen = String::from("no Claude started in it");
    let mut bare_since: Option<Instant> = None;
    while Instant::now() < deadline {
        let shell = there.blocks_list()?.into_iter().find(|b| b.tabid == tab_id).and_then(|b| b.shell_pid);
        let rows = read_process_table().ok_or_else(|| anyhow!("the process table can't be read"))?;
        let claude = shell.and_then(|s| descendants_of(s, &rows).iter().find_map(|r| claude_procs_of(std::slice::from_ref(r)).into_iter().next()));
        match claude {
            Some(c) => match live_session_of(&c, |pid| registered_session_of(pid, None)) {
                Some(s) if s.id.eq_ignore_ascii_case(&t.session_id) => match up {
                    // A Claude that can't find its conversation says so and exits within a second or two.
                    Some((pid, since)) if pid == c.pid && since.elapsed() > Duration::from_secs(3) => return Ok(()),
                    Some((pid, _)) if pid == c.pid => {}
                    _ => up = Some((c.pid, Instant::now())),
                },
                Some(s) => seen = format!("it came up on another conversation ({})", s.id),
                None => {}
            },
            None if up.is_some() => bail!("Claude started and exited again"),
            // The tab's shell with nothing under it: the line it was given has run and ended.
            None => match shell {
                Some(s) if descendants_of(s, &rows).iter().all(|r| r.pid == s) => {
                    let since = *bare_since.get_or_insert_with(Instant::now);
                    if since.elapsed() > Duration::from_secs(8) {
                        bail!("Claude did not start in it");
                    }
                }
                _ => bare_since = None,
            },
        }
        sleep(500);
    }
    bail!("{seen}")
}

/// Whether that Claude runs a copy of the conversation on another account (`cctabs profile-copy`), by where it is
/// registered.
fn on_another_account(pid: u32, t: &Traveller) -> bool {
    let own = t.row.config_dir.clone().unwrap_or_else(default_config_root);
    registered_session_of(pid, None).is_some() && registered_session_of(pid, Some(&[own])).is_none()
}

/// Stop the tab's Claude, see it gone, and close the tab. The plan can be minutes old by now (the y/N, the tabs before
/// this one), so what the tab is doing is read again right before.
fn leave(here: &dyn TerminalAdapter, t: &Traveller) -> Result<()> {
    if let Some(pid) = t.row.claude_pid.filter(|_| !t.suspended) {
        if let Some(why) = mid_thought_now(here, &t.row.block_id)? {
            bail!("{why}");
        }
        terminate(pid);
        let deadline = Instant::now() + Duration::from_millis(STOP_MS);
        while pid_alive(pid) {
            if Instant::now() > deadline {
                bail!("its Claude (pid {pid}) did not stop within {}s", STOP_MS / 1000);
            }
            sleep(150);
        }
    }
    here.delete_block(&t.row.block_id)?;
    let gone = wait_for_tab_exit(here, &t.row.tab_id, None, STOP_MS, 250);
    if !gone.tab_gone {
        log::warn(format!("{}: its old tab is still open, at a shell; close it by hand", t.row.name));
    }
    let Some(rows) = rows_or_unknown(read_process_table()) else {
        bail!(
            "its old tab is closed, but the list of running programs can't be read, so it was not opened again: `cctabs resume` brings it back, its conversation is {}",
            t.session_id
        );
    };
    let live = live_session_pids(&rows);
    if live.get(&t.session_id.to_lowercase()).is_some_and(|pids| pids.iter().any(|&p| !on_another_account(p, t))) {
        bail!("another Claude is running the same conversation; not starting a second one");
    }
    Ok(())
}

/// Move one tab. `Err` is why it stayed (or that it was put back).
fn move_one(here: &dyn TerminalAdapter, there: &dyn TerminalAdapter, t: &Traveller, records: &[SuspendRecord], turn: Turn) -> Result<String> {
    leave(here, t)?;
    turn.wait();
    let opened: Mutex<Option<String>> = Mutex::new(None);
    let arrived = open_in(there, t, records, &|nb| {
        *opened.lock().unwrap_or_else(|e| e.into_inner()) = Some(nb.tab_id.clone());
        turn.pass();
    })
    .and_then(|id| confirm(there, &id, t).map(|_| id));
    drop(turn);
    let why = match arrived {
        Ok(id) => return Ok(id),
        Err(e) => e,
    };
    // Put it back, once nothing of it is left over there.
    if let Some(id) = opened.into_inner().unwrap_or_else(|e| e.into_inner()) {
        let pid = there.blocks_list().ok().and_then(|b| b.into_iter().find(|b| b.tabid == id)).and_then(|b| b.shell_pid);
        let _ = there.delete_block(&id);
        let gone = wait_for_tab_exit(there, &id, pid, STOP_MS, 250);
        if !gone.process_gone {
            bail!("{why}. Its new tab would not close, so it was not opened again here: look for it on the other side");
        }
    }
    match open_in(here, t, records, &|_| {}).and_then(|id| confirm(here, &id, t)) {
        Ok(()) => bail!("{why}. It is open again where it was"),
        Err(e) => bail!("{why}. Opening it again where it was failed too ({e}): `cctabs resume` brings it back, its conversation is {}", t.session_id),
    }
}

fn ask(question: &str) -> bool {
    print!("? {question} (y/N) ");
    let _ = std::io::stdout().flush();
    let mut line = String::new();
    std::io::stdin().lock().read_line(&mut line).is_ok() && matches!(line.trim().to_lowercase().as_str(), "y" | "yes")
}

fn tabs(n: usize) -> String {
    format!("{n} tab{}", if n == 1 { "" } else { "s" })
}

fn print_stays(stay: &[Stays]) {
    for s in stay {
        log::warn(format!("Stays: {} — {}", s.name, s.why));
    }
}

fn run(ctx: &Ctx) -> Result<()> {
    let raw = ctx.str("to").unwrap_or("");
    let Some(to) = terminal_named(raw) else {
        log::fail(format!("--to {raw}: tabs move between Herdr TUI and the Herdr app. Use --to herdr-app or --to herdr."));
    };
    let from = if to == KnownTerminal::HerdrApp { KnownTerminal::Herdr } else { KnownTerminal::HerdrApp };
    if detect_terminal() == to {
        log::info(format!("Running from the {}; the tabs come from the {}.", to.display_name(), from.display_name()));
    }
    // Both sides first: nothing is stopped for a side that isn't there.
    for side in [from, to] {
        let up = if side == KnownTerminal::HerdrApp { herdr_app_responds() } else { herdr_server_responds() };
        if !up {
            log::fail(match side {
                KnownTerminal::HerdrApp => "The Herdr app isn't open. Open it and run this again.",
                _ => "Herdr TUI isn't running. Start it with `herdr` in a terminal and run this again.",
            });
        }
    }
    let here = open_adapter(from);
    let there = open_adapter(to);
    let gathered = gather_manifest(here.as_ref(), &GatherOpts::default())?;
    let data = here.get_all_data()?;
    let ws_of: HashMap<&str, &str> =
        data.workspaces.iter().flat_map(|w| w.workspacedata.tabids.iter().map(move |t| (t.as_str(), w.workspacedata.name.as_str()))).collect();
    let rows: Vec<(String, SessionRow)> =
        gathered.rows.iter().map(|r| (ws_of.get(r.tab_id.as_str()).unwrap_or(&"").to_string(), r.clone())).collect();
    let only: Vec<String> = ctx.str("only").map(|s| s.split(',').map(|x| x.trim().to_string()).filter(|x| !x.is_empty()).collect()).unwrap_or_default();
    for n in only.iter().filter(|n| !rows.iter().any(|(_, r)| r.name == **n)) {
        log::warn(format!("No tab named \"{n}\" in {}.", from.display_name()));
    }
    let taken: HashSet<String> = there.get_all_data()?.tab_names.into_values().collect();
    let (go, stay) = plan(&rows, &gathered.result, &only, &taken);

    log::info(format!("{} → {}: {} to move", from.display_name(), to.display_name(), tabs(go.len())));
    for t in &go {
        let account = t.row.backend.as_deref().or(t.row.config_dir.as_deref()).map(|a| format!("  [{a}]")).unwrap_or_default();
        log::log(format!("  {}{account}{}", t.row.name, if t.suspended { "  (suspended)" } else { "" }));
    }
    let (other, blocked): (Vec<Stays>, Vec<Stays>) = stay.into_iter().partition(|s| s.why == NO_CLAUDE);
    print_stays(&blocked);
    if !other.is_empty() {
        let names: Vec<&str> = other.iter().map(|s| s.name.as_str()).collect();
        log::log(format!("  Without Claude, so not moved: {}", names.join(", ")));
    }
    if ctx.flag("dry") || go.is_empty() {
        return Ok(());
    }
    if !ctx.flag("yes") {
        if !std::io::stdin().is_terminal() {
            log::fail("Each tab's Claude is stopped and resumed on the other side. Nothing was touched: confirm with the user, then run again with --yes.");
        }
        if !ask(&format!("Move {}?", tabs(go.len()))) {
            log::info("Nothing moved.");
            return Ok(());
        }
    }

    // What to restore from, should this process be stopped halfway.
    let names: HashSet<&str> = go.iter().map(|t| t.row.name.as_str()).collect();
    let entries: Vec<ManifestEntry> = gathered.result.entries.iter().filter(|e| names.contains(e.name.as_str())).cloned().collect();
    let saved = stamped_manifest_path(&chrono::Local::now().naive_local(), None);
    std::fs::create_dir_all(fleet_dir())?;
    std::fs::write(&saved, manifest_json(&entries))?;

    log::info(format!("If this is interrupted: cctabs restore -c -m {}", tilde_home(&saved)));

    let started = Instant::now();
    let records = read_records(None);
    let mut moved = 0;
    let mut failed: Vec<Stays> = vec![];
    for batch in go.chunks(AT_ONCE) {
        let turns = Turns::default();
        std::thread::scope(|s| {
            let jobs: Vec<_> = batch
                .iter()
                .enumerate()
                .map(|(i, t)| {
                    let turn = turns.take(i);
                    let (here, there, records) = (here.as_ref(), there.as_ref(), &records);
                    s.spawn(move || {
                        let r = move_one(here, there, t, records, turn);
                        if r.is_ok() {
                            log::success(t.row.name.clone());
                        }
                        r
                    })
                })
                .collect();
            for (t, j) in batch.iter().zip(jobs) {
                match j.join().unwrap_or_else(|_| Err(anyhow!("cctabs failed while moving it"))) {
                    Ok(_) => moved += 1,
                    Err(e) => failed.push(Stays { name: t.row.name.clone(), why: e.to_string() }),
                }
            }
        });
    }
    here.close_socket();
    there.close_socket();
    print_stays(&failed);
    log::success(format!("Moved {} to {} in {}s.", tabs(moved), to.display_name(), started.elapsed().as_secs()));
    if moved < go.len() {
        std::process::exit(1);
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::core::fleet_manifest::{Excluded, ManifestProblem, ProblemCode};
    use crate::core::session_lookup::SessionLookup;

    fn row(name: &str) -> SessionRow {
        SessionRow {
            session_id: Some(format!("{name}-id")),
            claude_pid: Some(7),
            prompt: Some(PromptView { typed: String::new(), suggestion: None }),
            ..SessionRow::new("b", &format!("tab-{name}"), name, "/w", "idle", SessionLookup::Found)
        }
    }
    fn result(rows: &[SessionRow]) -> ManifestResult {
        ManifestResult {
            entries: rows.iter().map(|r| ManifestEntry { name: r.name.clone(), dir: r.cwd.clone(), session_id: r.session_id.clone(), ..Default::default() }).collect(),
            excluded: vec![],
            problems: vec![],
        }
    }
    fn planned(rows: Vec<SessionRow>, m: ManifestResult, only: &[&str], taken: &[&str]) -> (Vec<String>, Vec<Stays>) {
        let rows: Vec<(String, SessionRow)> = rows.into_iter().map(|r| ("shop".to_string(), r)).collect();
        let only: Vec<String> = only.iter().map(|s| s.to_string()).collect();
        let (go, stay) = plan(&rows, &m, &only, &taken.iter().map(|s| s.to_string()).collect());
        (go.into_iter().map(|t| t.row.name).collect(), stay)
    }

    #[test]
    fn moves_in_the_bars_order_and_names_what_stays() {
        let busy = SessionRow { status: "active".into(), ..row("busy") };
        let draft = SessionRow { prompt: Some(PromptView { typed: "half a thought".into(), suggestion: None }), ..row("draft") };
        let ghost = SessionRow { prompt: Some(PromptView { typed: String::new(), suggestion: Some("fix it".into()) }), ..row("ghost") };
        let asking = SessionRow { prompt: None, ..row("asking") };
        let shell = SessionRow { claude_pid: None, session_id: None, ..row("shell") };
        let fresh = SessionRow { session_id: None, ..row("fresh") };
        let asleep = SessionRow { claude_pid: None, status: "suspended".into(), prompt: None, ..row("asleep") };
        let codex = SessionRow { engine: Some(Engine::Codex), claude_pid: None, ..row("codex") };
        let rows = vec![row("web"), busy, draft, asking, ghost, shell, fresh, asleep, codex, row("api")];
        let m = result(&rows);
        let (go, stay) = planned(rows, m, &[], &["api"]);
        assert_eq!(go, ["web", "ghost", "asleep"]);
        assert_eq!(stay.iter().map(|s| s.name.as_str()).collect::<Vec<_>>(), ["busy", "draft", "asking", "shell", "fresh", "codex", "api"]);
        assert!(stay[1].why.contains("half a thought"));
        assert!(stay[2].why.contains("a question"));
    }

    #[test]
    fn a_manifest_error_or_the_calling_tab_stays() {
        let me = SessionRow { current: true, ..row("me") };
        let rows = vec![me, row("twin")];
        let mut m = result(&rows[1..]);
        m.excluded.push(Excluded { name: "me".into(), reason: "the calling session".into() });
        m.problems.push(ManifestProblem { name: "twin".into(), severity: Severity::Error, code: ProblemCode::DuplicateSession, message: "two tabs, one conversation".into() });
        let (go, stay) = planned(rows, m, &[], &[]);
        assert!(go.is_empty());
        assert!(stay[0].why.contains("another terminal"));
        assert_eq!(stay[1].why, "two tabs, one conversation");
    }

    #[test]
    fn only_limits_both_lists() {
        let rows = vec![row("web"), SessionRow { status: "active".into(), ..row("busy") }];
        let m = result(&rows);
        assert_eq!(planned(rows, m, &["web"], &[]), (vec!["web".to_string()], vec![]));
    }

    #[test]
    fn turns_keep_the_order_and_a_failure_does_not_block() {
        let turns = Turns::default();
        let made = Mutex::new(vec![]);
        std::thread::scope(|s| {
            for i in 0..6usize {
                let turn = turns.take(i);
                let made = &made;
                s.spawn(move || {
                    sleep(((6 - i) * 5) as u64);
                    if i == 2 {
                        return;
                    }
                    turn.wait();
                    made.lock().unwrap().push(i);
                    turn.pass();
                });
            }
        });
        assert_eq!(*made.lock().unwrap(), [0, 1, 3, 4, 5]);
    }

    #[test]
    fn names_both_sides() {
        assert_eq!(terminal_named("herdr-app"), Some(KnownTerminal::HerdrApp));
        assert_eq!(terminal_named("Herdr"), Some(KnownTerminal::Herdr));
        assert_eq!(terminal_named("tabby"), None);
    }
}
