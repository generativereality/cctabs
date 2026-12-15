//! Port of `src/core/restart-plan.ts`: the planning half of `cctabs restart` — which pid to stop for which entry.
//!
//! The rule that governs all of it is **never signal a process you cannot tie to an entry exactly**. Stopping the
//! wrong Claude loses a turn in flight; stopping one whose session we can't name loses its context for good, since
//! restore would then start it fresh. So a pid is taken only from:
//!
//!   - `argv` — a live Claude launched with `--resume <entry's id>`. Exact.
//!   - `shell-pid` — the Claude under the tab's own shell (`stable-pid`), in a tab whose session resolved to the
//!     entry's id. Exact about the *tab*; the session is the tab's title match. So a shell-pid Claude whose own argv
//!     names a DIFFERENT session is refused — restarting it would swap the conversation it is running for the one
//!     the title points at.
//!
//! A Claude matched only by its spawn-time `--name` is a guess and is left alone, reported as "restart by hand".
//! Pure.

use std::collections::{HashMap, HashSet};

use crate::core::codex::Engine;
use crate::core::restore_plan::RestoreEntry;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RestartVia {
    Argv,
    ShellPid,
}

impl RestartVia {
    pub fn as_str(&self) -> &'static str {
        match self {
            RestartVia::Argv => "argv",
            RestartVia::ShellPid => "shell-pid",
        }
    }
}

#[derive(Debug, Clone, PartialEq)]
pub struct RestartTarget {
    pub entry: RestoreEntry,
    pub pids: Vec<u32>,
    pub via: RestartVia,
}

#[derive(Debug, Clone, Default, PartialEq)]
pub struct RestartPlan {
    /// Stop these, then restore them.
    pub targets: Vec<RestartTarget>,
    /// Have a session but no running Claude: restore brings them up, nothing to stop.
    pub not_running: Vec<RestoreEntry>,
    /// Running, but not tied to a pid exactly — left alone.
    pub hand_only: Vec<RestoreEntry>,
    /// No session id: restarting would lose the context, so left alone.
    pub no_session: Vec<RestoreEntry>,
    /// Would have meant signalling our own process tree. Left alone.
    pub protected: Vec<RestoreEntry>,
}

#[derive(Debug, Clone, Default)]
pub struct RestartInputs {
    pub codex_live_session_pids: Option<HashMap<String, Vec<u32>>>,
    pub codex_shell_pid: Option<HashMap<String, u32>>,
    /// Session id → pids of Claudes launched on it (from argv).
    pub live_session_pids: HashMap<String, Vec<u32>>,
    /// Session id → the Claude pid found under that tab's own shell.
    pub shell_pid_claude: HashMap<String, u32>,
    /// Session ids whose tab has a Claude matched only by `--name`.
    pub name_only: HashSet<String>,
    /// Our own pid and every ancestor — never signalled.
    pub self_pids: HashSet<u32>,
    /// Pid → the session its argv says it was launched on (`--resume`/`--session-id`).
    pub launched_session: Option<HashMap<u32, String>>,
}

pub fn plan_restart(entries: &[RestoreEntry], inputs: &RestartInputs) -> RestartPlan {
    let mut plan = RestartPlan::default();

    for entry in entries {
        let Some(id) = entry.session_id.as_deref().filter(|s| !s.is_empty()) else {
            plan.no_session.push(entry.clone());
            continue;
        };
        let codex = entry.engine == Some(Engine::Codex);

        let from_argv: Vec<u32> = if codex {
            inputs.codex_live_session_pids.as_ref().and_then(|m| m.get(id)).cloned().unwrap_or_default()
        } else {
            inputs.live_session_pids.get(id).cloned().unwrap_or_default()
        };
        let mut from_shell: Option<u32> =
            if codex { inputs.codex_shell_pid.as_ref().and_then(|m| m.get(id)).copied() } else { inputs.shell_pid_claude.get(id).copied() };
        let shell_launched = from_shell.and_then(|p| inputs.launched_session.as_ref().and_then(|m| m.get(&p)));
        let shell_conflicts = shell_launched.is_some_and(|l| l != id);
        if shell_conflicts {
            from_shell = None;
        }
        let mut pids: Vec<u32> = Vec::new();
        for p in from_argv.iter().copied().chain(from_shell) {
            if !pids.contains(&p) {
                pids.push(p);
            }
        }

        if pids.iter().any(|p| inputs.self_pids.contains(p)) {
            plan.protected.push(entry.clone());
            continue;
        }
        if !pids.is_empty() {
            let via = if from_argv.is_empty() { RestartVia::ShellPid } else { RestartVia::Argv };
            plan.targets.push(RestartTarget { entry: entry.clone(), pids, via });
            continue;
        }
        if shell_conflicts || (!codex && inputs.name_only.contains(id)) {
            plan.hand_only.push(entry.clone());
            continue;
        }
        plan.not_running.push(entry.clone());
    }

    plan
}

/// Entries whose session should be running once the restart is done. `still_running` are targets that refused to
/// stop, by identity: references to `plan.targets[i].entry` (TS passed a `Set` of those same objects).
pub fn entries_to_restore(plan: &RestartPlan, still_running: &[&RestoreEntry]) -> Vec<RestoreEntry> {
    plan.targets
        .iter()
        .map(|t| &t.entry)
        .filter(|e| !still_running.iter().any(|s| std::ptr::eq(*s, *e)))
        .chain(plan.not_running.iter())
        .cloned()
        .collect()
}

#[derive(Debug, Clone, Default, PartialEq)]
pub struct RestartAudit {
    pub ok: Vec<RestoreEntry>,
    pub missing: Vec<RestoreEntry>,
    pub doubled: Vec<RestoreEntry>,
}

/// The post-restart audit, relative to the manifest rather than the machine.
///
/// The hand-rolled check was "count every Claude without `--resume`, must be 0" — which reads 1 the moment any tab
/// has been opened fresh, including the one driving the restart. What actually matters is narrower and exact: every
/// entry this restart was meant to bring back has a live Claude launched on its id. One that doesn't is the
/// dangerous case — a tab that looks running but came back EMPTY, replayed without `--resume`. Pure.
pub fn audit_restart(
    restored: &[RestoreEntry],
    live_session_pids: &HashMap<String, Vec<u32>>,
    codex_live_session_pids: &HashMap<String, Vec<u32>>,
) -> RestartAudit {
    let mut out = RestartAudit::default();
    for e in restored {
        let n = match e.session_id.as_deref().filter(|s| !s.is_empty()) {
            Some(id) => {
                let map = if e.engine == Some(Engine::Codex) { codex_live_session_pids } else { live_session_pids };
                map.get(id).map(|v| v.len()).unwrap_or(0)
            }
            None => 0,
        };
        if n == 0 {
            out.missing.push(e.clone());
        } else if n > 1 {
            out.doubled.push(e.clone());
        } else {
            out.ok.push(e.clone());
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn e(name: &str, session_id: Option<&str>) -> RestoreEntry {
        RestoreEntry {
            name: name.into(),
            dir: Some(format!("/w/{name}")),
            session_id: session_id.map(String::from),
            ..Default::default()
        }
    }
    fn inputs() -> RestartInputs {
        RestartInputs { self_pids: [1000, 999].into_iter().collect(), ..Default::default() }
    }
    fn live(v: &[(&str, &[u32])]) -> HashMap<String, Vec<u32>> {
        v.iter().map(|(k, p)| (k.to_string(), p.to_vec())).collect()
    }
    fn names(v: &[RestoreEntry]) -> Vec<&str> {
        v.iter().map(|x| x.name.as_str()).collect()
    }

    #[test]
    fn targets_the_claude_whose_argv_resumes_the_entrys_id() {
        let plan = plan_restart(&[e("a", Some("S1"))], &RestartInputs { live_session_pids: live(&[("S1", &[11])]), ..inputs() });
        assert_eq!(plan.targets, vec![RestartTarget { entry: e("a", Some("S1")), pids: vec![11], via: RestartVia::Argv }]);
    }

    #[test]
    fn targets_a_fresh_launched_claude_only_through_the_exact_shell_pid_route() {
        let plan = plan_restart(
            &[e("a", Some("S1"))],
            &RestartInputs { shell_pid_claude: [("S1".to_string(), 12)].into_iter().collect(), ..inputs() },
        );
        assert_eq!(plan.targets[0].pids, vec![12]);
        assert_eq!(plan.targets[0].via, RestartVia::ShellPid);
    }

    // The shell pid ties the Claude to the tab, not to the session: the tab's session is a title match. A Claude
    // whose own argv resumes something else is running a different conversation, and restarting it onto the title's
    // session would swap one for the other.
    #[test]
    fn refuses_a_shell_pid_claude_whose_argv_names_a_different_session() {
        let plan = plan_restart(
            &[e("a", Some("S1"))],
            &RestartInputs {
                shell_pid_claude: [("S1".to_string(), 12)].into_iter().collect(),
                launched_session: Some([(12, "S2".to_string())].into_iter().collect()),
                ..inputs()
            },
        );
        assert!(plan.targets.is_empty());
        assert_eq!(names(&plan.hand_only), vec!["a"]);
    }

    #[test]
    fn still_takes_a_shell_pid_claude_whose_argv_agrees_or_names_nothing() {
        for launched in [[(12u32, "S1".to_string())].into_iter().collect::<HashMap<_, _>>(), HashMap::new()] {
            let plan = plan_restart(
                &[e("a", Some("S1"))],
                &RestartInputs {
                    shell_pid_claude: [("S1".to_string(), 12)].into_iter().collect(),
                    launched_session: Some(launched),
                    ..inputs()
                },
            );
            assert_eq!(plan.targets[0].pids, vec![12]);
            assert_eq!(plan.targets[0].via, RestartVia::ShellPid);
        }
    }

    #[test]
    fn leaves_a_claude_matched_only_by_name_for_a_human() {
        let plan = plan_restart(&[e("a", Some("S1"))], &RestartInputs { name_only: ["S1".to_string()].into_iter().collect(), ..inputs() });
        assert!(plan.targets.is_empty());
        assert_eq!(names(&plan.hand_only), vec!["a"]);
    }

    #[test]
    fn never_targets_our_own_process_tree_whatever_the_manifest_says() {
        let plan = plan_restart(&[e("me", Some("S1"))], &RestartInputs { live_session_pids: live(&[("S1", &[999])]), ..inputs() });
        assert!(plan.targets.is_empty());
        assert_eq!(names(&plan.protected), vec!["me"]);
    }

    #[test]
    fn stops_every_process_on_a_session_that_two_claudes_are_running() {
        let plan = plan_restart(&[e("a", Some("S1"))], &RestartInputs { live_session_pids: live(&[("S1", &[11, 21])]), ..inputs() });
        assert_eq!(plan.targets[0].pids, vec![11, 21]);
    }

    #[test]
    fn does_not_touch_an_entry_with_no_session_id() {
        let plan = plan_restart(&[e("fresh", None)], &inputs());
        assert_eq!(names(&plan.no_session), vec!["fresh"]);
    }

    #[test]
    fn lists_a_session_with_no_running_claude_for_restore_with_nothing_to_stop() {
        let plan = plan_restart(&[e("down", Some("S9"))], &inputs());
        assert_eq!(names(&plan.not_running), vec!["down"]);
        assert_eq!(names(&entries_to_restore(&plan, &[])), vec!["down"]);
    }

    #[test]
    fn does_not_restore_a_target_that_refused_to_stop() {
        let plan = plan_restart(
            &[e("a", Some("S1")), e("b", Some("S2"))],
            &RestartInputs { live_session_pids: live(&[("S1", &[11]), ("S2", &[12])]), ..inputs() },
        );
        let stuck = [&plan.targets[0].entry];
        assert_eq!(names(&entries_to_restore(&plan, &stuck)), vec!["b"]);
    }

    #[test]
    fn audit_is_relative_to_the_manifest() {
        let r = audit_restart(&[e("a", Some("S1"))], &live(&[("S1", &[11])]), &HashMap::new());
        assert_eq!(names(&r.ok), vec!["a"]);
        assert!(r.missing.is_empty());
    }

    #[test]
    fn audit_names_a_tab_that_came_back_without_its_session() {
        let r = audit_restart(&[e("a", Some("S1")), e("b", Some("S2"))], &live(&[("S1", &[11])]), &HashMap::new());
        assert_eq!(names(&r.missing), vec!["b"]);
    }

    #[test]
    fn audit_names_a_session_that_came_back_twice() {
        let r = audit_restart(&[e("a", Some("S1"))], &live(&[("S1", &[11, 12])]), &HashMap::new());
        assert_eq!(names(&r.doubled), vec!["a"]);
    }
}
