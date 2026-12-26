//! Port of `src/core/tab-session.ts`: the session the Claude in a tab is on, asked of the process.
//!
//! The `registeredSessionOf` cases of `tab-session.test.ts` are tested with `claude_procs`, which owns it.

use crate::core::claude_procs::{live_session_of, match_tabs_to_claude, registered_session_of, LiveVia, ProcMatchVia, ProcRow, ProcTab, TabProc};
use crate::core::session::js_slice;
use crate::types::AllData;

/// Every terminal tab, in tab order, reduced to what process matching needs. Pure.
pub fn proc_tabs_of(data: &AllData) -> Vec<ProcTab> {
    data.tab_order
        .iter()
        .filter_map(|tab_id| {
            let term = data.tabs_by_id.get(tab_id)?.iter().find(|b| b.view == "term")?;
            Some(ProcTab {
                tab_id: tab_id.clone(),
                name: data.tab_names.get(tab_id).cloned().unwrap_or_else(|| js_slice(tab_id, 8)),
                shell_pid: term.shell_pid,
                cwd: None,
            })
        })
        .collect()
}

/// The live session in a tab, and the Claude pid it was read from.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LiveTabSession {
    pub id: String,
    pub via: LiveVia,
    pub pid: u32,
}

/// The session the Claude running in `tab_id` is on, asked of the process rather than the transcripts, reading
/// Claude Code's registry of live processes.
pub fn live_tab_session(tab_id: &str, tabs: &[ProcTab], rows: Option<&[ProcRow]>) -> Option<LiveTabSession> {
    live_tab_session_with(tab_id, tabs, rows, |pid| registered_session_of(pid, None))
}

/// [`live_tab_session`] with the registry read injected. Pure but for `registered`.
///
/// The answer for a tab the by-title search can't place: one renamed after Claude started (`transcript clerk-dev`
/// failed with "nothing here is titled after this tab, but 48 transcript(s) exist", 2026-10-19, for a tab whose Claude
/// was running fine). `tabs` must be ALL tabs, not just this one — name matching is only trusted when the name is
/// unique among them.
pub fn live_tab_session_with(
    tab_id: &str,
    tabs: &[ProcTab],
    rows: Option<&[ProcRow]>,
    registered: impl Fn(u32) -> Option<String>,
) -> Option<LiveTabSession> {
    let rows = rows?;
    let proc = match_tabs_to_claude(tabs, rows).remove(tab_id)?.proc;
    let live = live_session_of(&proc, registered)?;
    Some(LiveTabSession { id: live.id, via: live.via, pid: proc.pid })
}

/// The session a tab is on when there is nothing to guess: the Claude under the tab's own shell, by its entry in Claude
/// Code's registry. This one wins over a transcript that merely carries the tab's title: two tabs with one name in one
/// folder have two conversations, and the title finds the newest of them for both (26 Dec 2026).
///
/// Argv is not enough for that. It names the session Claude was started on, and `/clear` or `/resume` moves on from it.
pub fn exact_session_of(tp: &TabProc, registered: impl Fn(u32) -> Option<String>) -> Option<String> {
    if tp.via != ProcMatchVia::ShellPid {
        return None;
    }
    registered(tp.proc.pid).filter(|s| !s.is_empty())
}

/// [`exact_session_of`] the Claude running in `tab_id`.
pub fn exact_tab_session(tab_id: &str, tabs: &[ProcTab], rows: Option<&[ProcRow]>) -> Option<String> {
    let tp = match_tabs_to_claude(tabs, rows?).remove(tab_id)?;
    exact_session_of(&tp, |pid| registered_session_of(pid, None))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::core::claude_procs::parse_process_table;
    use crate::types::Block;

    const A: &str = "aaaaaaaa-1111-4111-8111-111111111111";
    const C: &str = "cccccccc-3333-4333-8333-333333333333";

    // clerk-dev, 2026-10-19: tab renamed after Claude started, so no transcript is titled after it — but its Claude is
    // running, under the tab's shell.
    fn rows() -> Vec<ProcRow> {
        parse_process_table(&format!(
            "
  100     1 /Applications/Tabby.app/Contents/MacOS/Tabby
  200   100 /bin/zsh -l
  201   200 claude --resume {A} --name old-name
  300   100 /bin/zsh -l
  301   300 claude
"
        ))
    }
    fn tabs() -> Vec<ProcTab> {
        vec![
            ProcTab { tab_id: "clerk".into(), name: "clerk-dev".into(), shell_pid: Some(200), cwd: None },
            ProcTab { tab_id: "fresh".into(), name: "fresh-renamed".into(), shell_pid: Some(300), cwd: None },
        ]
    }

    #[test]
    fn names_a_renamed_tabs_session_from_its_claudes_argv() {
        assert_eq!(
            live_tab_session_with("clerk", &tabs(), Some(&rows()), |_| None),
            Some(LiveTabSession { id: A.into(), via: LiveVia::Argv, pid: 201 })
        );
    }

    #[test]
    fn prefers_claude_codes_own_registry_which_also_knows_a_session_started_fresh() {
        let reg = |pid: u32| (pid == 301).then(|| C.to_string());
        assert_eq!(
            live_tab_session_with("fresh", &tabs(), Some(&rows()), reg),
            Some(LiveTabSession { id: C.into(), via: LiveVia::Registry, pid: 301 })
        );
        assert_eq!(live_tab_session_with("fresh", &tabs(), Some(&rows()), |_| None), None);
    }

    #[test]
    fn is_exact_only_from_the_registry_and_under_the_tabs_own_shell() {
        let two = tabs();
        let mut by_tab = match_tabs_to_claude(&two, &rows());
        let clerk = by_tab.remove("clerk").unwrap();
        assert_eq!(exact_session_of(&clerk, |pid| (pid == 201).then(|| C.to_string())), Some(C.into()));
        // Its argv names A, which `/clear` may have left behind.
        assert_eq!(exact_session_of(&clerk, |_| None), None);
        let by_name = TabProc { via: ProcMatchVia::ArgvName, ..clerk };
        assert_eq!(exact_session_of(&by_name, |_| Some(C.into())), None);
    }

    #[test]
    fn has_no_answer_without_a_process_table_or_a_matching_tab() {
        assert_eq!(live_tab_session_with("clerk", &tabs(), None, |_| None), None);
        assert_eq!(live_tab_session_with("nope", &tabs(), Some(&rows()), |_| None), None);
    }

    #[test]
    fn keeps_terminal_tabs_with_their_shell_pid_and_name() {
        let mut data = AllData::default();
        data.tabs_by_id.insert("t1".into(), vec![Block { view: "term".into(), shell_pid: Some(5), ..Default::default() }]);
        data.tabs_by_id.insert("t2".into(), vec![Block { view: "web".into(), ..Default::default() }]);
        data.tab_order = vec!["t1".into(), "t2".into()];
        data.tab_names.insert("t1".into(), "one".into());
        assert_eq!(proc_tabs_of(&data), vec![ProcTab { tab_id: "t1".into(), name: "one".into(), shell_pid: Some(5), cwd: None }]);
    }
}
