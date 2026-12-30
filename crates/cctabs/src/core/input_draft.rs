//! Port of `src/core/input-draft.ts`: what is in a Claude Code tab's input box right now. Pure.
//!
//! `send` types at the END of whatever is in the box and then presses Enter, so a half-written message of the
//! user's — or an unfinished prompt — was sent with the cctabs text glued on. And a retry clears the line with
//! Ctrl-U, which wipes the user's draft outright. So before typing, `send` asks this.
//!
//! It reads the tab's SCREEN (the plugin's `screen` capability), never the output stream: Claude redraws its input
//! line by diffs, so in the stream a typed draft arrives with its spaces gone and a backspace leaves no trace at all —
//! a deleted draft and a live one look the same. On the grid the box is plain (measured on Claude Code 2.1.300
//! through a headless xterm 5.4.0, the version Tabby ships):
//!
//! ```text
//!   ──────────────────────────────   rule (the top one may carry the session name)
//!   ❯ half written thought           the draft, bright
//!     second line                    a multi-line draft continues…
//!   ──────────────────────────────   …until the closing rule
//! ```
//!
//! An empty box shows `❯` alone or followed by a DIM placeholder (`Try "refactor <filepath>"`), which is why dim text
//! is ignored.
//!
//! That placeholder is also where Claude Code puts its PROMPT SUGGESTION: the guess at your next message that Tab
//! accepts (`❯ ok run the tests`). It is the same placeholder, so it is just as dim, and it is drawn only while the box
//! is empty: the input passes `placeholder: suggestion ?? hint`, and the placeholder shows only when
//! `value.length === 0` (read from Claude Code 2.1.312's bundle; a real 2.1.312 screen confirms that typing `hello`
//! over the placeholder leaves `❯ hello` and nothing dim). So a suggestion is never a draft, and typing over one
//! replaces it. It is still reported, as `suggestion`, because the escape-stripped scrollback prints it as plain text
//! and it reads exactly like something a person typed and never sent.
//!
//! A row's `dim` ranges count UTF-16 units, as the plugin (JavaScript) reports them.

use regex::Regex;
use serde::{Deserialize, Serialize};
use std::sync::OnceLock;

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ScreenRow {
    pub text: String,
    /// [start, end) ranges of dim text in `text`, in UTF-16 units.
    #[serde(default)]
    pub dim: Vec<(usize, usize)>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "state", rename_all = "lowercase")]
pub enum DraftState {
    /// The input box is on screen and holds nothing but its placeholder. `suggestion` is a prompt suggestion shown
    /// there: dim ghost text, not typed.
    Empty {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        suggestion: Option<String>,
    },
    /// Something is typed or pasted in the box. `suggestion` is a dim completion drawn after it, which is not part of
    /// what Enter would send.
    Draft {
        text: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        suggestion: Option<String>,
    },
    /// The box couldn't be read: no Claude input box on screen (a shell, a picker, a dialog), or no screen at all.
    /// Not evidence of a draft.
    Unknown { why: String },
}

impl DraftState {
    /// `state` as the TS spelled it: `empty`, `draft`, `unknown`.
    pub fn state(&self) -> &'static str {
        match self {
            DraftState::Empty { .. } => "empty",
            DraftState::Draft { .. } => "draft",
            DraftState::Unknown { .. } => "unknown",
        }
    }
    pub fn suggestion(&self) -> Option<&str> {
        match self {
            DraftState::Empty { suggestion } | DraftState::Draft { suggestion, .. } => suggestion.as_deref(),
            DraftState::Unknown { .. } => None,
        }
    }
}

fn unknown(why: &str) -> DraftState {
    DraftState::Unknown { why: why.to_string() }
}

fn rule() -> &'static Regex {
    static R: OnceLock<Regex> = OnceLock::new();
    R.get_or_init(|| Regex::new(r"^\s*─{3,}.*─\s*$").unwrap())
}

/// `❯ 1. Yes, I trust this folder` — a picker's selection marker, not the box.
fn picker() -> &'static Regex {
    static R: OnceLock<Regex> = OnceLock::new();
    R.get_or_init(|| Regex::new(r"^\s*❯\s*[0-9]+\.\s").unwrap())
}

/// JS `text.slice(s, e)` in UTF-16 units.
fn slice16(units: &[u16], s: usize, e: usize) -> String {
    let e = e.min(units.len());
    let s = s.min(e);
    String::from_utf16_lossy(&units[s..e])
}

fn sorted_dim(row: &ScreenRow) -> Vec<(usize, usize)> {
    let mut d = row.dim.clone();
    d.sort_by_key(|r| r.0);
    d
}

/// `text`'s dim ranges, joined. Claude can draw the spaces between dim words as cursor moves, which leaves them out of
/// the ranges, so a gap that holds only spaces is kept.
fn dim_text(row: &ScreenRow) -> String {
    let u: Vec<u16> = row.text.encode_utf16().collect();
    let mut out = String::new();
    let mut at = None;
    for (s, e) in sorted_dim(row) {
        if let Some(at) = at.filter(|&at| at < s) {
            let gap = slice16(&u, at, s);
            if gap.trim().is_empty() {
                out.push_str(&gap);
            }
        }
        out.push_str(&slice16(&u, s, e));
        at = Some(e);
    }
    out
}

/// `text` with its dim ranges removed.
fn bright_text(row: &ScreenRow) -> String {
    let u: Vec<u16> = row.text.encode_utf16().collect();
    let mut out = String::new();
    let mut at = 0;
    for (s, e) in sorted_dim(row) {
        if s > at {
            out.push_str(&slice16(&u, at, s));
        }
        at = at.max(e);
    }
    out.push_str(&slice16(&u, at, u.len()));
    out
}

/// The dim text in the box, as a suggestion — or `None` when there is none, or it is Claude's stock hint
/// (`Try "refactor <filepath>"`), which nobody would mistake for a message. Codex's equivalent is
/// `Ask Codex to do anything`.
fn suggestion_in(dim: &str) -> Option<String> {
    let t = dim.split_whitespace().collect::<Vec<_>>().join(" ");
    let hint = t.len() >= 6 && t.starts_with("Try \"") && t.ends_with('"');
    if t.is_empty() || hint || t == "Ask Codex to do anything" {
        return None;
    }
    Some(t)
}

fn strip_prefix_re<'a>(s: &'a str, glyph: char) -> &'a str {
    // `^\s*❯` / `^\s*›`
    let t = s.trim_start();
    t.strip_prefix(glyph).unwrap_or(s)
}

fn with(text: String, suggestion: Option<String>) -> DraftState {
    if text.is_empty() {
        DraftState::Empty { suggestion }
    } else {
        DraftState::Draft { text, suggestion }
    }
}

pub fn read_input_draft(rows: &[ScreenRow]) -> DraftState {
    // The LAST prompt row that sits directly under a rule: earlier ones are scrolled-up history, and a `❯` without a
    // rule above it is something else.
    let at = (1..rows.len()).rev().find(|&i| rows[i].text.trim_start().starts_with('❯') && rule().is_match(&rows[i - 1].text));
    let Some(at) = at else { return read_codex_draft(rows) };
    if picker().is_match(&rows[at].text) {
        return unknown("a picker is open, not the input box");
    }

    let mut lines: Vec<String> = Vec::new();
    let mut closed = false;
    for (i, row) in rows.iter().enumerate().skip(at) {
        if i > at && rule().is_match(&row.text) {
            closed = true;
            break;
        }
        lines.push(bright_text(row));
    }
    if !closed {
        return unknown("the input box runs off the screen");
    }

    lines[0] = strip_prefix_re(&lines[0], '❯').to_string();
    let text = lines.iter().map(|l| l.trim()).filter(|l| !l.is_empty()).collect::<Vec<_>>().join("\n");
    let suggestion = suggestion_in(&rows[at..at + lines.len()].iter().map(dim_text).collect::<Vec<_>>().join(" "));
    with(text, suggestion)
}

/// Backoff schedule for waiting out a draft: 1s, 2s, 4s … capped at `max_step_ms`, cut so the total never exceeds
/// `total_ms`. Pure, so the schedule is testable. The TS defaults were `first_ms = 1000`, `max_step_ms = 16000`.
pub fn draft_backoff(total_ms: u64, first_ms: u64, max_step_ms: u64) -> Vec<u64> {
    let mut steps = Vec::new();
    let mut spent = 0;
    let mut step = first_ms;
    while spent < total_ms {
        let s = step.min(total_ms - spent);
        steps.push(s);
        spent += s;
        step = (step * 2).min(max_step_ms);
    }
    steps
}

/// Codex's input box (`cctabs new … --engine codex`). Codex always draws its input as the LAST `›` row on screen;
/// submitted prompts sit above it. Its placeholder (`Ask Codex to do anything`) is dim, like Claude's.
///
/// Not anchored on the `? for shortcuts` footer: Codex hides that line while something is typed in the box — exactly
/// when a draft is there (measured 2026-10-15; the first version keyed on it and let `send` type into a draft). Only
/// taken on a screen that is recognisably Codex, so a shell prompt drawn with `›` is not read as one.
fn read_codex_draft(rows: &[ScreenRow]) -> DraftState {
    static CODEX: OnceLock<Regex> = OnceLock::new();
    let codex = CODEX.get_or_init(|| Regex::new(r"OpenAI Codex|Ask Codex to do anything|Worked for [0-9]|• Working \(|for shortcuts").unwrap());
    let all = rows.iter().map(|r| r.text.as_str()).collect::<Vec<_>>().join("\n");
    if !codex.is_match(&all) {
        return unknown("no Claude or Codex input box on screen");
    }
    for row in rows.iter().rev() {
        if !row.text.trim_start().starts_with('›') {
            continue;
        }
        let text = strip_prefix_re(&bright_text(row), '›').trim().to_string();
        return with(text, suggestion_in(&dim_text(row)));
    }
    unknown("no Codex input row on screen")
}

fn squash(s: &str) -> String {
    s.chars().filter(|c| !c.is_whitespace()).collect()
}

/// Mark the prompt suggestion in scrollback text. Pure.
///
/// Scrollback is the PTY stream with its escapes stripped, so a suggestion arrives there as plain text after `❯`,
/// indistinguishable from a typed draft — a driver reading it held back sends for hours on what was Claude's own
/// ghost text. Given what the screen says is in the box, the last prompt line that spells it out becomes
/// `❯ ⟨suggestion: …⟩` (typed text, if any, stays bare in front). Compared with whitespace removed, because the stream
/// loses spaces that Claude draws as cursor moves; a line cut short still matches. When no line matches, a note is
/// appended instead, so the reader still hears that the box holds no draft.
pub fn mark_suggestion(scrollback: &str, state: &DraftState) -> String {
    let (typed, suggestion) = match state {
        DraftState::Empty { suggestion: Some(s) } => ("", s.as_str()),
        DraftState::Draft { text, suggestion: Some(s) } => (text.as_str(), s.as_str()),
        _ => return scrollback.to_string(),
    };
    let marked = format!("{typed}⟨suggestion: {suggestion}⟩");
    let whole = squash(&format!("{typed}{suggestion}"));
    let typed_len = squash(typed).chars().count();
    // JS `.` stops at \r as well as \n.
    static LINE: OnceLock<Regex> = OnceLock::new();
    let line_re = LINE.get_or_init(|| Regex::new(r"^(\s*❯\s?)([^\r\n\u{2028}\u{2029}]*)$").unwrap());
    let mut lines: Vec<String> = scrollback.split('\n').map(String::from).collect();
    for i in (0..lines.len()).rev() {
        let Some(m) = line_re.captures(&lines[i]) else { continue };
        let sq = squash(&m[2]);
        let rest = sq.strip_suffix('…').unwrap_or(&sq);
        if !rest.is_empty() && whole.starts_with(rest) && rest.chars().count() > typed_len {
            lines[i] = format!("{}{marked}", &m[1]);
            return lines.join("\n");
        }
    }
    let note = if !typed.is_empty() {
        format!("⟨input box: \"{typed}\" is typed; the dim \"{suggestion}\" after it is Claude's suggestion, not typed⟩")
    } else {
        format!("⟨input box: empty — the dim \"{suggestion}\" in it is Claude's prompt suggestion, not a draft⟩")
    };
    let body = scrollback.trim_end_matches('\n');
    let end = &scrollback[body.len()..];
    format!("{body}\n{note}{end}")
}

#[cfg(test)]
mod tests {
    use super::*;

    // Shapes taken from real Claude Code 2.1.300 screens rendered through a headless xterm 5.4.0 (Tabby's): `{…}`
    // marks dim text in the helper below.
    fn rule_line() -> String {
        "─".repeat(100)
    }
    fn row(spec: &str) -> ScreenRow {
        let mut text = String::new();
        let mut dim = Vec::new();
        let mut rest = spec;
        while let Some(open) = rest.find('{') {
            let Some(close) = rest[open..].find('}') else { break };
            text.push_str(&rest[..open]);
            let inner = &rest[open + 1..open + close];
            let start = text.encode_utf16().count();
            dim.push((start, start + inner.encode_utf16().count()));
            text.push_str(inner);
            rest = &rest[open + close + 1..];
        }
        text.push_str(rest);
        ScreenRow { text, dim }
    }
    fn screen(specs: &[&str]) -> Vec<ScreenRow> {
        specs.iter().map(|s| row(s)).collect()
    }
    const FOOTER: [&str; 2] = ["  [augmentedmind] /repo | Opus 5.5 (1M context)", "  ⏵⏵ auto mode on (shift+tab to cycle)"];
    fn empty() -> DraftState {
        DraftState::Empty { suggestion: None }
    }
    fn draft(t: &str) -> DraftState {
        DraftState::Draft { text: t.into(), suggestion: None }
    }

    #[test]
    fn reads_an_empty_box_with_its_dim_placeholder_as_empty() {
        let r = rule_line();
        let s = screen(&[" ▐▛███▛█   Claude Code", &r, "❯ {Try \"refactor <filepath>\"}", &r, FOOTER[0], FOOTER[1]]);
        assert_eq!(read_input_draft(&s), empty());
    }

    #[test]
    fn a_suggestion_keeps_the_spaces_between_its_dim_words() {
        let r = rule_line();
        let suggested = |s: &str| DraftState::Empty { suggestion: Some(s.into()) };
        assert_eq!(read_input_draft(&screen(&[&r, "❯ {ok} {run} {the tests}", &r])), suggested("ok run the tests"));
        // The stock hint drawn that way is still the stock hint.
        assert_eq!(read_input_draft(&screen(&[&r, "❯ {Try} {\"refactor} {<filepath>\"}", &r])), empty());
        let typed = DraftState::Draft { text: "ok".into(), suggestion: Some("run the tests".into()) };
        assert_eq!(read_input_draft(&screen(&[&r, "❯ ok {run} {the} {tests}", &r])), typed);
    }

    #[test]
    fn reads_a_bare_prompt_as_empty() {
        let r = rule_line();
        assert_eq!(read_input_draft(&screen(&[&r, "❯ ", &r])), empty());
    }

    #[test]
    fn finds_a_typed_draft() {
        let r = rule_line();
        let s = screen(&[&r, "❯ half written thought about bananas", &r, FOOTER[0], FOOTER[1]]);
        assert_eq!(read_input_draft(&s), draft("half written thought about bananas"));
    }

    #[test]
    fn reads_a_multi_line_draft_down_to_the_closing_rule() {
        let r = rule_line();
        assert_eq!(read_input_draft(&screen(&[&r, "❯ line one", "  line two", &r])), draft("line one\nline two"));
    }

    #[test]
    fn counts_a_collapsed_paste_as_a_draft() {
        let r = rule_line();
        assert_eq!(read_input_draft(&screen(&[&r, "❯ [Pasted text #1 +11 lines]", &r])).state(), "draft");
    }

    #[test]
    fn takes_the_live_box_not_a_submitted_message_higher_up() {
        // Mid-turn: the submitted prompt still shows `❯` but has no rule above it.
        let r = rule_line();
        let s = screen(&["❯ run the bash command sleep 20", "⏺ Bash(sleep 20)", &r, "❯ typed while busy", &r]);
        assert_eq!(read_input_draft(&s), draft("typed while busy"));
        let idle = screen(&["❯ run the bash command sleep 20", "⏺ Bash(sleep 20)", &r, "❯ {Try \"fix lint errors\"}", &r]);
        assert_eq!(read_input_draft(&idle), empty());
    }

    #[test]
    fn accepts_a_top_rule_that_carries_the_session_name() {
        let top = format!("{} my-tab ─", "─".repeat(80));
        assert_eq!(read_input_draft(&screen(&[&top, "❯ draft", &rule_line()])).state(), "draft");
    }

    #[test]
    fn is_unknown_for_a_picker_so_a_digit_can_still_be_sent_to_it() {
        // /model: `❯` marks the selected option and there is no input box.
        let r = rule_line();
        let s = screen(&["❯ /model", &r, "  Select model", "    1.  Default (recommended)", "  ❯ 2.  Opus 5.5 ✔", "  Enter to set as default · Esc to cancel"]);
        assert_eq!(read_input_draft(&s).state(), "unknown");
        // And a picker drawn straight under a rule is still not a draft.
        assert_eq!(read_input_draft(&screen(&[&r, "❯ 1. Yes, I trust this folder", "  2. No, exit", &r])).state(), "unknown");
    }

    #[test]
    fn is_unknown_for_a_shell_or_a_box_cut_off_at_the_bottom() {
        assert_eq!(read_input_draft(&screen(&["me@mbp ~ %"])).state(), "unknown");
        assert_eq!(read_input_draft(&screen(&[&rule_line(), "❯ cut off"])).state(), "unknown");
        assert_eq!(read_input_draft(&[]).state(), "unknown");
    }

    #[test]
    fn backoff_doubles_from_1s_caps_at_16s_and_never_exceeds_the_total() {
        assert_eq!(draft_backoff(60_000, 1000, 16000), vec![1000, 2000, 4000, 8000, 16000, 16000, 13000]);
    }
    #[test]
    fn backoff_is_empty_for_a_zero_wait() {
        assert_eq!(draft_backoff(0, 1000, 16000), Vec::<u64>::new());
    }

    const FOOT: &str = "  ← for agents · ? for shortcuts";

    #[test]
    fn codex_reads_an_empty_box_as_empty() {
        let s = screen(&["› {reply with just: ready}", "• ready", "› {Ask Codex to do anything}", "  GPT default · /tmp", FOOT]);
        assert_eq!(read_input_draft(&s), empty());
    }
    #[test]
    fn codex_finds_a_draft_not_the_submitted_prompt_above_it() {
        let s = screen(&["› {reply with just: ready}", "• ready", "› half a thought", "  GPT default · /tmp", FOOT]);
        assert_eq!(read_input_draft(&s), draft("half a thought"));
    }
    #[test]
    fn codex_finds_the_draft_though_codex_hides_its_footer_while_you_type() {
        // Real screen, Codex 0.162.1: the "? for shortcuts" line goes blank.
        let s = screen(&[
            "{› }reply with just: ok",
            "{• }ok",
            "{  Worked for 2s • 20:12}",
            "› half written thought",
            "",
            "  GPT-6.1-Sol default · /tmp/x",
            "                    ",
        ]);
        assert_eq!(read_input_draft(&s), draft("half written thought"));
    }
    #[test]
    fn codex_does_not_read_a_shell_prompt_drawn_with_chevron_as_a_codex_box() {
        assert_eq!(read_input_draft(&screen(&["me › ls", "a b c", "me › "])).state(), "unknown");
    }

    // Claude Code's prompt suggestion — the guess at your next message that Tab accepts — is drawn as the input's
    // placeholder: dim, and only while the box is empty (Claude Code 2.1.312). Typing over it replaces it.
    #[test]
    fn prompt_line_typed_text_a_draft_no_suggestion() {
        let r = rule_line();
        assert_eq!(read_input_draft(&screen(&[&r, "❯ fix the flaky test", &r, FOOTER[0], FOOTER[1]])), draft("fix the flaky test"));
    }
    #[test]
    fn prompt_line_a_suggestion_only_empty_with_the_suggestion_reported_apart() {
        let r = rule_line();
        assert_eq!(
            read_input_draft(&screen(&[&r, "❯ {ok run the tests}", &r, FOOTER[0], FOOTER[1]])),
            DraftState::Empty { suggestion: Some("ok run the tests".into()) }
        );
    }
    #[test]
    fn prompt_line_typed_text_followed_by_a_dim_completion_on_one_line() {
        let r = rule_line();
        assert_eq!(
            read_input_draft(&screen(&[&r, "❯ /rev{iew}", &r])),
            DraftState::Draft { text: "/rev".into(), suggestion: Some("iew".into()) }
        );
    }
    #[test]
    fn prompt_line_an_empty_line_and_the_stock_hint_is_not_a_suggestion() {
        let r = rule_line();
        assert_eq!(read_input_draft(&screen(&[&r, "❯ ", &r])), empty());
        assert_eq!(read_input_draft(&screen(&[&r, "❯ {Try \"write a test for <filepath>\"}", &r])), empty());
    }
    #[test]
    fn prompt_line_an_open_menu_still_unknown() {
        let r = rule_line();
        let s = screen(&["❯ /model", &r, "  Select model", "  ❯ 2.  Opus 5.5 ✔", "  Enter to set as default · Esc to cancel"]);
        assert_eq!(read_input_draft(&s).state(), "unknown");
    }
    #[test]
    fn prompt_line_typing_over_the_placeholder_replaces_it() {
        let r = rule_line();
        assert_eq!(read_input_draft(&screen(&[&r, "❯ hello", &r])), draft("hello"));
    }
    #[test]
    fn prompt_line_reads_a_codex_suggestion_the_same_way() {
        let s = screen(&["• ready", "› {summarize the diff}", "  GPT default · /tmp", "  ? for shortcuts"]);
        assert_eq!(read_input_draft(&s), DraftState::Empty { suggestion: Some("summarize the diff".into()) });
    }

    fn sb() -> String {
        ["⏺ Done. The report is ready.", "", "────", "❯ ok run the tests", "────", "  ⏵⏵ auto mode on"].join("\n")
    }
    fn sug(s: &str) -> DraftState {
        DraftState::Empty { suggestion: Some(s.into()) }
    }

    #[test]
    fn mark_wraps_a_suggestion_only_prompt_line() {
        let out = mark_suggestion(&sb(), &sug("ok run the tests"));
        assert!(out.contains("❯ ⟨suggestion: ok run the tests⟩"));
        assert!(!out.contains("❯ ok start"));
    }
    #[test]
    fn mark_matches_the_stream_with_its_spaces_lost_and_a_line_cut_short() {
        assert_eq!(mark_suggestion("────\n❯ okrunthe\n────", &sug("ok run the tests")), "────\n❯ ⟨suggestion: ok run the tests⟩\n────");
    }
    #[test]
    fn mark_keeps_typed_text_bare_and_marks_only_the_completion() {
        let st = DraftState::Draft { text: "/rev".into(), suggestion: Some("iew".into()) };
        assert_eq!(mark_suggestion("────\n❯ /review\n────", &st), "────\n❯ /rev⟨suggestion: iew⟩\n────");
    }
    #[test]
    fn mark_appends_a_note_when_no_line_spells_the_suggestion_out() {
        assert_eq!(
            mark_suggestion("⏺ hi\n", &sug("run it")),
            "⏺ hi\n⟨input box: empty — the dim \"run it\" in it is Claude's prompt suggestion, not a draft⟩\n"
        );
    }
    #[test]
    fn mark_leaves_scrollback_alone_for_a_draft_an_empty_box_or_an_unreadable_one() {
        assert_eq!(mark_suggestion(&sb(), &draft("ok run the tests")), sb());
        assert_eq!(mark_suggestion(&sb(), &empty()), sb());
        assert_eq!(mark_suggestion(&sb(), &unknown("old plugin")), sb());
    }

    #[test]
    fn draft_state_serialises_as_the_ts_did() {
        assert_eq!(serde_json::to_string(&empty()).unwrap(), r#"{"state":"empty"}"#);
        assert_eq!(serde_json::to_string(&draft("x")).unwrap(), r#"{"state":"draft","text":"x"}"#);
        let r: ScreenRow = serde_json::from_str(r#"{"text":"❯ a","dim":[[2,3]]}"#).unwrap();
        assert_eq!(r.dim, vec![(2, 3)]);
    }
}
