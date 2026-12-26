//! Tabs whose program has ended while the terminal still shows them.
//!
//! Tabby keeps a tab whose shell was killed, with its last screen. That screen still shows Claude's input box or a
//! running turn, so read alone it says `idle` or `active` about a tab with nothing in it, and `resume` then refused to
//! bring the session back because "Claude is already running" (26 Dec 2026).

use std::collections::HashSet;
use std::time::Duration;

use crate::core::adapter::TerminalAdapter;
use crate::core::claude_procs::{claude_procs_of, match_tabs_to_claude, ProcRow};
use crate::core::codex_sessions::match_codex_tabs;
use crate::core::tab_exit::pid_alive;
use crate::core::tab_session::proc_tabs_of;
use crate::types::{AllData, Block, SessionStatus};

/// How long after the first look the second one is taken.
const SECOND_LOOK_MS: u64 = 1500;

/// What two looks at the tab list said about the tabs that had no process in the first.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct GoneTabs {
    /// No process in either look: the program in these has ended.
    pub gone: HashSet<String>,
    /// No process in the first look, and the second found one or got no answer: to be treated as running. A busy
    /// computer can fail to read the pid of a tab that lives.
    pub unsure: HashSet<String>,
}

/// Neither pid the terminal reports for this block belongs to a running process.
fn no_process(b: &Block, alive: &dyn Fn(u32) -> bool) -> bool {
    [b.shell_pid, b.pid].into_iter().flatten().all(|p| p == 0 || !alive(p))
}

/// The tabs in `data` whose program has ended. Looks twice, and never at a terminal where a missing pid can mean
/// something else (see [`TerminalAdapter::missing_pid_means_no_process`]) or without a process table to check against.
/// Costs nothing extra when every tab has a process.
pub fn gone_tabs(adapter: &dyn TerminalAdapter, data: &AllData, proc_rows: Option<&[ProcRow]>) -> GoneTabs {
    gone_tabs_with(adapter, data, proc_rows, &pid_alive, SECOND_LOOK_MS)
}

fn gone_tabs_with(
    adapter: &dyn TerminalAdapter,
    data: &AllData,
    proc_rows: Option<&[ProcRow]>,
    alive: &dyn Fn(u32) -> bool,
    wait_ms: u64,
) -> GoneTabs {
    let mut out = GoneTabs::default();
    let Some(rows) = proc_rows else { return out };
    let suspects: Vec<&String> = data
        .tab_order
        .iter()
        .filter(|t| data.tabs_by_id.get(*t).and_then(|bs| bs.iter().find(|b| b.view == "term")).is_some_and(|b| no_process(b, alive)))
        .collect();
    if suspects.is_empty() || !adapter.missing_pid_means_no_process() {
        return out;
    }

    // An agent that no other tab accounts for and that carries this tab's name may be this tab's own.
    let tabs = proc_tabs_of(data);
    let claude = match_tabs_to_claude(&tabs, rows);
    let codex = match_codex_tabs(&tabs, rows, &[]);
    let taken: HashSet<u32> = claude.values().map(|t| t.proc.pid).collect();
    let loose_names: HashSet<String> =
        claude_procs_of(rows).into_iter().filter(|p| !taken.contains(&p.pid)).filter_map(|p| p.name).collect();

    std::thread::sleep(Duration::from_millis(wait_ms));
    // A tab list that can't be read confirms nothing.
    let again = adapter.blocks_list().unwrap_or_default();
    for t in suspects {
        let named = data.tab_names.get(t).is_some_and(|n| loose_names.contains(n));
        let still = again.iter().find(|b| &b.tabid == t && b.view == "term").is_some_and(|b| no_process(b, alive));
        if !still {
            out.unsure.insert(t.clone());
        } else if !named && !claude.contains_key(t) && !codex.contains_key(t) {
            out.gone.insert(t.clone());
        }
    }
    out
}

/// What a tab's screen says, corrected by whether its program has ended. An empty screen stays `unreadable`: that is a
/// tab the terminal has not started yet, and it already reads as "no process".
pub fn status_unless_gone(on_screen: SessionStatus, gone: bool) -> SessionStatus {
    match on_screen {
        SessionStatus::Unreadable | SessionStatus::Suspended => on_screen,
        _ if gone => SessionStatus::Gone,
        _ => on_screen,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::core::adapter::required_stubs;
    use crate::core::claude_procs::parse_process_table;

    fn tab(id: &str, shell_pid: Option<u32>, pid: Option<u32>) -> Block {
        Block { blockid: id.into(), tabid: id.into(), view: "term".into(), shell_pid, pid, ..Default::default() }
    }

    struct Fake {
        again: Option<Vec<Block>>,
        reliable: bool,
    }
    impl TerminalAdapter for Fake {
        fn blocks_list(&self) -> anyhow::Result<Vec<Block>> {
            self.again.clone().ok_or_else(|| anyhow::anyhow!("no answer"))
        }
        fn send_input(&self, _: &str, _: &str) -> anyhow::Result<serde_json::Value> {
            unimplemented!()
        }
        fn missing_pid_means_no_process(&self) -> bool {
            self.reliable
        }
        required_stubs!();
    }

    fn data(blocks: &[Block]) -> AllData {
        let mut d = AllData { blocks: blocks.to_vec(), ..Default::default() };
        for b in blocks {
            d.tab_order.push(b.tabid.clone());
            d.tab_names.insert(b.tabid.clone(), format!("name-{}", b.tabid));
            d.tabs_by_id.insert(b.tabid.clone(), vec![b.clone()]);
        }
        d
    }

    fn look(first: &[Block], again: Option<Vec<Block>>, rows: &str, reliable: bool) -> GoneTabs {
        gone_tabs_with(&Fake { again, reliable }, &data(first), Some(&parse_process_table(rows)), &|p| p < 100, 0)
    }

    fn set(ids: &[&str]) -> HashSet<String> {
        ids.iter().map(|s| s.to_string()).collect()
    }

    #[test]
    fn a_tab_without_a_process_in_both_looks_is_gone() {
        let tabs = [tab("dead", None, None), tab("live", Some(10), None)];
        assert_eq!(look(&tabs, Some(tabs.to_vec()), "10 1 -zsh", true), GoneTabs { gone: set(&["dead"]), unsure: set(&[]) });
    }

    #[test]
    fn a_pid_that_no_longer_exists_is_no_process() {
        let tabs = [tab("dead", Some(500), Some(501))];
        assert_eq!(look(&tabs, Some(tabs.to_vec()), "10 1 -zsh", true).gone, set(&["dead"]));
        // Tabby's older `pid` is often dead while the shell lives.
        let tabs = [tab("live", Some(10), Some(501))];
        assert_eq!(look(&tabs, Some(tabs.to_vec()), "10 1 -zsh", true), GoneTabs::default());
    }

    #[test]
    fn a_pid_that_could_not_be_read_once_is_not_gone() {
        let first = [tab("t", None, None)];
        let r = look(&first, Some(vec![tab("t", Some(10), None)]), "10 1 -zsh", true);
        assert_eq!(r, GoneTabs { gone: set(&[]), unsure: set(&["t"]) });
        // Neither is a tab whose second look failed, or that has closed since.
        assert_eq!(look(&first, None, "10 1 -zsh", true).gone, set(&[]));
        assert_eq!(look(&first, Some(vec![]), "10 1 -zsh", true).gone, set(&[]));
    }

    #[test]
    fn a_claude_with_the_tabs_name_that_no_tab_accounts_for_keeps_it() {
        let first = [tab("t", None, None)];
        let r = look(&first, Some(first.to_vec()), "50 1 claude --name name-t", true);
        assert_eq!(r, GoneTabs::default());
        // One that runs in another tab of the same name does not.
        let mut d = data(&[tab("t", None, None), tab("u", Some(40), None)]);
        d.tab_names.insert("u".into(), "name-t".into());
        let fake = Fake { again: Some(d.blocks.clone()), reliable: true };
        let rows = parse_process_table("40 1 -zsh\n50 40 claude --name name-t");
        assert_eq!(gone_tabs_with(&fake, &d, Some(&rows), &|p| p < 100, 0).gone, set(&["t"]));
    }

    #[test]
    fn says_nothing_without_a_process_table_or_on_a_terminal_whose_missing_pid_means_nothing() {
        let first = [tab("t", None, None)];
        assert_eq!(look(&first, Some(first.to_vec()), "10 1 -zsh", false), GoneTabs::default());
        let fake = Fake { again: Some(first.to_vec()), reliable: true };
        assert_eq!(gone_tabs_with(&fake, &data(&first), None, &|_| false, 0), GoneTabs::default());
    }

    #[test]
    fn only_a_screen_with_something_on_it_reads_as_gone() {
        use SessionStatus::*;
        for s in [Active, Idle, Terminal] {
            assert_eq!(status_unless_gone(s, true), Gone);
            assert_eq!(status_unless_gone(s, false), s);
        }
        assert_eq!(status_unless_gone(Unreadable, true), Unreadable);
        assert_eq!(status_unless_gone(Suspended, true), Suspended);
    }
}
