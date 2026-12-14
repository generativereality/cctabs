//! Port of `src/core/session-status.ts`: what a terminal tab's captured output says about the Claude session in it.
//!
//! Pure and separate from the adapters so the rules are testable without a terminal, and so `sessions`, `restore`
//! and `resume` all classify identically.
//!
//! Two things this must keep straight, because conflating them has already cost a user a live tab:
//!
//!   - **Readability is not liveness.** An empty capture means the backend has no output recorded for this tab. That
//!     is a statement about the capture, not about the session. The Tabby plugin accumulates output by subscribing to
//!     each tab's `output$`, and a tab whose session attached after the subscriber gave up is never captured at all —
//!     it reads empty forever while Claude runs happily inside it. Hence 'unreadable', and hence nothing in this file
//!     may conclude "there is no session here".
//!   - **Present is not busy.** Claude Code's chrome (the banner, the mode pill, the `/rc` status line) is on screen
//!     whether or not a turn is in flight, so matching it proves only that Claude is there. Only the spinner means
//!     work is happening.

use std::sync::LazyLock;

use regex::Regex;

use crate::core::codex::{codex_status, strip_ws};
use crate::types::{PermissionMode, SessionStatus};

/// Claude Code's chrome — on screen for the whole life of a session. Presence proves Claude is in the tab; it says
/// nothing about whether it is working.
///
/// `Checking for updates` and `/rc` earn their place here: a long-context session sitting at an empty prompt redraws
/// little else, and the startup banner has long since scrolled out of the ring buffer. Without them such a tab reads
/// as a bare shell.
const PRESENCE_MARKERS: [&str; 11] = [
    "Claude Code",
    "claude.ai/code",
    "new task?",
    "Checking for updates",
    "⏵⏵ bypass",
    "⏵⏵ auto",
    "⏵⏵ accept edits",
    "⏸ plan",
    "⏸ manual",
    "shift+tab to cycle",
    "for agents",
];

/// Spinner labels Claude Code cycles while a turn is in flight. Not exhaustive — the vocabulary is long and changes
/// between releases — which is why [`SPINNER_GLYPHS`] does the real work and these are a supplement.
const SPINNER_LABELS: [&str; 11] = [
    "Thinking",
    "Hatching",
    "Composing",
    "Cogitating",
    "Befuddling",
    "Marinating",
    "Dilly-dallying",
    "Pondering",
    "Percolating",
    "Simmering",
    "esc to interrupt",
];

/// Glyphs the spinner cycles through regardless of label.
const SPINNER_GLYPHS: [char; 5] = ['✻', '✽', '✶', '✳', '✢'];

/// The tell of a completion notice — `✻ Baked for 47s`, `✻ Sautéed for 4m 1s`, `✻ Worked for 11m 4s`. These carry a
/// spinner glyph but mean the opposite of busy: the turn just ENDED. Treating them as in-flight is precisely how
/// "active" came to mean nothing.
///
/// Matched by shape, not by verb. The verb list is open-ended and changes between releases — an enumerated one missed
/// `Sautéed for` on the first real fleet it met — whereas "for" followed by a duration is stable, and the in-flight
/// spinner's own elapsed time (`(14m 5s · ↓34.9k tokens)`) never spells "for".
static COMPLETION: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"for[0-9]+[hms]").unwrap());

/// How many trailing lines count as "now".
///
/// The buffer is an accumulating ring of everything the tab ever emitted, not a viewport, so a spinner glyph somewhere
/// in the last 200 lines only proves the session was busy at some point. Claude redraws its status line every second
/// or so, which pushes a finished turn's spinner out of a short window fast — measured on a real fleet, an idle tab's
/// last 15 lines are `/rc` and `Checking for updates` and nothing else.
const RECENT_LINES: usize = 15;

/// True when `haystack` (already whitespace-stripped) contains `marker`.
fn has_marker(haystack: &str, marker: &str) -> bool {
    haystack.contains(&strip_ws(marker))
}

/// The buffer's non-empty lines, trimmed.
fn lines_of(buffer: &str) -> Vec<&str> {
    buffer.split('\n').map(str::trim).filter(|l| !l.is_empty()).collect()
}

fn tail<'a>(lines: &'a [&'a str], n: usize) -> &'a [&'a str] {
    &lines[lines.len().saturating_sub(n)..]
}

static TRUST_YES: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"(?i)Yes,?Itrustthisfolder").unwrap());

// Claude's startup dialogs, which block a tab until answered.
//
// Both appear *after* the process starts and *before* the session is usable, so a tab sitting on one looks
// successfully launched from the outside — `restore` reports it spawned, the process is alive, and the conversation
// never loads. On a 65-tab restore this stranded 10 tabs, and the only symptom that surfaced was an unreadable
// permission mode (a blocked tab never paints a footer).
//
// Detection is deliberately on the *option text* rather than the prose. The prose is long, wraps at the terminal
// width, and Tabby's buffer drops spaces between glyphs — the options are short, stable, and unique to each dialog.

/// "Quick safety check: Is this a project you created or one you trust?"
///
/// ⛔ The option ORDER is not stable across Claude Code releases, and that is what makes this dialog dangerous to
/// automate. Older builds:
///
/// ```text
///   ❯ 1. Yes, I trust this folder
///     2. No, exit
/// ```
///
/// Current builds (seen 2026-09-23 on a restored tab) — and note: NO numbers:
///
/// ```text
///   ❯ No, exit
///     Yes, I trust this folder
/// ```
///
/// A bare Enter takes "No, exit" on the second layout and the session quits. So the dialog is answered by locating
/// the Yes option and the cursor — see [`trust_dialog_state`] — never by pressing Enter on whatever is highlighted.
pub fn trust_dialog_visible(buffer: &str) -> bool {
    TRUST_YES.is_match(&strip_ws(buffer))
}

/// Where the trust dialog's options are, and which one the cursor is on.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct TrustDialogState {
    /// Option number of "Yes, I trust this folder", if it is on screen.
    pub yes: Option<u32>,
    /// Option number of "No, exit", if it is on screen.
    pub no: Option<u32>,
    /// Option number the cursor (❯) is on in the LATEST render, if readable.
    pub cursor: Option<u32>,
}

static TRUST_OPT: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"(?i)([❯›>])?(?:([0-9])\.)?(Yes,?Itrustthisfolder|No,?exit)").unwrap());

/// Read the trust dialog's layout off a captured buffer. Pure.
///
/// The buffer is the raw output stream, so every redraw is appended after the last: the most recent occurrence of
/// each option is the current one. The cursor is read the same way — the last option line carrying the ❯ glyph —
/// which holds whether the TUI repaints the whole menu or only the lines that changed (both put the newly highlighted
/// line after the old one).
///
/// `cursor` is left `None` rather than guessed when no option line carries a glyph. The caller must then NOT press
/// Enter: an unknown cursor on this dialog is a coin toss between trusting the folder and quitting the session.
pub fn trust_dialog_state(buffer: &str) -> TrustDialogState {
    struct M {
        glyph: bool,
        num: Option<u32>,
        yes: bool,
    }
    let c = strip_ws(buffer);
    let matches: Vec<M> = TRUST_OPT
        .captures_iter(&c)
        .map(|m| M {
            glyph: m.get(1).is_some(),
            num: m.get(2).and_then(|n| n.as_str().parse().ok()),
            yes: m[3].to_ascii_lowercase().starts_with("yes"),
        })
        .collect();
    if matches.is_empty() {
        return TrustDialogState::default();
    }

    // Option positions. Numbered layouts say so; the current one draws no numbers at all (measured: `❯No,exit` /
    // `Yes,Itrustthisfolder`), so the position is the order the two options first appear in.
    let first_yes = matches.iter().position(|x| x.yes);
    let first_no = matches.iter().position(|x| !x.yes);
    let numbered = matches.iter().any(|x| x.num.is_some());
    let pos = |is_yes: bool| -> Option<u32> {
        if numbered {
            return matches.iter().rev().find(|x| x.yes == is_yes && x.num.is_some()).and_then(|x| x.num);
        }
        let (here, other) = if is_yes { (first_yes, first_no) } else { (first_no, first_yes) };
        let here = here?;
        Some(match other {
            None => 1,
            Some(o) if here < o => 1,
            _ => 2,
        })
    };

    let yes = pos(true);
    let no = pos(false);
    let cursor = matches.iter().rev().find(|x| x.glyph).and_then(|g| if g.yes { yes } else { no });
    TrustDialogState { yes, no, cursor }
}

static MCP_1: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"(?i)NewMCPservers?found").unwrap());
static MCP_2: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"(?i)UsethisandallfutureMCPservers").unwrap());
static MCP_3: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"(?i)ContinuewithoutusingthisMCPserver").unwrap());

/// Claude Code's first-launch MCP approval prompt ("New MCP server found in .mcp.json … Use this and all future MCP
/// servers in this project / Use this MCP server / Continue without using this MCP server").
///
/// Never answered automatically: which servers a project may run is a security decision, not a startup formality.
/// Detected so a wake can stop and SAY it is blocked, rather than timing out on a prompt nobody was told about.
pub fn mcp_approval_dialog_visible(buffer: &str) -> bool {
    let c = strip_ws(buffer);
    MCP_1.is_match(&c) || MCP_2.is_match(&c) || MCP_3.is_match(&c)
}

/// Footer strings that only Claude's live chat input draws. Any of them in the last few lines means the input box is
/// up and the session is past its startup dialogs — the dialogs draw ❯ too, so the glyph alone proves nothing.
///
/// `Checking for updates` and `/rc` are the status line, which redraws every second or so under the input box and,
/// on an idle session, is the ONLY thing in the last dozen lines (measured — see IDLE_TAIL in the tests). Without
/// them a perfectly ready tab reads as not ready.
const INPUT_FOOTER: [&str; 10] = [
    "checkingforupdates",
    "/rc",
    "automode",
    "foragents",
    "shift+tabtocycle",
    "?forshortcuts",
    "bypasspermissionson",
    "accepteditson",
    "planmodeon",
    "manualmodeon",
];

static RESUME_SUMMARY: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"(?i)Resumefromsummary").unwrap());
static RESUME_FULL: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"(?i)Resumefullsession").unwrap());
static TRY_PLACEHOLDER: LazyLock<Regex> = LazyLock::new(|| Regex::new(r#"Try["'“]"#).unwrap());

/// [`claude_input_ready_tail`] over the last 12 lines.
pub fn claude_input_ready(buffer: &str) -> bool {
    claude_input_ready_tail(buffer, 12)
}

/// Is Claude's chat input up and waiting, judged from the tail of a buffer? Pure.
///
/// Read off the LAST lines only. A resumed session repaints its history, and a conversation about Claude Code quite
/// plausibly contains "auto mode" or "for agents" in its text; only the footer is guaranteed to sit at the bottom.
/// Callers should still require the answer to hold across two reads, since a history repaint can pass through the
/// tail on its way up.
pub fn claude_input_ready_tail(buffer: &str, tail_lines: usize) -> bool {
    let lines = lines_of(buffer);
    if lines.is_empty() {
        return false;
    }
    let t = strip_ws(&tail(&lines, tail_lines).join("\n"));
    if trust_dialog_visible(&t) || auto_mode_dialog_visible(&t) || mcp_approval_dialog_visible(&t) {
        return false;
    }
    if RESUME_SUMMARY.is_match(&t) && RESUME_FULL.is_match(&t) {
        return false;
    }
    if TRY_PLACEHOLDER.is_match(&t) {
        return true;
    }
    let lower = t.to_lowercase();
    INPUT_FOOTER.iter().any(|m| lower.contains(m))
}

/// The placeholder's on-screen marker — printed by a suspended tab, see core/suspend.rs. A constant here rather than
/// there so the classifier and the script that prints it cannot drift apart.
pub const SUSPEND_MARKER: &str = "⏸ cctabs suspended";

/// Is a cctabs placeholder the most recent thing on screen? Pure.
///
/// "Most recent" matters because the buffer is append-only: a tab that was suspended and later woken still has the
/// marker in it, above the Claude that is now running. So the marker counts only within the last few non-empty lines
/// — the placeholder prints the marker and one hint line, then waits.
pub fn suspend_marker_showing(buffer: &str) -> bool {
    let lines = lines_of(buffer);
    let marker = strip_ws(SUSPEND_MARKER);
    tail(&lines, 3).iter().any(|l| strip_ws(l).contains(&marker))
}

/// The placeholder process for a tab's session, as the process table shows it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Placeholder {
    /// Waiting at its prompt.
    Waiting,
    /// A Claude now runs beneath it.
    Woken,
    Absent,
}

/// Everything that can say whether a tab is suspended. See [`is_suspended`].
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct SuspendSignals {
    /// The suspended-tab registry has an entry for this tab (by id, or by name after drift).
    pub registered: bool,
    /// The placeholder process for this tab's session; `None` when there is no process table to read.
    pub placeholder: Option<Placeholder>,
    /// A Claude process is matched to this tab.
    pub claude_running: bool,
    /// Whether the tab's own shell is alive; `None` when the backend can't say.
    pub shell_alive: Option<bool>,
    /// The placeholder marker is the latest thing in the tab's captured output.
    pub buffer_marker: bool,
}

/// Is this tab suspended? Pure.
///
/// Every `true` here rests on a positive signal: the placeholder process seen waiting, or the registry entry cctabs
/// wrote when it suspended the tab, or the placeholder's marker on screen. An empty buffer, a missing process or an
/// unmatched tab never produces `true` — the same invariant as the rest of this file, where emptiness means "can't
/// tell".
///
/// Contradictions resolve towards NOT suspended, because being wrong that way is cheap (a wake finds nothing to wake)
/// while being wrong the other way sends a wake keypress into a tab that is running something else.
pub fn is_suspended(s: &SuspendSignals) -> bool {
    if s.claude_running {
        return false;
    }
    match s.placeholder {
        Some(Placeholder::Woken) => false,
        Some(Placeholder::Waiting) => true,
        Some(Placeholder::Absent) => {
            // The process table is readable and no placeholder is waiting for this session. A live shell that isn't
            // the placeholder means the registry is stale (woken by hand, then Claude quit). No live shell at all is
            // a dormant tab — Tabby restarted and has not spawned it yet — and the registry is the only thing that
            // still knows what belongs there.
            if s.shell_alive == Some(true) {
                return false;
            }
            s.registered
        }
        // No process table: the registry, then the marker.
        None => s.registered || s.buffer_marker,
    }
}

static BYPASS_MODE: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"(?i)BypassPermissionsmode").unwrap());
static BYPASS_YES: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"(?i)Yes,?Iaccept").unwrap());

/// Claude Code's one-time "Bypass Permissions mode" acceptance, shown on a machine that has never accepted it when
/// Claude starts with a bypass-capable flag. Its default is "No, exit", so an Enter meant for something else quits
/// the session. It is consent to run tools without asking — cctabs must never answer it, only stop and say so.
pub fn bypass_accept_visible(buffer: &str) -> bool {
    let c = strip_ws(buffer);
    BYPASS_MODE.is_match(&c) && BYPASS_YES.is_match(&c)
}

static AUTO_Q: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"(?i)Setupautomodeforyourenvironment").unwrap());
static AUTO_1: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"(?i)1\.Setitup").unwrap());
static AUTO_2: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"(?i)2\.Notnow").unwrap());

/// "Set up auto mode for your environment?"
///
/// ```text
///   ❯ 1. Set it up
///     2. Not now
///     3. Don't show again
/// ```
///
/// Unlike the trust dialog, the default here is the one we do NOT want: a bare Enter starts an interactive setup that
/// explores the repo and proposes settings, which is not something a restore should trigger on the user's behalf
/// across a whole fleet. Answering it requires ↓ once, then Enter.
///
/// Option 3 is off limits for the same reason as the resume picker's — it permanently suppresses a prompt the user
/// may want later, and that is the user's call to make, not ours.
pub fn auto_mode_dialog_visible(buffer: &str) -> bool {
    let c = strip_ws(buffer);
    AUTO_Q.is_match(&c) || (AUTO_1.is_match(&c) && AUTO_2.is_match(&c))
}

static AUTOMODE_OR_AGENTS: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"(?i)automode|foragents").unwrap());

/// A trimmed line ending in a shell prompt character (`/[$%>]\s*$/`).
fn ends_like_prompt(line: &str) -> bool {
    line.trim_end().ends_with(['$', '%', '>'])
}

/// Is a tab's input ready to receive text?
///
/// Read across the whole window rather than off the last line alone, and that is the fix rather than a preference:
/// Claude Code renders notices BELOW its input line — `Restart to update` is the one that caught this — so the last
/// non-empty line is the banner and the ready prompt is a line or two above it. `--wait-for-prompt` consequently
/// timed out at 20s against tabs whose prompts were sitting there ready, which is worse than no check, because the
/// caller concludes the tab is broken and stops.
///
/// Accepts any of the ready shapes: a bare shell prompt at end-of-line, Claude's `❯` input line (usually followed by a
/// `Try "…"` placeholder, so the glyph is NOT at end-of-line), or Claude's input footer.
pub fn prompt_is_ready(buffer: &str) -> bool {
    if buffer.trim().is_empty() {
        return false;
    }
    for line in lines_of(buffer) {
        if ends_like_prompt(line) || line.starts_with('❯') {
            return true;
        }
    }
    AUTOMODE_OR_AGENTS.is_match(&strip_ws(buffer))
}

/// Classify a tab from the text of its captured output.
///
/// Order is load-bearing:
///
///   1. Nothing captured → 'unreadable'. Never 'terminal', never "dead".
///   1a. The cctabs placeholder marker as the latest output → 'suspended'.
///   2. A shell prompt on the last line → 'terminal'. Checked before any Claude marker because the buffer keeps the
///      UI of a Claude that has since exited, so markers alone would keep reporting a bare shell as a session.
///   3. Spinner in the recent window → 'active' (a turn is in flight).
///   4. Claude chrome anywhere → 'idle' (present, waiting for input).
///
/// Ambiguity resolves towards 'idle' rather than 'active': under-reporting busy is a cosmetic loss, whereas
/// over-reporting it is what made the field useless.
pub fn classify_terminal_buffer(buffer: &str) -> SessionStatus {
    if buffer.trim().is_empty() {
        return SessionStatus::Unreadable;
    }
    let lines = lines_of(buffer);
    if lines.is_empty() {
        return SessionStatus::Unreadable;
    }

    // A positive marker, checked first because the placeholder's hint line is not a shell prompt and its banner is
    // not Claude chrome — without this a suspended tab reads as a bare 'terminal'.
    if suspend_marker_showing(buffer) {
        return SessionStatus::Suspended;
    }

    let last_line = lines.last().copied().unwrap_or("");
    if ends_like_prompt(last_line) && !last_line.contains("claude") {
        return SessionStatus::Terminal;
    }

    // A Codex tab (`cctabs new … --engine codex`): its own busy/idle lines.
    if let Some(codex) = codex_status(buffer) {
        return codex;
    }

    // Tabby's buffer endpoint can drop the spaces between adjacent characters depending on how Claude rendered them,
    // so compare whitespace-stripped text against whitespace-stripped markers throughout.
    let recent = strip_ws(&tail(&lines, RECENT_LINES).join("\n"));
    let all = strip_ws(buffer);

    let spinning = recent.contains(SPINNER_GLYPHS) || SPINNER_LABELS.iter().any(|m| has_marker(&recent, m));
    if spinning {
        // Spinner line present. A duration in the same window is what separates "✻ Baked for 47s" (finished, and
        // itself proof Claude is here) from "✽ Dilly-dallying… (14m 5s)" (still going). When both a finished notice
        // and a live spinner are in view we say idle: under-reporting busy is cosmetic, over-reporting it is what we
        // are fixing.
        return if COMPLETION.is_match(&recent) { SessionStatus::Idle } else { SessionStatus::Active };
    }

    if PRESENCE_MARKERS.iter().any(|m| has_marker(&all, m)) {
        return SessionStatus::Idle;
    }
    if last_line.to_lowercase().contains("claude") {
        return SessionStatus::Idle;
    }
    SessionStatus::Terminal
}

/// The mode pill Claude Code prints in its footer, and the `--permission-mode` value that reproduces it.
///
/// Read off a live fleet by cycling shift+tab through a probe session and comparing the footer against
/// `claude --permission-mode <v>` on resume. The glyph is optional in the pattern because the plugin's buffer
/// occasionally splits it away from the text it decorates.
static MODE_PILLS: LazyLock<[(Regex, PermissionMode); 5]> = LazyLock::new(|| {
    [
        (Regex::new(r"(⏵⏵)?accepteditson").unwrap(), PermissionMode::AcceptEdits),
        (Regex::new(r"(⏵⏵)?bypasspermissionson").unwrap(), PermissionMode::BypassPermissions),
        (Regex::new(r"(⏸)?planmodeon").unwrap(), PermissionMode::Plan),
        (Regex::new(r"(⏸)?manualmodeon").unwrap(), PermissionMode::Manual),
        (Regex::new(r"(⏵⏵)?automodeon").unwrap(), PermissionMode::Auto),
    ]
});

/// The permission mode a session is in *right now*, read from its footer.
///
/// Why the footer and not the transcript: the transcript's `permission-mode` entries are written at turn boundaries,
/// not when the mode changes. Cycling a probe session shift+tab through manual → plan → bypass → auto left its last
/// recorded value at `auto` the entire time, and it only caught up once a prompt was submitted. So the transcript is
/// the mode as of the last turn, while the footer is the mode now — and a tab whose mode was changed and then left
/// alone is exactly the tab a restore would otherwise bring back wrong.
///
/// The buffer accumulates redraws, so every mode the session has ever been in is somewhere in it. The last pill wins.
pub fn parse_permission_mode(buffer: &str) -> Option<PermissionMode> {
    if buffer.trim().is_empty() {
        return None;
    }
    let compact = strip_ws(buffer);
    let mut best: Option<PermissionMode> = None;
    let mut best_at: Option<usize> = None;
    for (pattern, mode) in MODE_PILLS.iter() {
        for m in pattern.find_iter(&compact) {
            if best_at.is_none_or(|b| m.start() > b) {
                best_at = Some(m.start());
                best = Some(*mode);
            }
        }
    }
    best
}

/// Narrow an arbitrary recorded value to a mode we can safely launch with.
///
/// Transcripts and hand-edited manifests contain values the flag rejects — most commonly `default`, which appears in
/// real transcripts and would make the relaunch fail outright rather than degrade. Anything unrecognised is dropped
/// so the caller falls back to the configured flags.
pub fn to_launchable_mode(value: &serde_json::Value) -> Option<PermissionMode> {
    value.as_str().and_then(PermissionMode::parse)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
    use SessionStatus::*;

    // Fixtures are trimmed captures from a real 59-tab fleet, taken through the Tabby plugin's own
    // `/api/tabs/:id/buffer` endpoint — including its habit of dropping the spaces between adjacent characters.

    /// A long-context session sitting at an empty prompt. This is what idle looks like.
    const IDLE_TAIL: &str = "
⏵⏵automodeon (shift+tabtocycle)·←foragents
Checking for updates/rc
/rc
Checking for updates/rc
/rc
Checking for updates/rc
/rc
Checking for updates/rc
/rc
Checking for updates/rc
/rc
Checking for updates/rc
/rc
";

    /// Mid-turn: spinner glyphs and an elapsed-time label dominate the tail.
    const BUSY_TAIL: &str = "
⏺Bash(cd /tmp&&python3-<<'EOF' import json,…)  ⎿  Running…
✽ Dilly-dallying… (14m 5s · ↓34.9k tokens)
~/Dev/Projects/generativereality/cctabs|Opus5(1Mcontext)|ctx:11%|5h:2%7d:42%/rc
⏵⏵bypasspermissionson ·1shell ·←foragents
Dilly-dallying…
✻Dilly-dallying…
";

    /// The turn just ended. A glyph is present but the session is waiting again.
    const JUST_FINISHED_TAIL: &str = "
Ithendidtheotherthing.
✻Bakedfor47s
※recap:Goalwascheckingwhethercctabssortworks
";

    #[test]
    fn reports_an_empty_capture_as_unreadable() {
        assert_eq!(classify_terminal_buffer(""), Unreadable);
        assert_eq!(classify_terminal_buffer("   \n\n  \n"), Unreadable);
    }

    #[test]
    fn reports_a_session_at_its_prompt_as_idle() {
        assert_eq!(classify_terminal_buffer(IDLE_TAIL), Idle);
    }

    #[test]
    fn reports_a_session_with_a_turn_in_flight_as_active() {
        assert_eq!(classify_terminal_buffer(BUSY_TAIL), Active);
    }

    #[test]
    fn does_not_call_a_just_finished_turn_active() {
        assert_eq!(classify_terminal_buffer(JUST_FINISHED_TAIL), Idle);
    }

    #[test]
    fn recognises_a_completion_notice_by_its_shape_not_its_verb() {
        for verb in ["Sautéed", "Baked", "Worked", "Effervescing", "Whatever"] {
            assert_eq!(classify_terminal_buffer(&format!("✻{verb} for 4m 1s")), Idle, "{verb}");
        }
    }

    #[test]
    fn still_calls_a_spinner_with_an_elapsed_time_readout_active() {
        assert_eq!(classify_terminal_buffer("✽ Dilly-dallying… (14m 5s · ↓34.9k tokens)"), Active);
    }

    #[test]
    fn does_not_treat_permanent_chrome_as_work_in_flight() {
        for chrome in [
            "Claude Code v2.0",
            "https://claude.ai/code",
            "⏵⏵ bypass permissions on",
            "⏵⏵ auto mode on (shift+tab to cycle)",
            "new task? /clear to save 304.6k tokens",
            "Checking for updates",
        ] {
            assert_eq!(classify_terminal_buffer(chrome), Idle, "{chrome}");
        }
    }

    #[test]
    fn reports_a_bare_shell_as_terminal_while_claude_ui_lingers() {
        let exited = format!("{IDLE_TAIL}\nmotin@mbp cctabs %");
        assert_eq!(classify_terminal_buffer(&exited), Terminal);
    }

    #[test]
    fn ignores_a_stale_spinner_far_above_the_live_tail() {
        let stale = format!("✻ Thinking…\n⏵⏵ auto mode on\n{}", "/rc\n".repeat(40));
        assert_eq!(classify_terminal_buffer(&stale), Idle);
    }

    #[test]
    fn matches_markers_through_dropped_spaces() {
        assert_eq!(classify_terminal_buffer("⏵⏵automodeon (shift+tabtocycle)"), Idle);
    }

    #[test]
    fn reads_each_mode_from_its_footer() {
        let pills = [
            ("⏵⏵automodeon (shift+tabtocycle)·←foragents", PermissionMode::Auto),
            ("⏵⏵ accept edits on (shift+tab to cycle) · ← for agents", PermissionMode::AcceptEdits),
            ("⏸ plan mode on (shift+tab to cycle) · ← for agents", PermissionMode::Plan),
            ("⏵⏵bypasspermissionson ·1shell ·←foragents", PermissionMode::BypassPermissions),
            ("⏸ manual mode on · ← for agents", PermissionMode::Manual),
        ];
        for (pill, expected) in pills {
            assert_eq!(parse_permission_mode(pill), Some(expected), "{pill}");
        }
    }

    #[test]
    fn takes_the_most_recent_pill() {
        let cycled = ["⏵⏵ auto mode on", "⏸ manual mode on", "⏸ plan mode on"].join("\n");
        assert_eq!(parse_permission_mode(&cycled), Some(PermissionMode::Plan));
    }

    #[test]
    fn returns_nothing_when_there_is_no_footer() {
        assert_eq!(parse_permission_mode(""), None);
        assert_eq!(parse_permission_mode("motin@mbp cctabs %"), None);
    }

    #[test]
    fn accepts_every_mode_claude_permission_mode_takes() {
        for m in ["acceptEdits", "auto", "bypassPermissions", "manual", "plan"] {
            assert_eq!(to_launchable_mode(&json!(m)).map(|p| p.as_str()), Some(m));
        }
    }

    #[test]
    fn drops_default() {
        assert_eq!(to_launchable_mode(&json!("default")), None);
    }

    #[test]
    fn drops_anything_else_including_non_strings() {
        for v in [json!("dontAsk"), json!("PLAN"), json!(""), json!(null), json!(7), json!({})] {
            assert_eq!(to_launchable_mode(&v), None, "{v}");
        }
    }

    // Verbatim captures of the two dialogs that stranded 10 tabs of a 65-tab restore, taken through the plugin's
    // buffer endpoint — spaces dropped between adjacent glyphs exactly as it delivers them.
    const TRUST_DIALOG: &str = "
──────────────────────────────────────────
Accessingworkspace:
/Users/motin/Dev/Projects/generativereality/cctabs
Quicksafetycheck:Isthisaprojectyoucreatedoroneyoutrust?(Likeyourowncode,awell-knownopensourceproject,orworkfromyourteam).Ifnot,takeamomenttoreview
what'sinthisfolderfirst.
ClaudeCode'llbeabletoread,edit,andexecutefileshere.
Securityguide
❯1.Yes,Itrustthisfolder
2.No,exit
Entertoconfirm·Esctocancel
";

    const AUTO_MODE_DIALOG: &str = "
Setupautomodeforyourenvironment?
Automodelets Claudeactwithoutaskingfirst.Tellingitwhichreposyoutrustandwhatdataissensitivegivesitclearerguardrailsonwhat'ssafetorun.
❯1.Setitup
2.Notnow
3.Don'tshowagain
Entertoconfirm·Esctocancel
";

    const LIVE_FOOTER: &str = "
~/RememberThis|Opus5(1Mcontext)|ctx:56%
⏵⏵automodeon (shift+tabtocycle)·←foragents
";

    #[test]
    fn trust_dialog_visible_sees_the_dialog() {
        assert!(trust_dialog_visible(TRUST_DIALOG));
    }

    #[test]
    fn trust_dialog_visible_is_not_fooled_by_a_live_session() {
        assert!(!trust_dialog_visible(LIVE_FOOTER));
        assert!(!trust_dialog_visible(""));
    }

    #[test]
    fn trust_dialog_visible_does_not_confuse_the_two_dialogs() {
        assert!(!trust_dialog_visible(AUTO_MODE_DIALOG));
    }

    #[test]
    fn auto_mode_dialog_sees_the_dialog_whose_default_is_wrong() {
        assert!(auto_mode_dialog_visible(AUTO_MODE_DIALOG));
    }

    #[test]
    fn auto_mode_dialog_matches_on_the_options_alone() {
        assert!(auto_mode_dialog_visible("❯1.Setitup\n2.Notnow\n3.Don'tshowagain"));
    }

    #[test]
    fn auto_mode_dialog_does_not_fire_on_a_live_session_or_the_trust_dialog() {
        assert!(!auto_mode_dialog_visible(LIVE_FOOTER));
        assert!(!auto_mode_dialog_visible(TRUST_DIALOG));
        assert!(!auto_mode_dialog_visible(""));
    }

    #[test]
    fn prompt_accepts_a_bare_shell_prompt() {
        assert!(prompt_is_ready("~/Dev/cctabs %"));
        assert!(prompt_is_ready("user@host:~$"));
    }

    #[test]
    fn prompt_accepts_claudes_input_line_with_its_placeholder() {
        assert!(prompt_is_ready("❯ Try \"fix the failing test\""));
    }

    #[test]
    fn prompt_accepts_claudes_input_footer() {
        assert!(prompt_is_ready("  ⏵⏵ auto mode on   shift+tab to cycle"));
    }

    // The measured false negative: Claude renders this notice BELOW the input line.
    #[test]
    fn prompt_sees_a_ready_prompt_underneath_a_restart_banner() {
        let buffer = ["❯ Try \"fix the failing test\"", "", "  Restart to update to v2.1.4"].join("\n");
        assert!(prompt_is_ready(&buffer));
    }

    #[test]
    fn prompt_is_false_for_an_empty_buffer() {
        assert!(!prompt_is_ready(""));
        assert!(!prompt_is_ready("   \n  "));
    }

    #[test]
    fn prompt_is_false_for_a_tab_showing_no_prompt() {
        assert!(!prompt_is_ready("✽ Dilly-dallying… (14m 5s · ↓34.9k tokens)"));
    }

    /// Current Claude Code: "No, exit" is option 1 AND highlighted. Bare Enter quits.
    const TRUST_NO_FIRST: &str = "
Quick safety check: Is this a project you created or one you trust?
❯ 1. No, exit
  2. Yes, I trust this folder
Enter to confirm · Esc to cancel
";

    /// Older builds: Yes first and highlighted.
    const TRUST_YES_FIRST: &str = "
Quick safety check: Is this a project you created or one you trust?
❯ 1. Yes, I trust this folder
  2. No, exit
";

    /// Captured live, 2026-09-23, through the plugin's buffer endpoint: unnumbered.
    const TRUST_LIVE_UNNUMBERED: &str = "
Quicksafetycheck:Isthisaprojectyoucreatedoroneyoutrust?(Likeyourowncode,awell-knownopensourceproject,orworkfromyourteam).Ifnot,takeamomentto
reviewwhat'sinthisfolderfirst.

ClaudeCode'llbeabletoread,edit,andexecutefileshere.

Securityguide

❯No,exit
Yes,Itrustthisfolder

Entertoconfirm·Esctocancel
";

    fn state(yes: u32, no: u32, cursor: u32) -> TrustDialogState {
        TrustDialogState { yes: Some(yes), no: Some(no), cursor: Some(cursor) }
    }

    #[test]
    fn reads_the_live_unnumbered_layout() {
        assert_eq!(trust_dialog_state(TRUST_LIVE_UNNUMBERED), state(2, 1, 1));
    }

    #[test]
    fn follows_the_cursor_onto_yes_in_the_unnumbered_layout() {
        let after = format!("{TRUST_LIVE_UNNUMBERED}No,exit\n❯Yes,Itrustthisfolder\n");
        assert_eq!(trust_dialog_state(&after).cursor, Some(2));
    }

    #[test]
    fn finds_yes_second_and_the_cursor_on_no_in_the_current_layout() {
        assert_eq!(trust_dialog_state(TRUST_NO_FIRST), state(2, 1, 1));
    }

    #[test]
    fn finds_yes_first_and_the_cursor_on_it_in_the_older_layout() {
        assert_eq!(trust_dialog_state(TRUST_YES_FIRST), state(1, 2, 1));
    }

    #[test]
    fn survives_tabby_dropping_the_spaces() {
        assert_eq!(trust_dialog_state("❯1.No,exit\n2.Yes,Itrustthisfolder"), state(2, 1, 1));
    }

    #[test]
    fn reads_the_cursor_from_the_latest_render() {
        let after_down = format!("{TRUST_NO_FIRST}  1. No, exit\n❯ 2. Yes, I trust this folder\n");
        assert_eq!(trust_dialog_state(&after_down).cursor, Some(2));
    }

    #[test]
    fn also_reads_a_repaint_that_only_rewrote_the_changed_line() {
        let after = format!("{TRUST_NO_FIRST}❯ 2. Yes, I trust this folder\n");
        assert_eq!(trust_dialog_state(&after).cursor, Some(2));
    }

    #[test]
    fn leaves_the_cursor_unset_when_no_option_carries_the_glyph() {
        let s = trust_dialog_state("1. No, exit\n2. Yes, I trust this folder");
        assert_eq!(s.yes, Some(2));
        assert_eq!(s.cursor, None);
    }

    #[test]
    fn spots_the_first_launch_mcp_approval_prompt() {
        let screen = "New MCP server found in .mcp.json: github
❯ 1. Use this and all future MCP servers in this project
  2. Use this MCP server
  3. Continue without using this MCP server";
        assert!(mcp_approval_dialog_visible(screen));
        assert!(!mcp_approval_dialog_visible(IDLE_TAIL));
    }

    #[test]
    fn input_is_ready_at_the_idle_footer() {
        assert!(claude_input_ready(IDLE_TAIL));
    }

    #[test]
    fn input_is_ready_on_the_welcome_placeholder() {
        assert!(claude_input_ready("╭───╮\n❯ Try \"fix lint errors\"\n"));
    }

    #[test]
    fn input_is_not_ready_on_any_dialog() {
        assert!(!claude_input_ready(TRUST_NO_FIRST));
        assert!(!claude_input_ready(TRUST_YES_FIRST));
        assert!(!claude_input_ready("Set up auto mode for your environment?\n❯ 1. Set it up\n  2. Not now"));
        assert!(!claude_input_ready("❯ 1. Resume from summary (recommended)\n  2. Resume full session as-is"));
        assert!(!claude_input_ready("New MCP server found in .mcp.json: x\n❯ 1. Use this MCP server"));
    }

    #[test]
    fn input_ignores_footer_words_only_in_the_repainted_history() {
        let history = format!("we discussed auto mode for agents\n{}", "plain history line\n".repeat(30));
        assert!(!claude_input_ready(&history));
    }

    #[test]
    fn input_is_not_ready_on_an_empty_capture() {
        assert!(!claude_input_ready(""));
    }

    const PLACEHOLDER_SCREEN: &str = "
  ⏸ cctabs suspended — gapminder · 2.1MB · ~/Dev/gapminder
    press Enter to resume
";

    #[test]
    fn classifies_a_waiting_placeholder_as_suspended() {
        assert_eq!(classify_terminal_buffer(PLACEHOLDER_SCREEN), Suspended);
        assert!(suspend_marker_showing(PLACEHOLDER_SCREEN));
    }

    #[test]
    fn classifies_it_as_suspended_even_under_the_old_claude_ui() {
        assert_eq!(classify_terminal_buffer(&format!("{IDLE_TAIL}{PLACEHOLDER_SCREEN}")), Suspended);
    }

    #[test]
    fn stops_saying_suspended_once_the_tab_has_woken() {
        let woken = format!("{PLACEHOLDER_SCREEN}w1a2b3c4\n\n▶ cctabs: resuming gapminder (w1a2b3c4)\n{IDLE_TAIL}");
        assert!(!suspend_marker_showing(&woken));
        assert_eq!(classify_terminal_buffer(&woken), Idle);
    }

    #[test]
    fn never_concludes_suspended_from_an_empty_capture() {
        assert_eq!(classify_terminal_buffer(""), Unreadable);
        assert!(!suspend_marker_showing(""));
    }

    const BASE: SuspendSignals =
        SuspendSignals { registered: false, placeholder: None, claude_running: false, shell_alive: None, buffer_marker: false };

    #[test]
    fn is_never_true_without_a_positive_signal() {
        assert!(!is_suspended(&BASE));
        assert!(!is_suspended(&SuspendSignals { placeholder: Some(Placeholder::Absent), shell_alive: Some(false), ..BASE }));
        assert!(!is_suspended(&SuspendSignals { shell_alive: None, ..BASE }));
    }

    #[test]
    fn trusts_a_waiting_placeholder_above_all_but_a_running_claude() {
        assert!(is_suspended(&SuspendSignals { placeholder: Some(Placeholder::Waiting), ..BASE }));
        assert!(!is_suspended(&SuspendSignals { placeholder: Some(Placeholder::Waiting), claude_running: true, ..BASE }));
    }

    #[test]
    fn reads_a_woken_placeholder_as_awake_whatever_the_registry_says() {
        assert!(!is_suspended(&SuspendSignals { registered: true, placeholder: Some(Placeholder::Woken), ..BASE }));
    }

    #[test]
    fn treats_a_registry_entry_contradicted_by_a_live_shell_as_stale() {
        assert!(!is_suspended(&SuspendSignals {
            registered: true,
            placeholder: Some(Placeholder::Absent),
            shell_alive: Some(true),
            ..BASE
        }));
    }

    #[test]
    fn keeps_a_registered_tab_with_no_live_shell_suspended() {
        assert!(is_suspended(&SuspendSignals {
            registered: true,
            placeholder: Some(Placeholder::Absent),
            shell_alive: Some(false),
            ..BASE
        }));
        assert!(is_suspended(&SuspendSignals { registered: true, placeholder: Some(Placeholder::Absent), ..BASE }));
    }

    #[test]
    fn without_a_process_table_falls_back_to_the_registry_then_the_marker() {
        assert!(is_suspended(&SuspendSignals { registered: true, ..BASE }));
        assert!(is_suspended(&SuspendSignals { buffer_marker: true, ..BASE }));
    }

    #[test]
    fn a_stale_marker_does_not_override_a_readable_process_table() {
        assert!(!is_suspended(&SuspendSignals {
            buffer_marker: true,
            placeholder: Some(Placeholder::Absent),
            shell_alive: Some(true),
            ..BASE
        }));
    }

    #[test]
    fn bypass_accept_needs_both_the_mode_and_the_yes() {
        assert!(bypass_accept_visible("Bypass Permissions mode\n❯ 1. No, exit\n  2. Yes, I accept"));
        assert!(!bypass_accept_visible("⏵⏵ bypass permissions on"));
    }
}
