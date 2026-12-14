//! Port of `src/core/draft-guard.ts`: don't type into someone's unsent draft, and make sure an Enter submitted.
//!
//! The TS functions took `Pick<TerminalAdapter, …>`; here they take the whole adapter and ask
//! [`TerminalAdapter::implements`] where the TS checked `if (!adapter.inputDraft)`. The injected `sleep` is a closure.

use std::time::Duration;

use anyhow::Result;

use crate::core::adapter::{AdapterMethod, TerminalAdapter};
use crate::core::input_draft::{draft_backoff, DraftState};

/// Default time to wait for a draft to clear before giving up, in seconds.
pub const DRAFT_WAIT_SECONDS: u64 = 60;

/// How long a draft must hold still before confirm_draft may look at it.
pub const CONFIRM_SETTLE_MS: u64 = 600;

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum DraftGuardResult {
    /// Clear to type. `state` says what that was decided on. (TS `ok: true`)
    Ok { state: DraftState, waited_ms: u64 },
    /// A draft was still there when the wait ran out. Nothing was typed. (TS `ok: false`)
    GaveUp { text: String, waited_ms: u64 },
}

impl DraftGuardResult {
    pub fn ok(&self) -> bool {
        matches!(self, DraftGuardResult::Ok { .. })
    }
    pub fn waited_ms(&self) -> u64 {
        match self {
            DraftGuardResult::Ok { waited_ms, .. } | DraftGuardResult::GaveUp { waited_ms, .. } => *waited_ms,
        }
    }
}

fn real_sleep(ms: u64) {
    std::thread::sleep(Duration::from_millis(ms));
}

/// Options for [`wait_out_draft`].
#[derive(Default)]
pub struct WaitOutDraftOpts<'a> {
    /// Default `DRAFT_WAIT_SECONDS * 1000`.
    pub total_ms: Option<u64>,
    /// Default: a real sleep.
    pub sleep: Option<&'a mut dyn FnMut(u64)>,
    /// Called once, when the first read finds a draft: `(text, total_ms)`.
    pub on_waiting: Option<&'a mut dyn FnMut(&str, u64)>,
}

fn draft_text(s: &DraftState) -> Option<&str> {
    match s {
        DraftState::Draft { text, .. } => Some(text),
        _ => None,
    }
}

/// Don't type into someone's unsent draft. Waits for the input box to clear, re-reading it on an exponential backoff
/// (1s, 2s, 4s … capped at 16s), and gives up after `total_ms`.
///
/// A box that can't be read (`Unknown`) is NOT waited on: that is an older plugin, a tab never shown, or no Claude
/// input box at all — a shell, or a picker waiting for the digit being sent. Blocking those would break the replies
/// `send` exists for, and the old behaviour is what they had anyway.
pub fn wait_out_draft(adapter: &dyn TerminalAdapter, block_id: &str, opts: WaitOutDraftOpts) -> Result<DraftGuardResult> {
    let total_ms = opts.total_ms.unwrap_or(DRAFT_WAIT_SECONDS * 1000);
    let mut default_sleep = real_sleep;
    let sleep: &mut dyn FnMut(u64) = match opts.sleep {
        Some(s) => s,
        None => &mut default_sleep,
    };
    let mut on_waiting = opts.on_waiting;
    if !adapter.implements(AdapterMethod::InputDraft) {
        return Ok(DraftGuardResult::Ok { state: DraftState::Unknown { why: "backend cannot read the screen".into() }, waited_ms: 0 });
    }
    let input_draft = |id: &str| -> DraftState {
        adapter.input_draft(id).unwrap_or(DraftState::Unknown { why: "backend cannot read the screen".into() })
    };
    let can_confirm = adapter.implements(AdapterMethod::ConfirmDraft);

    // A backend that can't see dimming gets a second look at a draft (see TerminalAdapter::confirm_draft) — once per
    // distinct text, and only when the box holds still, so nobody's typing is touched mid-word.
    let mut confirmed: Option<String> = None;
    let mut read = |sleep: &mut dyn FnMut(u64)| -> Result<DraftState> {
        let s = input_draft(block_id);
        let Some(text) = draft_text(&s).map(str::to_string) else { return Ok(s) };
        if !can_confirm || confirmed.as_deref() == Some(text.as_str()) {
            return Ok(s);
        }
        sleep(CONFIRM_SETTLE_MS);
        let again = input_draft(block_id);
        if draft_text(&again) != Some(text.as_str()) {
            return Ok(again);
        }
        confirmed = Some(text);
        match adapter.confirm_draft(block_id, &again) {
            Some(r) => r,
            None => Ok(again),
        }
    };

    let mut state = read(sleep)?;
    let Some(first) = draft_text(&state).map(str::to_string) else { return Ok(DraftGuardResult::Ok { state, waited_ms: 0 }) };
    if let Some(cb) = on_waiting.as_mut() {
        cb(&first, total_ms);
    }

    let mut waited = 0;
    for step in draft_backoff(total_ms, 1000, 16_000) {
        sleep(step);
        waited += step;
        state = read(sleep)?;
        if draft_text(&state).is_none() {
            return Ok(DraftGuardResult::Ok { state, waited_ms: waited });
        }
    }
    Ok(DraftGuardResult::GaveUp { text: draft_text(&state).unwrap_or_default().to_string(), waited_ms: waited })
}

/// JS `String.length`: UTF-16 units.
fn len16(s: &str) -> usize {
    s.encode_utf16().count()
}

/// One-line preview of a draft for a message (TS default `max = 60`).
pub fn draft_preview(text: &str, max: usize) -> String {
    static RE: std::sync::OnceLock<regex::Regex> = std::sync::OnceLock::new();
    let re = RE.get_or_init(|| regex::Regex::new(r"\s*\n\s*").unwrap());
    let one = re.replace_all(text, " ↵ ").into_owned();
    let shown = if len16(&one) > max {
        let units: Vec<u16> = one.encode_utf16().take(max).collect();
        format!("{}…", String::from_utf16_lossy(&units))
    } else {
        one
    };
    serde_json::to_string(&shown).unwrap_or_default()
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SubmitResult {
    /// The box emptied after Enter (`checked`), or could not be read to tell.
    Submitted { checked: bool, enters: u32 },
    /// Every Enter left the text sitting in the box.
    NotSubmitted { text: String, enters: u32 },
}

/// Options for [`submit_and_confirm`]; TS defaults `enters = 4`, `polls = 4`, `poll_ms = 400`.
#[derive(Default)]
pub struct SubmitOpts<'a> {
    pub sleep: Option<&'a mut dyn FnMut(u64)>,
    pub enters: Option<u32>,
    pub polls: Option<u32>,
    pub poll_ms: Option<u64>,
}

/// Press Enter, and check that it SUBMITTED: that the input box emptied.
///
/// `send` used to press Enter once and report ✔ on the strength of the text having landed. An Enter can be swallowed
/// — mmm-dev's message to clerk-dev (2026-10-17, ~800 bytes, sent 6s after clerk-dev ended a turn) printed `✔ Sent`
/// and then sat unsubmitted in clerk-dev's box for hours, where every later send read it as someone's draft and
/// refused. A submit empties the box whether the tab is idle or busy (a busy Claude queues the message), so text still
/// in the box after Enter means the Enter did not take: press it again, a few times, then report failure rather than
/// success.
///
/// Re-pressing is safe: once the box is empty an Enter does nothing. A box that can't be read (`Unknown`, or no
/// screen) is taken as submitted, but reported as unchecked.
pub fn submit_and_confirm(adapter: &dyn TerminalAdapter, block_id: &str, opts: SubmitOpts) -> Result<SubmitResult> {
    let mut default_sleep = real_sleep;
    let sleep: &mut dyn FnMut(u64) = match opts.sleep {
        Some(s) => s,
        None => &mut default_sleep,
    };
    let max_enters = opts.enters.unwrap_or(4);
    let polls = opts.polls.unwrap_or(4);
    let poll_ms = opts.poll_ms.unwrap_or(400);

    let mut text = String::new();
    for enters in 1..=max_enters {
        adapter.send_input(block_id, "\r")?;
        if !adapter.implements(AdapterMethod::InputDraft) {
            return Ok(SubmitResult::Submitted { checked: false, enters });
        }
        for _ in 0..polls {
            sleep(poll_ms);
            match adapter.input_draft(block_id) {
                Some(DraftState::Empty { .. }) => return Ok(SubmitResult::Submitted { checked: true, enters }),
                Some(DraftState::Draft { text: t, .. }) => text = t,
                Some(DraftState::Unknown { .. }) | None => return Ok(SubmitResult::Submitted { checked: false, enters }),
            }
        }
    }
    Ok(SubmitResult::NotSubmitted { text, enters: max_enters })
}

/// Take back text this send typed and could not submit, so it does not sit in the box looking like someone's draft —
/// which blocks every later send to the tab. Only for a box that was EMPTY before the send typed: then everything in
/// it is ours. Returns whether the box is empty again.
pub fn clear_own_text(adapter: &dyn TerminalAdapter, block_id: &str, sleep: Option<&mut dyn FnMut(u64)>) -> Result<bool> {
    let mut default_sleep = real_sleep;
    let sleep: &mut dyn FnMut(u64) = match sleep {
        Some(s) => s,
        None => &mut default_sleep,
    };
    if !adapter.implements(AdapterMethod::InputDraft) {
        return Ok(false);
    }
    // Ctrl-U clears to the start of the line; a multi-line draft takes several.
    for _ in 0..6 {
        adapter.send_input(block_id, "\x15")?;
        sleep(250);
        let mut state = match adapter.input_draft(block_id) {
            Some(s) => s,
            None => return Ok(false),
        };
        // An emptied box can show Claude's suggestion again (see confirm_draft).
        if matches!(state, DraftState::Draft { .. }) {
            if let Some(r) = adapter.confirm_draft(block_id, &state) {
                state = r?;
            }
        }
        if matches!(state, DraftState::Empty { .. }) {
            return Ok(true);
        }
    }
    Ok(false)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::core::adapter::required_stubs;
    use std::sync::Mutex;

    fn draft(t: &str) -> DraftState {
        DraftState::Draft { text: t.into(), suggestion: None }
    }
    fn empty() -> DraftState {
        DraftState::Empty { suggestion: None }
    }
    fn unknown(w: &str) -> DraftState {
        DraftState::Unknown { why: w.into() }
    }

    /// A fake tab: a scripted input box, recording what was typed. `states: None` is a backend that can't read
    /// screens; `confirm` stands in for confirmDraft.
    struct Tab {
        states: Option<Vec<DraftState>>,
        i: Mutex<usize>,
        sent: Mutex<Vec<String>>,
        confirm: Option<Box<dyn Fn(&DraftState) -> DraftState + Send + Sync>>,
        asked: Mutex<usize>,
    }
    impl TerminalAdapter for Tab {
        fn implements(&self, m: AdapterMethod) -> bool {
            match m {
                AdapterMethod::InputDraft => self.states.is_some(),
                AdapterMethod::ConfirmDraft => self.confirm.is_some(),
                _ => false,
            }
        }
        fn input_draft(&self, _: &str) -> Option<DraftState> {
            let states = self.states.as_ref()?;
            let mut i = self.i.lock().unwrap();
            let s = states[(*i).min(states.len() - 1)].clone();
            *i += 1;
            Some(s)
        }
        fn confirm_draft(&self, _: &str, d: &DraftState) -> Option<Result<DraftState>> {
            let f = self.confirm.as_ref()?;
            *self.asked.lock().unwrap() += 1;
            Some(Ok(f(d)))
        }
        fn send_input(&self, _: &str, t: &str) -> Result<serde_json::Value> {
            self.sent.lock().unwrap().push(t.to_string());
            Ok(serde_json::Value::Null)
        }
        fn blocks_list(&self) -> Result<Vec<crate::types::Block>> {
            unimplemented!()
        }
        required_stubs!();
    }
    fn tab(states: Vec<DraftState>) -> Tab {
        Tab { states: Some(states), i: Mutex::new(0), sent: Mutex::new(vec![]), confirm: None, asked: Mutex::new(0) }
    }
    fn blind() -> Tab {
        Tab { states: None, ..tab(vec![]) }
    }
    fn sent(t: &Tab) -> Vec<String> {
        t.sent.lock().unwrap().clone()
    }

    fn wait(a: &Tab, total_ms: Option<u64>) -> DraftGuardResult {
        let mut no_sleep = |_: u64| {};
        wait_out_draft(a, "b", WaitOutDraftOpts { total_ms, sleep: Some(&mut no_sleep), on_waiting: None }).unwrap()
    }

    // waitOutDraft
    #[test]
    fn asks_confirm_draft_once_about_a_still_draft_and_takes_its_word_that_it_was_a_suggestion() {
        let a = Tab {
            confirm: Some(Box::new(|d| DraftState::Empty { suggestion: draft_text(d).map(String::from) })),
            ..tab(vec![draft("Reply with exactly RW-4")])
        };
        let r = wait(&a, None);
        assert_eq!(r, DraftGuardResult::Ok { state: DraftState::Empty { suggestion: Some("Reply with exactly RW-4".into()) }, waited_ms: 0 });
        assert_eq!(*a.asked.lock().unwrap(), 1);
    }

    #[test]
    fn does_not_ask_confirm_draft_while_the_box_is_changing_nor_twice_about_the_same_text() {
        let a = Tab {
            confirm: Some(Box::new(|d| d.clone())),
            ..tab(vec![
                draft("hel"), draft("hello"), // typing: no probe
                draft("hello"), draft("hello"), // still: probe once
            ])
        };
        let r = wait(&a, Some(5000));
        assert!(matches!(r, DraftGuardResult::GaveUp { ref text, .. } if text == "hello"));
        assert_eq!(*a.asked.lock().unwrap(), 1);
    }

    #[test]
    fn goes_straight_through_an_empty_box() {
        let r = wait(&tab(vec![empty()]), None);
        assert!(r.ok());
        assert_eq!(r.waited_ms(), 0);
    }

    #[test]
    fn treats_a_box_holding_only_a_prompt_suggestion_as_empty_no_wait_no_draft_warning() {
        let mut warned = false;
        let mut no_sleep = |_: u64| {};
        let mut on_waiting = |_: &str, _: u64| warned = true;
        let r = wait_out_draft(
            &tab(vec![DraftState::Empty { suggestion: Some("ok run the tests".into()) }]),
            "b",
            WaitOutDraftOpts { total_ms: None, sleep: Some(&mut no_sleep), on_waiting: Some(&mut on_waiting) },
        )
        .unwrap();
        assert!(matches!(r, DraftGuardResult::Ok { state: DraftState::Empty { .. }, waited_ms: 0 }));
        assert!(!warned);
    }

    #[test]
    fn does_not_wait_on_an_unreadable_box_that_is_no_evidence_of_a_draft() {
        let r = wait(&tab(vec![unknown("old plugin")]), None);
        assert!(r.ok());
        assert_eq!(r.waited_ms(), 0);
    }

    #[test]
    fn waits_for_a_draft_to_be_sent_on_a_backoff() {
        let mut slept: Vec<u64> = vec![];
        let mut waiting: Vec<String> = vec![];
        let mut sleep = |ms: u64| slept.push(ms);
        let mut on_waiting = |t: &str, _: u64| waiting.push(t.to_string());
        let r = wait_out_draft(
            &tab(vec![draft("hi"), draft("hi there"), empty()]),
            "b",
            WaitOutDraftOpts { total_ms: None, sleep: Some(&mut sleep), on_waiting: Some(&mut on_waiting) },
        )
        .unwrap();
        assert!(r.ok());
        assert_eq!(r.waited_ms(), 3000);
        assert_eq!(slept, vec![1000, 2000]);
        assert_eq!(waiting, vec!["hi".to_string()]); // announced once, not per poll
    }

    #[test]
    fn gives_up_when_the_draft_outlasts_the_wait_and_says_what_it_was() {
        let r = wait(&tab(vec![draft("still typing")]), Some(7000));
        assert_eq!(r, DraftGuardResult::GaveUp { text: "still typing".into(), waited_ms: 7000 });
    }

    #[test]
    fn refuses_at_once_with_a_zero_wait() {
        let r = wait(&tab(vec![draft("x")]), Some(0));
        assert_eq!(r, DraftGuardResult::GaveUp { text: "x".into(), waited_ms: 0 });
    }

    #[test]
    fn goes_through_on_a_backend_that_cannot_read_screens() {
        assert!(wait(&blind(), None).ok());
    }

    // draftPreview
    #[test]
    fn keeps_a_draft_on_one_line_and_short() {
        assert_eq!(draft_preview("a\nb", 60), "\"a ↵ b\"");
        assert!(draft_preview(&"x".repeat(70), 60).chars().count() < 70);
    }

    fn submit(t: &Tab, enters: Option<u32>, polls: Option<u32>) -> SubmitResult {
        let mut no_sleep = |_: u64| {};
        submit_and_confirm(t, "b", SubmitOpts { sleep: Some(&mut no_sleep), enters, polls, poll_ms: None }).unwrap()
    }

    // submitAndConfirm
    #[test]
    fn one_enter_that_empties_the_box_is_a_checked_submit() {
        let t = tab(vec![empty()]);
        assert_eq!(submit(&t, None, None), SubmitResult::Submitted { checked: true, enters: 1 });
        assert_eq!(sent(&t), vec!["\r"]);
    }

    // THE BUG: mmm-dev → clerk-dev, 2026-10-17. Text landed, the Enter was swallowed, and send printed ✔. Now a box
    // still holding the text after Enter gets another Enter.
    #[test]
    fn presses_enter_again_when_the_first_one_was_swallowed() {
        let msg = draft("From mmm-dev: go ahead");
        let t = tab(vec![msg.clone(), msg.clone(), msg.clone(), msg, empty()]);
        assert_eq!(submit(&t, None, Some(4)), SubmitResult::Submitted { checked: true, enters: 2 });
        assert_eq!(sent(&t), vec!["\r", "\r"]);
    }

    #[test]
    fn reports_failure_not_success_when_no_enter_takes() {
        let t = tab(vec![draft("stuck")]);
        assert_eq!(submit(&t, Some(3), None), SubmitResult::NotSubmitted { text: "stuck".into(), enters: 3 });
        assert_eq!(sent(&t), vec!["\r", "\r", "\r"]);
    }

    #[test]
    fn an_unreadable_box_is_a_submit_it_cannot_check_not_a_failure() {
        assert_eq!(submit(&tab(vec![unknown("picker")]), None, None), SubmitResult::Submitted { checked: false, enters: 1 });
        let b = blind();
        assert_eq!(submit(&b, None, None), SubmitResult::Submitted { checked: false, enters: 1 });
        assert_eq!(sent(&b), vec!["\r"]);
    }

    // clearOwnText
    #[test]
    fn clears_until_the_box_is_empty() {
        let t = tab(vec![draft("line 2"), empty()]);
        let mut no_sleep = |_: u64| {};
        assert!(clear_own_text(&t, "b", Some(&mut no_sleep)).unwrap());
        assert_eq!(sent(&t), vec!["\x15", "\x15"]);
    }

    #[test]
    fn says_so_when_it_cannot() {
        let mut no_sleep = |_: u64| {};
        assert!(!clear_own_text(&tab(vec![draft("x")]), "b", Some(&mut no_sleep)).unwrap());
        assert!(!clear_own_text(&blind(), "b", Some(&mut no_sleep)).unwrap());
    }
}
