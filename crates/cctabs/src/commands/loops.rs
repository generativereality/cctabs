//! `/loop` timers around a restart, as `restart-app`, `prepare-reboot`, `restore --pending` and `restart` handle them.

use std::time::Duration;

use crate::core::fleet_state::fleet_dir;
use crate::core::loop_timers::{clock, labels, set_again, waiting_loop, LoopDeps, LoopOutcome, WaitingLoop};
use crate::core::restore_age::now_ms;
use crate::core::session::pjoin;
use crate::core::terminal::run_captured;
use crate::log;

/// How long a resumed session gets to set its timer after it was asked.
const SET_WAIT_MS: i64 = 120_000;

/// The timers these `(tab name, session id)` pairs are waiting on.
pub fn loops_of<'a>(sessions: impl Iterator<Item = (&'a str, &'a str)>) -> Vec<WaitingLoop> {
    let now = now_ms();
    sessions.filter_map(|(name, id)| waiting_loop(name, id, now)).collect()
}

pub fn warn_of_loops(loops: &[WaitingLoop]) {
    if !loops.is_empty() {
        log::warn(format!(
            "{} tab(s) have a /loop waiting on a timer, which this clears: {}. cctabs asks each one to set it again once it is back, which takes one short turn per tab.",
            loops.len(),
            labels(loops)
        ));
    }
}

/// `cctabs send`, with its wait for a ready prompt, its draft guard and its check of what arrived.
fn send(name: &str, text: &str) -> Result<(), String> {
    let exe = std::env::current_exe().map_err(|e| e.to_string())?.to_string_lossy().to_string();
    let file = pjoin(&fleet_dir(), &format!("loop-request-{}.txt", std::process::id()));
    std::fs::create_dir_all(fleet_dir()).and_then(|()| std::fs::write(&file, text)).map_err(|e| e.to_string())?;
    let args = ["send", name, "--file", &file, "--wait-for-prompt", "--wait-timeout", "60", "--verify"];
    let r = run_captured(&exe, &args, None, Some(Duration::from_secs(180)));
    let _ = std::fs::remove_file(&file);
    if r.status == Some(0) {
        return Ok(());
    }
    let said = format!("{}\n{}", r.stdout, r.stderr);
    let last = said.lines().map(str::trim).rfind(|l| !l.is_empty()).map(str::to_string);
    Err(r.error.or(last).unwrap_or_else(|| "cctabs send failed".into()))
}

/// Ask these sessions to set their timers again and say what came of it. Returns the ones that were not reached.
pub fn set_loops_again(loops: &[WaitingLoop]) -> Vec<WaitingLoop> {
    if loops.is_empty() {
        return vec![];
    }
    log::info(format!("Asking {} tab(s) to set their /loop timer again: {}…", loops.len(), labels(loops)));
    let outcomes = set_again(
        loops,
        &LoopDeps {
            send: &send,
            waiting: &|l| waiting_loop(&l.name, &l.session_id, now_ms()),
            now: &now_ms,
            sleep: &|ms| std::thread::sleep(Duration::from_millis(ms)),
        },
        SET_WAIT_MS,
    );
    let mut missed = Vec::new();
    for (l, o) in loops.iter().zip(outcomes) {
        match o {
            LoopOutcome::Set(due) => log::success(format!("{}: its /loop goes on at {}", l.name, clock(due))),
            LoopOutcome::NotSeen => log::warn(format!(
                "{}: asked to set its /loop timer again, but no new timer was seen yet. Look at the tab; it was due {} with: {}",
                l.name,
                clock(l.due_at),
                l.prompt
            )),
            LoopOutcome::NotSent(why) => {
                log::warn(format!(
                    "{}: its /loop has STOPPED; the request to set its timer again did not arrive ({why}). It was due {} with: {}",
                    l.name,
                    clock(l.due_at),
                    l.prompt
                ));
                missed.push(l.clone());
            }
        }
    }
    missed
}
