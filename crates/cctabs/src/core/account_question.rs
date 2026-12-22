//! Claude Code's question when a conversation is opened on another account than the one it started on.
//!
//! Since 2.1.339 `claude --resume` stops there before the session takes a message. Measured on 2.1.355, 2026-12-22:
//!
//! ```text
//!   This session belongs to another account
//!   Started as    another account
//!   Logged in as  me@example.org
//!   ❯ Exit Claude Code
//!     Change login
//!     Copy to me@example.org and continue
//!   enter to confirm · esc to exit
//! ```
//!
//! and after the copy row:
//!
//! ```text
//!   Copy this session to me@example.org?
//!   Continuing this conversation in a new account shares its history, including the files that Claude read, with
//!   that account.
//!     Continue
//!   ❯ Go Back
//!   enter to confirm · esc to cancel
//! ```
//!
//! Both start on the row that does NOT continue, so a bare Enter quits or goes back. `--fork-session` is asked too.
//! Continuing gives the conversation a NEW session id and the name `<first prompt> (Branch)`: the name the tab was
//! opened under stays on the file that was resumed, so without a rename a later `restore` by name would bring back
//! the copy from before the question.
//!
//! The question protects a conversation from landing with the wrong organization. cctabs answers it in one case only:
//! `profile-copy`, where the user named the account and was told what goes there. The *don't ask again* choice is
//! never picked: that is the user's.

use std::sync::LazyLock;
use std::thread::sleep;
use std::time::Duration;

use anyhow::Result;
use cctabs_core::pane::claude_account_move_choice;
use regex::Regex;

use crate::core::adapter::TerminalAdapter;
use crate::core::open_session::{read_tab, send_text_with_confirmation, ConfirmedSendOptions};
use crate::core::session_status::claude_input_ready;
use crate::log;

/// Which of the two questions a tab shows.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AccountQuestion {
    /// *This session belongs to another account*. `can_copy`: it offers *Copy to <account> and continue*.
    Belongs { can_copy: bool },
    /// *Continuing this conversation in a new account shares its history …*
    Shares,
}

/// What became of the question.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AccountAnswer {
    NotAsked,
    /// Answered, and the conversation continues under the tab's own name.
    Continued,
    /// Answered, but the continued session could not be given the tab's name.
    ContinuedUnnamed,
    /// The tab is waiting on it.
    Waiting,
}

fn squash(s: &str) -> String {
    s.chars().filter(|c| !c.is_whitespace()).collect()
}

static FOOTER: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"(?i)entertoconfirm").unwrap());
const BELONGS: &str = "Thissessionbelongstoanotheraccount";
const SHARES: &str = "inanewaccountsharesitshistory";
/// What Claude prints once the conversation has been copied.
const COPIED: &str = "Theoriginalstayswiththeaccountthatstartedit";

/// The text of the question on screen, whitespace removed, from its title on. `None` when neither question is the
/// latest thing on screen. A tab whose terminal reports only its output stream keeps answered questions above, so the
/// latest one counts, and only while nothing Claude prints afterwards follows it.
fn question_region(buffer: &str) -> Option<(AccountQuestion, String)> {
    let flat = squash(buffer);
    let belongs = flat.rfind(BELONGS);
    let shares = flat.rfind(SHARES);
    let start = belongs.max(shares)?;
    let region = &flat[start..];
    if !FOOTER.is_match(region) || region.contains(COPIED) {
        return None;
    }
    let q = if shares > belongs {
        AccountQuestion::Shares
    } else {
        AccountQuestion::Belongs { can_copy: claude_account_move_choice(buffer) == Some("and continue") }
    };
    Some((q, region.to_string()))
}

/// The question a tab is waiting on, if it is one of the two.
pub fn account_question(buffer: &str) -> Option<AccountQuestion> {
    question_region(buffer).map(|(q, _)| q)
}

/// Is the cursor on the row that continues? Looks at the last cursor drawn, for terminals that only give the stream.
fn cursor_on_continue(q: AccountQuestion, region: &str) -> bool {
    let Some((_, row)) = region.rsplit_once('❯') else { return false };
    match q {
        AccountQuestion::Belongs { .. } => row.starts_with("Copyto") && row.contains("andcontinue"),
        // The plain row, never "Continue, and don't ask again for …".
        AccountQuestion::Shares => row.starts_with("Continue") && !row.starts_with("Continue,") && !row.starts_with("Continuethis"),
    }
}

/// Answer both questions so that the conversation continues in the new account. `Ok(false)`: the tab is still on one.
/// One arrow at a time, and Enter only once the cursor has been seen on the right row.
fn answer(adapter: &dyn TerminalAdapter, block_id: &str, nap: &dyn Fn(u64)) -> Result<bool> {
    // The dialog's key handler attaches a moment after it is drawn.
    nap(1200);
    let mut moves = 0;
    let mut enters = 0;
    // About 40 s: a long conversation takes a while to copy.
    for _ in 0..80 {
        let screen = read_tab(adapter, block_id, 40);
        if squash(&screen).contains(COPIED) {
            return Ok(true);
        }
        let Some((q, region)) = question_region(&screen) else {
            // Between the two questions the screen is briefly neither, so only Claude's own input box counts.
            if enters > 0 && claude_input_ready(&screen) {
                return Ok(true);
            }
            nap(500);
            continue;
        };
        if cursor_on_continue(q, &region) {
            if enters >= 6 {
                return Ok(false);
            }
            adapter.send_input(block_id, "\r")?;
            enters += 1;
            nap(1000);
            continue;
        }
        if q == (AccountQuestion::Belongs { can_copy: false }) || moves >= 12 {
            return Ok(false);
        }
        adapter.send_input(block_id, if q == AccountQuestion::Shares { "\x1b[A" } else { "\x1b[B" })?;
        moves += 1;
        nap(500);
    }
    Ok(false)
}

/// Give the continued session the tab's name back.
fn rename(adapter: &dyn TerminalAdapter, block_id: &str, name: &str, nap: &dyn Fn(u64)) -> Result<bool> {
    let renamed = squash(&format!("Session renamed to: {name}"));
    for _ in 0..3 {
        nap(1500);
        // Never type into anything but Claude's input: a tab whose Claude has quit is a shell.
        if !claude_input_ready(&read_tab(adapter, block_id, 40)) {
            continue;
        }
        let sent = send_text_with_confirmation(
            adapter,
            block_id,
            &format!("/rename {name}"),
            ConfirmedSendOptions { sleep: Some(nap), ..Default::default() },
        )?;
        if !sent.landed {
            continue;
        }
        adapter.send_input(block_id, "\r")?;
        for _ in 0..10 {
            nap(500);
            if squash(&read_tab(adapter, block_id, 40)).contains(&renamed) {
                return Ok(true);
            }
        }
        // Leave nothing typed behind for the next attempt or the user.
        adapter.send_input(block_id, "\x15")?;
    }
    Ok(false)
}

/// Deal with the question if the tab is on it: answer it when `continue_there`, else say the tab waits and for what.
pub fn settle_account_question(adapter: &dyn TerminalAdapter, block_id: &str, name: &str, continue_there: bool) -> Result<AccountAnswer> {
    settle_with(adapter, block_id, name, continue_there, &|ms| sleep(Duration::from_millis(ms)))
}

fn settle_with(
    adapter: &dyn TerminalAdapter,
    block_id: &str,
    name: &str,
    continue_there: bool,
    nap: &dyn Fn(u64),
) -> Result<AccountAnswer> {
    if account_question(&read_tab(adapter, block_id, 40)).is_none() {
        return Ok(AccountAnswer::NotAsked);
    }
    if !continue_there {
        log::warn(format!(
            "\"{name}\" is waiting: Claude Code says this conversation belongs to another account than the one the tab is signed in to, and asks whether to exit, change login, or copy it to this account and continue. cctabs leaves that choice to you: answer it in the tab, or copy and continue with  cctabs key \"{name}\" \"Copy to\" -q \"belongs to another account\"  and then  cctabs key \"{name}\" Continue -q \"shares its history\""
        ));
        return Ok(AccountAnswer::Waiting);
    }
    if !answer(adapter, block_id, nap)? {
        log::warn(format!(
            "\"{name}\" is waiting on Claude Code's question about continuing a conversation from another account, and cctabs could not answer it. In the tab, choose \"Copy to <account> and continue\", then \"Continue\" (neither is the highlighted row), then type: /rename {name}"
        ));
        return Ok(AccountAnswer::Waiting);
    }
    if !rename(adapter, block_id, name, nap)? {
        log::warn(format!(
            "The conversation continues in the new account, but could not be given its name back. In the tab, type: /rename {name}  — otherwise `cctabs restore` finds the copy from before the question."
        ));
        return Ok(AccountAnswer::ContinuedUnnamed);
    }
    Ok(AccountAnswer::Continued)
}

#[cfg(test)]
mod tests {
    use std::collections::{HashMap, HashSet};
    use std::sync::Mutex;

    use super::*;

    const RULE: &str = "────────────────────────────────────────";

    /// A tab as Claude Code 2.1.355 draws it: the two questions, then the copied conversation.
    #[derive(Debug, Clone, PartialEq)]
    enum At {
        Belongs(usize),
        Shares(usize),
        Chat,
        Quit,
    }

    struct Tab {
        at: Mutex<At>,
        typed: Mutex<String>,
        log: Mutex<Vec<String>>,
        rows: Vec<&'static str>,
        rename_works: bool,
    }

    fn tab(at: At) -> Tab {
        Tab {
            at: Mutex::new(at),
            typed: Mutex::default(),
            log: Mutex::default(),
            rows: vec!["Exit Claude Code", "Change login", "Copy to me@example.org (Example) and continue"],
            rename_works: true,
        }
    }

    fn menu(rows: &[&str], cursor: usize) -> String {
        rows.iter().enumerate().map(|(i, r)| format!("  {} {r}\n", if i == cursor { "❯" } else { " " })).collect()
    }

    impl Tab {
        fn screen(&self) -> String {
            let history = "❯ Reply with exactly: the word is pineapple\n\n⏺ the word is pineapple\n\n";
            match &*self.at.lock().unwrap() {
                At::Belongs(c) => format!(
                    "{history}{RULE}\n  This session belongs to another account\n\n  Started as    another account\n  Logged in as  me@example.org (Example)\n\n{}\n\n  enter to confirm · esc to exit\n{RULE} api-work ─",
                    menu(&self.rows, *c)
                ),
                At::Shares(c) => format!(
                    "{history}{RULE}\n  Copy this session to me@example.org (Example)?\n\n  Continuing this conversation in a new account shares its history, including the files that Claude read, with that\n  account.\n\n{}\n\n  enter to confirm · esc to cancel\n{RULE} api-work ─",
                    menu(&["Continue", "Go Back"], *c)
                ),
                At::Chat => format!(
                    "{history}∷ Copied to me@example.org. The original stays with the account that started it.\n{}\n{RULE}\n❯ {}\n{RULE}\n  ⏵⏵ auto mode on (shift+tab to cycle)",
                    self.log.lock().unwrap().join("\n"),
                    self.typed.lock().unwrap()
                ),
                At::Quit => format!("{history}me@mac api % "),
            }
        }
    }

    impl TerminalAdapter for Tab {
        fn scrollback(&self, _: &str, _: usize) -> String {
            self.screen()
        }
        fn send_input(&self, _: &str, t: &str) -> Result<serde_json::Value> {
            let mut at = self.at.lock().unwrap();
            let step = |c: usize, n: usize| match t {
                "\x1b[B" => (c + 1).min(n - 1),
                "\x1b[A" => c.saturating_sub(1),
                _ => c,
            };
            let next = match at.clone() {
                At::Belongs(c) if t == "\r" && self.rows[c].starts_with("Copy to") => At::Shares(1),
                At::Belongs(_) if t == "\r" => At::Quit,
                At::Belongs(c) => At::Belongs(step(c, self.rows.len())),
                At::Shares(0) if t == "\r" => At::Chat,
                At::Shares(_) if t == "\r" => At::Belongs(0),
                At::Shares(c) => At::Shares(step(c, 2)),
                other => {
                    let mut typed = self.typed.lock().unwrap();
                    match t {
                        "\r" => {
                            let line = std::mem::take(&mut *typed);
                            if let (Some(n), true) = (line.strip_prefix("/rename "), self.rename_works) {
                                self.log.lock().unwrap().push(format!("  ⎿  Session renamed to: {n}"));
                            }
                        }
                        "\x15" => typed.clear(),
                        _ => typed.push_str(t),
                    }
                    other
                }
            };
            *at = next;
            Ok(serde_json::Value::Null)
        }
        fn get_all_data(&self) -> Result<crate::types::AllData> {
            unimplemented!()
        }
        fn close_socket(&self) {}
        fn blocks_list(&self) -> Result<Vec<crate::types::Block>> {
            unimplemented!()
        }
        fn confirm_scrollback_empty(&self, _: &str, _: u32, _: u64) -> bool {
            unimplemented!()
        }
        fn detect_session_status(&self, _: &str) -> Result<crate::types::SessionStatus> {
            unimplemented!()
        }
        fn delete_block(&self, _: &str) -> Result<()> {
            unimplemented!()
        }
        fn new_tab(&self, _: Option<&str>) -> Result<bool> {
            unimplemented!()
        }
        fn wait_for_new_block(&self, _: &HashSet<String>, _: u64) -> Result<Option<crate::core::adapter::NewBlock>> {
            unimplemented!()
        }
        fn rename_tab(&self, _: &str, _: &str) -> Result<()> {
            unimplemented!()
        }
        fn resolve_tab(&self, _: &str, _: &[String], _: &HashMap<String, String>, _: bool) -> Result<Vec<String>> {
            unimplemented!()
        }
        fn resolve_block(&self, _: &str, _: &[crate::types::Block]) -> Vec<crate::types::Block> {
            unimplemented!()
        }
        fn resolve_workspace(&self, _: &[crate::types::Workspace], _: &str) -> Vec<crate::core::adapter::WorkspaceMatch> {
            unimplemented!()
        }
        fn current_tab_id(&self) -> Result<String> {
            unimplemented!()
        }
        fn current_block_id(&self) -> Result<String> {
            unimplemented!()
        }
        fn current_workspace_id(&self) -> Result<String> {
            unimplemented!()
        }
    }

    fn settle(t: &Tab, go: bool) -> AccountAnswer {
        settle_with(t, "b1", "api-work", go, &|_| {}).unwrap()
    }

    #[test]
    fn copies_continues_and_gives_the_session_its_name_back() {
        let t = tab(At::Belongs(0));
        assert_eq!(settle(&t, true), AccountAnswer::Continued);
        assert_eq!(*t.at.lock().unwrap(), At::Chat);
        assert_eq!(*t.log.lock().unwrap(), vec!["  ⎿  Session renamed to: api-work"]);
    }

    #[test]
    fn leaves_the_question_alone_unless_told_to_continue() {
        let t = tab(At::Belongs(0));
        assert_eq!(settle(&t, false), AccountAnswer::Waiting);
        assert_eq!(*t.at.lock().unwrap(), At::Belongs(0));
    }

    #[test]
    fn presses_nothing_when_there_is_no_copy_row() {
        let mut t = tab(At::Belongs(0));
        t.rows = vec!["Exit Claude Code", "Change login"];
        assert_eq!(settle(&t, true), AccountAnswer::Waiting);
        assert_eq!(*t.at.lock().unwrap(), At::Belongs(0));
    }

    #[test]
    fn a_tall_screen_with_empty_rows_below_reads_the_same() {
        let tall = format!("{}{}", tab(At::Belongs(0)).screen(), "\n".repeat(60));
        assert_eq!(account_question(&tall), Some(AccountQuestion::Belongs { can_copy: true }));
    }

    #[test]
    fn an_extra_row_before_the_copy_row_is_stepped_over_never_chosen() {
        let mut t = tab(At::Belongs(0));
        t.rows.insert(2, "Continue, and don't ask again for me@example.org");
        assert_eq!(settle(&t, true), AccountAnswer::Continued);
    }

    #[test]
    fn a_session_that_is_not_asked_gets_no_keys() {
        let t = tab(At::Chat);
        assert_eq!(settle(&t, true), AccountAnswer::NotAsked);
        assert!(t.log.lock().unwrap().is_empty());
    }

    #[test]
    fn says_so_when_the_name_could_not_be_given_back() {
        let mut t = tab(At::Belongs(0));
        t.rename_works = false;
        assert_eq!(settle(&t, true), AccountAnswer::ContinuedUnnamed);
        assert!(t.typed.lock().unwrap().is_empty());
    }

    #[test]
    fn reads_a_stream_that_keeps_the_answered_question_above() {
        let asked = tab(At::Belongs(0)).screen();
        let moved = format!("{asked}\n    Exit Claude Code\n  ❯ Copy to me@example.org (Example) and continue\n  enter to confirm · esc to exit");
        let (q, region) = question_region(&moved).unwrap();
        assert!(cursor_on_continue(q, &region));
        let second = format!("{moved}\n{}", tab(At::Shares(1)).screen());
        assert_eq!(account_question(&second), Some(AccountQuestion::Shares));
        assert_eq!(account_question(&format!("{second}\n{}", tab(At::Chat).screen())), None);
    }
}
