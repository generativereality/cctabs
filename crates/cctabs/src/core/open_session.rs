//! Port of `src/core/open-session.ts`: open a tab and launch Claude in it — the core of `new`/`resume`/`fork` — and
//! the screen readers that clear its startup dialogs, the resume picker, and deliver an initial prompt.
//!
//! The TS functions that took an injectable `sleep` take `Option<&dyn Fn(u64)>` here (`None` = really sleep).

use std::collections::HashSet;
use std::sync::LazyLock;
use std::time::{Duration, Instant};

use anyhow::{anyhow, bail, Result};
use regex::Regex;

use crate::core::account_question::{account_question, settle_account_question, AccountAnswer};
use crate::core::adapter::{require_adapter, NewBlock, OpenTabOpts, TerminalAdapter};
use crate::core::colors::{apply_tab_color, supports_tab_color};
use crate::core::config::{home_dir, load_config};
use crate::core::config_dirs::{resolve_path, ConfigDirScope};
use crate::core::paste_confirm::{count_payload_lines, judge_paste, read_paste_evidence, PasteVerdict};
use crate::core::session::has_prior_sessions;
use crate::core::session_status::{auto_mode_dialog_visible, bypass_accept_visible, trust_dialog_state, trust_dialog_visible};
use crate::core::resume_report::{reports_resume, self_exe, watched_line};
use crate::core::shell::{env_prefix_for, resolve_tab_shell, shell_quote_arg, tab_launch_argv};

/// What `open_session` opens.
#[derive(Debug, Clone, Default)]
pub struct OpenSessionOptions {
    pub tab_name: String,
    pub dir: String,
    /// e.g. "claude", "claude --continue", "claude --resume <id> --fork-session"
    pub claude_cmd: String,
    pub workspace_query: Option<String>,
    /// If set, poll for Claude's ready prompt then send this file's content as the initial task
    pub initial_prompt_file: Option<String>,
    /// Env vars to prepend to the shell command (e.g. ANTHROPIC_BASE_URL for Ollama), in order.
    pub env_vars: Option<Vec<(String, String)>>,
    /// If set, append `--model <name>` to the claude command
    pub model_override: Option<String>,
    /// Insert the new tab right after the currently-active tab instead of at the end of the bar (Tabby
    /// openTabDirect path only). Used by single-tab opens (`new`/`fork`/`resume`) for browser-style "open next to
    /// me"; restore leaves it off and reorders the whole bar afterwards.
    pub after_active: bool,
    /// Settle delay after the tab is created and the command sent, before returning. Guards rapid back-to-back calls
    /// from racing on waitForNewBlock. Defaults to 2000ms. Batch callers (e.g. restore) can lower this: by the time we
    /// return, waitForNewBlock has already confirmed the new block is visible in `blocks list`, so the next call's
    /// beforeIds snapshot is complete regardless — a short settle is enough to let the tab animation finish.
    pub tail_delay_ms: Option<u64>,
    /// Tab colour to apply, already resolved to a CSS colour string (or `Some(None)` to clear it) by
    /// `resolve_color_preference`. Leave `None` to not touch the colour at all — that's the common case, and it skips
    /// the capability probe.
    pub color: Option<Option<String>>,
    /// Keep the calling tab in front (see `open_tab_direct`'s `background`).
    pub background: bool,
    /// Answer Claude's *This session belongs to another account* with *Copy to <account> and continue*. Only for a
    /// caller whose user asked for exactly that copy (`profile-copy`); everywhere else the tab is left on the question
    /// with a warning.
    pub continue_in_other_account: bool,
    /// The workspace to open the tab in, by name (see `OpenTabOpts::workspace`).
    pub workspace: Option<String>,
}

/// What [`open_session_reporting`] opened.
#[derive(Debug, Clone)]
pub struct OpenedSession {
    pub tab_id: String,
    /// What became of Claude's question about a conversation from another account.
    pub account: AccountAnswer,
}

fn real_sleep(ms: u64) {
    std::thread::sleep(Duration::from_millis(ms));
}

fn strip_ws(s: &str) -> String {
    s.chars().filter(|c| !c.is_whitespace()).collect()
}

/// The live input footer, matched against a whitespace-stripped copy.
static PAST_DIALOGS: LazyLock<Regex> = LazyLock::new(|| Regex::new(r#"(?i)automode|foragents|Try["'“]"#).unwrap());

/// `JSON.stringify` of a string.
fn json_str(s: &str) -> String {
    serde_json::to_string(s).unwrap_or_default()
}

fn shell_quote_env(env: &[(String, String)]) -> String {
    if env.is_empty() {
        return String::new();
    }
    env.iter().map(|(k, v)| format!("{k}={}", json_str(v))).collect::<Vec<_>>().join(" ") + " "
}

/// What a tab shows right now: its SCREEN when the plugin can report it, else the tail of its output stream.
///
/// The stream is a log of every redraw, which the dialog readers below parse by taking the last occurrence of each
/// line. On Windows that failed: ConPTY repaints a dialog in fragments, the folder-trust dialog's cursor was never
/// readable, and the dialog was left unanswered (measured 2026-10-15, Windows 11 ARM64). The screen is the current
/// render and nothing else.
pub fn read_tab(adapter: &dyn TerminalAdapter, block_id: &str, lines: usize) -> String {
    if let Some(Some(screen)) = adapter.screen_text(block_id) {
        return screen;
    }
    adapter.scrollback(block_id, lines)
}

/// Poll the tab until `matches` accepts what it shows. Errors on timeout.
fn wait_for_scrollback_match(
    adapter: &dyn TerminalAdapter,
    block_id: &str,
    matches: &dyn Fn(&str) -> bool,
    label: &str,
    timeout_ms: u64,
    poll_interval: u64,
) -> Result<()> {
    let deadline = Instant::now() + Duration::from_millis(timeout_ms);
    while Instant::now() < deadline {
        real_sleep(poll_interval);
        let lines = read_tab(adapter, block_id, 10);
        if lines.is_empty() {
            continue;
        }
        if matches(&lines) {
            return Ok(());
        }
    }
    bail!("Timed out waiting for {label}")
}

#[derive(Default)]
pub struct ConfirmedSendOptions<'a> {
    /// Wrap the text in bracketed-paste markers (`\x1b[200~…\x1b[201~`) before sending. Claude's TUI and any
    /// readline-backed shell strip the markers and insert the text as one atomic paste; a target that doesn't
    /// understand bracketed paste would see the raw escape bytes, so this defaults to off for a generic send and is
    /// turned on explicitly for Claude's input box.
    pub bracketed_paste: bool,
    /// Default 3.
    pub attempts: Option<u32>,
    /// Default 8.
    pub poll_count: Option<u32>,
    /// Default 300.
    pub poll_interval_ms: Option<u64>,
    pub sleep: Option<&'a dyn Fn(u64)>,
}

/// The outcome of a confirmed send, with the evidence behind it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ConfirmedSendResult {
    /// Something from the payload reached the tab.
    pub landed: bool,
    /// We could establish that ALL of it reached the tab — see judge_paste.
    pub confirmed: bool,
    /// Why we concluded that — surfaced verbatim to the operator.
    pub detail: String,
    /// True when the text was too short to fingerprint, so nothing was checked.
    pub unchecked: bool,
}

impl From<PasteVerdict> for ConfirmedSendResult {
    fn from(v: PasteVerdict) -> Self {
        ConfirmedSendResult { landed: v.landed, confirmed: v.confirmed, detail: v.detail, unchecked: false }
    }
}

/// Send `text`, confirm it actually landed in the input box, and re-send (clearing the line first) if not.
///
/// The naive "just send it" is unreliable in three distinct ways, and the third is the one that cost real work:
///
///   1. The paste can be dropped entirely by a not-yet-ready input handler.
///   2. It can lose its FRONT, which reads as a message whose lead-in was trimmed rather than as a failure. A
///      fingerprint of the front doubles as the detector, so a front-clip is caught exactly like a full drop.
///   3. It can lose most of itself and still LOOK delivered. Claude collapses a large paste into a
///      `[Pasted text #N +M lines]` chip, and the chip renders no matter how little arrived — so "a chip is on
///      screen" was accepted as proof while 89% of a measured 6,835-byte payload was gone. The chip's own line count
///      is now compared against what was sent (see paste_confirm.rs), which is the only quantitative handle a
///      collapsed paste offers.
///
/// Text too short to fingerprint reliably (under 4 non-whitespace chars, e.g. a bare "y" answering a prompt) is sent
/// once, unconfirmed, rather than looping against ambiguous scrollback noise — reported as `unchecked` so a caller
/// doesn't present "not verified" as "verified".
pub fn send_text_with_confirmation(
    adapter: &dyn TerminalAdapter,
    block_id: &str,
    text: &str,
    opts: ConfirmedSendOptions,
) -> Result<ConfirmedSendResult> {
    let sleep_fn: &dyn Fn(u64) = opts.sleep.unwrap_or(&real_sleep);
    let payload = if opts.bracketed_paste { format!("\x1b[200~{text}\x1b[201~") } else { text.to_string() };
    // `.slice(0, 24)` counts UTF-16 units; chars is the same for everything but astral glyphs.
    let sentinel: String = strip_ws(text).chars().take(24).collect();
    let expected_lines = count_payload_lines(text);

    if sentinel.chars().count() < 4 {
        adapter.send_input(block_id, &payload)?;
        return Ok(ConfirmedSendResult {
            landed: true,
            confirmed: false,
            unchecked: true,
            detail: "too short to fingerprint — sent without confirmation".into(),
        });
    }

    let attempts = opts.attempts.unwrap_or(3);
    let poll_count = opts.poll_count.unwrap_or(8);
    let poll_interval_ms = opts.poll_interval_ms.unwrap_or(300);
    // The scrollback first, as always. The rendered screen is a second witness, consulted only when the scrollback
    // saw nothing — so it can turn a missed landing into a seen one, never the reverse. It matters where the
    // backend's scrollback is the raw output stream (Orca): Claude redraws its input line by diffs, so typed text
    // reaches the stream in fragments no fingerprint matches, while the screen shows it whole.
    let check = || -> PasteVerdict {
        let from_buffer = judge_paste(&read_paste_evidence(&adapter.scrollback(block_id, 60), &sentinel), expected_lines);
        if from_buffer.landed {
            return from_buffer;
        }
        let screen = match adapter.screen_text(block_id) {
            Some(Some(s)) if !s.is_empty() => s,
            _ => return from_buffer,
        };
        let from_screen = judge_paste(&read_paste_evidence(&screen, &sentinel), expected_lines);
        if from_screen.landed {
            from_screen
        } else {
            from_buffer
        }
    };

    let mut verdict = PasteVerdict { landed: false, confirmed: false, detail: "the send was never attempted".into() };
    let mut attempt = 0;
    while attempt < attempts && !verdict.landed {
        // Clear first on retries so a re-send never stacks a second copy. This also clears a TRUNCATED previous
        // attempt, which is why a short-chip verdict must be a retry rather than an accepted success.
        if attempt > 0 {
            adapter.send_input(block_id, "\x15")?;
            sleep_fn(200);
        }
        adapter.send_input(block_id, &payload)?;
        for _ in 0..poll_count {
            sleep_fn(poll_interval_ms);
            verdict = check();
            if verdict.landed {
                break;
            }
        }
        attempt += 1;
    }
    Ok(verdict.into())
}

static READY_SIGNAL: LazyLock<Regex> = LazyLock::new(|| Regex::new(r#"❯|auto mode|for agents|Try ["'“]"#).unwrap());
static SPINNER: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"[✻✽✶✳✢]").unwrap());
static ESC_TO_INTERRUPT: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"(?i)esctointerrupt").unwrap());

/// Wait for Claude's input prompt, then send the initial task and reliably submit it.
///
/// The naive "send text, then send \r" is unreliable for two distinct reasons, each handled by its own
/// verify-and-retry stage:
///
///   1. The paste can be *dropped*. The welcome-screen placeholder (`❯ Try "…"`) renders several seconds before the
///      input handler is fully attached, so input sent the instant `❯` appears lands in a not-ready terminal and is
///      silently lost — the box stays empty and a later Enter does nothing. Fix: after pasting, confirm the text
///      actually landed in the box and re-paste if not (clearing first so a retry never duplicates).
///
///   2. The Enter can be *swallowed*. A burst of "text then \r" is seen as one bracketed paste and the \r is absorbed
///      as a newline rather than a submit. Fix: wrap the prompt in explicit bracketed-paste markers so the Enter lands
///      outside the paste, then confirm a turn actually started (spinner / "esc to interrupt" appear only while
///      Claude is processing) and re-send Enter a few times if not.
///
/// Landed-detection handles both render shapes observed empirically: a short prompt is echoed inline (so a
/// distinctive prompt substring appears), while a long / multi-line prompt collapses to a "[Pasted text #N +M lines]"
/// chip.
fn send_initial_prompt(adapter: &dyn TerminalAdapter, block_id: &str, initial_prompt_file: &str) -> Result<()> {
    // The first ready signal only means the UI has rendered — treat it as a starting gun and verify the paste below
    // rather than trusting the input is ready. Accept any of Claude's ready shapes: the prompt glyph, the welcome
    // placeholder, or the input footer. Be patient: under heavy load (e.g. right after a large `restore`) Tabby's
    // buffer-read for a brand-new tab can lag well past the old 30s window even though the tab is perfectly fine.
    if wait_for_scrollback_match(adapter, block_id, &|s| READY_SIGNAL.is_match(s), "Claude prompt", 45_000, 1000).is_err() {
        // Do NOT abort. The tab IS created and usable, and the readiness signal can simply be slow to surface rather
        // than absent. Attempt the paste anyway — stage 1 below confirms the text actually landed (re-pasting if
        // dropped) and degrades to a warning if it truly never does. Failing here would fail the whole `cctabs new`
        // (exit 1) and force the user to send the prompt by hand even though the session started fine.
        crate::log::warn("Could not confirm Claude was ready within 45s — sending the prompt anyway (will verify it lands).");
    }

    // Clear either startup dialog before pasting. Both reuse the ❯ glyph, so the wait above matches the dialog
    // rather than the chat input, and a paste here would be lost into the menu.
    //
    // `trusted: true` on this path, unconditionally, and that is deliberate: an explicit `cctabs new <name> <dir>`
    // names the directory the caller wants, and requiring a prior session would hang the one case this most needs to
    // work — opening a session in a repo that was just created. The prior-session rule belongs to restore, which is
    // re-opening directories rather than choosing them.
    //
    // And if a dialog is still up, STOP. Pasting the prompt and pressing Enter would answer it with its default —
    // "No, exit" on both the trust and the bypass dialogs — and quit the session the prompt was for (which is what
    // happened on Windows, 2026-10-15).
    if !clear_startup_dialogs(adapter, block_id, &StartupDialogOpts { trusted: true, ..Default::default() })? {
        crate::log::warn(format!(
            "Not sending the initial prompt: a dialog is still open in the tab, and Enter would answer it. Answer it there, then send the prompt: cctabs send <tab> --path {initial_prompt_file}"
        ));
        return Ok(());
    }

    let prompt = std::fs::read_to_string(initial_prompt_file)?.trim_end().to_string();

    // The backend's own agent-aware delivery, when it has one for this tab (Orca): one call that pastes, submits,
    // and reports the turn starting. `None` means it recognised no agent here and typed nothing.
    if let Some(res) = adapter.submit_prompt(block_id, &prompt, Some(30)) {
        if let Some(native) = res? {
            if !native.accepted {
                crate::log::warn(format!(
                    "Initial prompt was not accepted ({}). Send it yourself: cctabs send <tab> --path {initial_prompt_file}",
                    native.detail
                ));
            } else if native.observed && !native.submitted {
                crate::log::warn(format!(
                    "Initial prompt was typed but no turn started ({}) — switch to the tab and press Enter.",
                    native.detail
                ));
            }
            return Ok(());
        }
    }

    // Stage 1: paste, confirm it landed, re-paste if dropped.
    let sent = send_text_with_confirmation(adapter, block_id, &prompt, ConfirmedSendOptions { bracketed_paste: true, ..Default::default() })?;
    if !sent.landed {
        // Do not press Enter. Submitting now would send whatever fraction DID arrive as though it were the whole
        // prompt, which is worse than not sending it: a truncated brief reads as a complete one.
        crate::log::warn(format!(
            "Initial prompt did not land in the input box ({}) — NOT submitting it, since a partial prompt would look like the whole one. Switch to the tab, clear the box (ctrl+u) and paste it yourself: {initial_prompt_file}",
            sent.detail
        ));
        return Ok(());
    }

    // Stage 2: submit, confirm the turn started, re-send Enter if not. The input handler can still be settling right
    // as the prompt lands, so the first Enter(s) get dropped — keep nudging for a few seconds. Re-pressing Enter is
    // safe: once the turn starts we return immediately, and an extra Enter on an empty input box is a no-op in
    // Claude.
    for _ in 0..8 {
        adapter.send_input(block_id, "\r")?;
        real_sleep(700);
        let tail = adapter.scrollback(block_id, 40);
        // Tabby's buffer can drop spaces between glyphs, so also check a whitespace-stripped copy for the text hint.
        if SPINNER.is_match(&tail) || ESC_TO_INTERRUPT.is_match(&strip_ws(&tail)) {
            return Ok(());
        }
    }

    crate::log::warn("Could not confirm the initial prompt was submitted — switch to the tab and press Enter to send it.");
    Ok(())
}

/// Options of [`clear_startup_dialogs`].
#[derive(Default)]
pub struct StartupDialogOpts<'a> {
    pub sleep: Option<&'a dyn Fn(u64)>,
    pub trusted: bool,
    pub dir: Option<String>,
}

/// Clear Claude's two blocking startup dialogs, if either is on screen.
///
/// Both appear after the process starts and before the session is usable, so a tab sitting on one is
/// indistinguishable from a healthy launch unless you read its output: the process is alive, `restore` reported
/// success, and the conversation never loaded. Measured on a real 65-tab restore — 8 tabs on the trust dialog, 2 on
/// the auto-mode dialog, all reported as restored.
///
/// The two are answered differently, and getting that backwards is the hazard:
///
///   - Trust dialog — answered "Yes, I trust this folder", located by text and navigated to, never by pressing Enter
///     on the default: current Claude Code lists "No, exit" FIRST and highlighted, so the old bare-Enter answer quit
///     the session (see answer_trust_dialog). Only answered when `trusted` says the directory already holds
///     transcripts from earlier sessions; otherwise the dialog is doing its job and we leave it.
///   - Auto-mode dialog — the default is "Set it up", which would kick off an interactive environment review. We need
///     option 2 ("Not now"), so: ↓ once, then Enter. Never option 3 ("Don't show again") — permanently suppressing a
///     prompt is the user's decision, the same reasoning as the resume picker's option 3.
///
/// Dismissal is detected by a FORWARD signal, never by the dialog text disappearing: the captured buffer is
/// append-only, so the prose stays visible forever and "is it still there?" always answers yes. (That trap cost a
/// real debugging session — the dialogs read as still-stuck after they had cleared.)
///
/// Returns false when a dialog was left unanswered (the caller decides whether that is a warning or a failure); true
/// otherwise.
pub fn clear_startup_dialogs(adapter: &dyn TerminalAdapter, block_id: &str, opts: &StartupDialogOpts) -> Result<bool> {
    let nap: &dyn Fn(u64) = opts.sleep.unwrap_or(&real_sleep);
    let read = |n: usize| read_tab(adapter, block_id, n);
    // The live input footer — proof we are past every dialog. The dialogs draw ❯ too, so a bare prompt glyph proves
    // nothing.
    let past_dialogs = || PAST_DIALOGS.is_match(&strip_ws(&read(14)));

    if bypass_accept_visible(&read(40)) {
        crate::log::warn("Claude is asking, once for this machine, to accept running in Bypass Permissions mode. cctabs does not answer that on its own — choose in the tab, or accept it with: cctabs key <tab> \"Yes, I accept\" -q \"accept all responsibility\"");
        return Ok(false);
    }

    if auto_mode_dialog_visible(&read(40)) {
        // Let the dialog's key handler attach before the single navigation press — it has the same not-ready window
        // as the resume picker.
        nap(1200);
        adapter.send_input(block_id, "\x1b[B")?; // ↓ once → option 2, "Not now"
        nap(250);
        let mut cleared = false;
        for _ in 0..12 {
            adapter.send_input(block_id, "\r")?;
            nap(800);
            if past_dialogs() {
                cleared = true;
                break;
            }
        }
        if !cleared {
            crate::log::warn("Could not confirm the auto-mode dialog was dismissed — switch to the tab and choose \"Not now\".");
        }
    }

    if !trust_dialog_visible(&read(40)) {
        return Ok(true);
    }
    if !opts.trusted {
        let for_dir = opts.dir.as_deref().filter(|d| !d.is_empty()).map(|d| format!(" for {d}")).unwrap_or_default();
        crate::log::warn(format!(
            "Tab is waiting on the folder-trust dialog{for_dir}, and Claude has no earlier session there — leaving it for you to answer."
        ));
        return Ok(false);
    }
    // Answered means the dialog has GONE — the next screen may be the input or another dialog. Waiting for the input
    // footer alone reported a trust dialog that had been answered as unanswered whenever the bypass dialog came next.
    let trust_gone = || past_dialogs() || bypass_accept_visible(&read(40)) || !trust_dialog_visible(&read(40));
    if !answer_trust_dialog(adapter, block_id, &TrustAnswerOpts { sleep: Some(nap), past_dialogs: Some(&trust_gone), attempts: None })? {
        crate::log::warn("Could not confirm the folder-trust dialog was answered — switch to the tab and choose \"Yes, I trust this folder\" (NOT the first option on newer Claude Code, which is \"No, exit\").");
        return Ok(false);
    }
    // The bypass acceptance renders AFTER the trust dialog on a machine that has never accepted it. Give it a moment
    // to appear before calling the tab clear.
    for _ in 0..8 {
        if past_dialogs() {
            return Ok(true);
        }
        if bypass_accept_visible(&read(40)) {
            crate::log::warn("Folder trusted. Claude is now asking, once for this machine, to accept running in Bypass Permissions mode. cctabs does not answer that on its own — choose in the tab, or accept it with: cctabs key <tab> \"Yes, I accept\" -q \"accept all responsibility\"");
            return Ok(false);
        }
        nap(700);
    }
    Ok(true)
}

/// Options of [`answer_trust_dialog`].
#[derive(Default)]
pub struct TrustAnswerOpts<'a> {
    pub sleep: Option<&'a dyn Fn(u64)>,
    pub past_dialogs: Option<&'a dyn Fn() -> bool>,
    /// Default 4.
    pub attempts: Option<u32>,
}

/// Select "Yes, I trust this folder" on the trust dialog, whichever position it is in, and confirm it landed.
///
/// Enter is pressed only once the cursor has been SEEN on the Yes option. The sequence per attempt: read the layout,
/// move the cursor by the difference between it and Yes (↓ or ↑), re-read, and only then Enter. An unreadable cursor
/// means no Enter at all — on this dialog a wrong guess quits the session, and an unanswered dialog is recoverable by
/// hand while a quit one is not.
///
/// Public for tests; production callers go through clear_startup_dialogs.
pub fn answer_trust_dialog(adapter: &dyn TerminalAdapter, block_id: &str, opts: &TrustAnswerOpts) -> Result<bool> {
    let nap: &dyn Fn(u64) = opts.sleep.unwrap_or(&real_sleep);
    let read = || read_tab(adapter, block_id, 40);
    let default_past = || PAST_DIALOGS.is_match(&strip_ws(&read_tab(adapter, block_id, 14)));
    let past: &dyn Fn() -> bool = opts.past_dialogs.unwrap_or(&default_past);

    // Same not-ready window as every other dialog: let its key handler attach.
    nap(1200);
    for _ in 0..opts.attempts.unwrap_or(4) {
        if past() {
            return Ok(true);
        }
        let state = trust_dialog_state(&read());
        let (Some(yes), Some(cursor)) = (state.yes, state.cursor) else {
            nap(600);
            continue;
        };

        let delta = yes as i64 - cursor as i64;
        for _ in 0..delta.abs() {
            adapter.send_input(block_id, if delta > 0 { "\x1b[B" } else { "\x1b[A" })?;
            nap(200);
        }
        if delta != 0 {
            nap(400);
        }

        // Verify before committing. If the cursor isn't visibly on Yes, go round again from whatever the screen now
        // says rather than pressing Enter.
        let after = trust_dialog_state(&read());
        if after.cursor != after.yes || after.yes.is_none() {
            continue;
        }

        adapter.send_input(block_id, "\r")?;
        for _ in 0..12 {
            nap(700);
            if past() {
                return Ok(true);
            }
        }
    }
    Ok(past())
}

/// Options of [`confirm_resume_picker`].
#[derive(Default)]
pub struct ResumePickerDeps<'a> {
    pub sleep: Option<&'a dyn Fn(u64)>,
    pub dir: Option<String>,
    /// Whether the folder-trust dialog may be answered. `None`: answered when `dir` holds earlier sessions.
    pub trusted: Option<bool>,
}

static PICKER_SUMMARY: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"(?i)Resumefromsummary").unwrap());
static PICKER_FULL: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"(?i)Resumefullsession").unwrap());
static RC_MOBILE: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"(?i)Continuecoding.*mobileapp").unwrap());
static RC_CLOSE: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"(?i)Enter/Esctoclose").unwrap());

/// Auto-advance Claude's "resume" picker that appears when `claude --resume <id>` reattaches a large/old session:
///
/// ```text
///   ❯ 1. Resume from summary (recommended)
///     2. Resume full session as-is
///     3. Don't ask me again
/// ```
///
/// It blocks the tab until you choose, which is why a plain `restore` leaves such tabs stuck. cctabs always wants the
/// FULL session — the whole point of restore is to bring the conversation back intact, not a lossy summary — so we
/// select option 2.
///
/// Like the trust dialog, the picker has a brief not-ready window as it paints, so we poll for it to appear, settle,
/// then navigate. The default highlight is option 1, so we move the cursor DOWN exactly once to reach option 2. We
/// send ↓ only once on purpose: spamming it across retries could land on option 3 ("Don't ask me again"), which
/// permanently changes the user's config. The confirm is the part we retry — re-pressing Enter on the same row is
/// safe, and if the single ↓ was ever dropped the worst case is a (still-usable) summary resume, never option 3.
///
/// Two robustness properties, both learned from a real 47-session restore where one tab hung on the picker and
/// another landed on a stray info overlay:
///
///   - Adaptive appear-poll. Under heavy load (right after a large `restore`) the picker can be slow to paint, so we
///     stay patient the same way send_initial_prompt waits up to 45s for Claude's prompt. But we early-exit the wait
///     the instant a FORWARD signal proves the session already loaded WITHOUT a picker — the input footer ("auto
///     mode" / "for agents" / the `Try "…"` placeholder) or the mobile-app overlay below. That keeps the common
///     no-picker resume fast instead of always burning the full window.
///
///   - Mobile-app overlay sweep. After the session loads, Claude can paint a remote-control info overlay ("Continue
///     coding in the Claude mobile app … Enter/Esc to close") that steals the keypress focus and leaves the tab on an
///     overlay rather than a clean prompt. We detect it (whitespace-stripped, because Tabby's buffer drops spaces
///     between glyphs) and Esc it closed. Idempotent: when the overlay never appears the poll simply expires as a
///     no-op. It can appear on a direct resume too, so the sweep runs even when no picker was seen.
pub fn confirm_resume_picker(adapter: &dyn TerminalAdapter, block_id: &str, deps: &ResumePickerDeps) -> Result<()> {
    let nap: &dyn Fn(u64) = deps.sleep.unwrap_or(&real_sleep);
    let stripped = |n: usize| strip_ws(&adapter.scrollback(block_id, n));

    // Both startup dialogs render BEFORE the resume picker and block the tab, so they have to clear first or nothing
    // below ever appears. They were handled only on the `cctabs new` path; a restore hit neither, which is how a
    // 65-tab restore left 10 tabs stranded on a dialog while reporting success.
    let dir = deps.dir.as_deref().filter(|d| !d.is_empty());
    let trusted = deps.trusted.unwrap_or_else(|| dir.is_some_and(|d| has_prior_sessions(d, &ConfigDirScope::All)));
    if !clear_startup_dialogs(adapter, block_id, &StartupDialogOpts { sleep: Some(nap), trusted, dir: deps.dir.clone() })? {
        // Left for the person, and said so: nothing below can appear until they answer.
        return Ok(());
    }
    let picker_visible = |n: usize| {
        let c = stripped(n);
        PICKER_SUMMARY.is_match(&c) && PICKER_FULL.is_match(&c)
    };
    let rc_overlay_visible = |n: usize| {
        let c = stripped(n);
        RC_MOBILE.is_match(&c) || RC_CLOSE.is_match(&c)
    };
    // A forward signal that the session has finished loading (so no picker will come). Deliberately the input footer
    // / placeholder rather than a bare ❯: the picker and trust menu also draw ❯, whereas these strings appear only on
    // the live chat input. The RC overlay counts too — it only shows post-load.
    let session_loaded = |n: usize| PAST_DIALOGS.is_match(&stripped(n)) || rc_overlay_visible(n);

    // The picker renders before the session loads. Stay patient (~45s) for it to appear under heavy load, but bail
    // early once the session is demonstrably loaded without one — nothing to confirm on the picker in that case.
    let mut appeared = false;
    let mut late_dialog = false;
    for _ in 0..45 {
        if picker_visible(30) {
            appeared = true;
            break;
        }
        // Claude's question about a conversation from another account: no picker and no input until it is answered,
        // and answering it is not this function's job (see core/account_question.rs).
        if account_question(&read_tab(adapter, block_id, 40)).is_some() {
            return Ok(());
        }
        // The one look above can come before the dialog is drawn (measured on a loaded Mac: the tab then sat on the
        // folder-trust dialog for the whole wait and was reported as open).
        if !late_dialog {
            let now = read_tab(adapter, block_id, 40);
            if trust_dialog_visible(&now) || auto_mode_dialog_visible(&now) {
                late_dialog = true;
                if !clear_startup_dialogs(adapter, block_id, &StartupDialogOpts { sleep: Some(nap), trusted, dir: deps.dir.clone() })? {
                    return Ok(());
                }
            }
        }
        if session_loaded(30) {
            break;
        }
        nap(1000);
    }

    if appeared {
        // Let the picker's key handler attach before the one navigation press.
        nap(1200);
        adapter.send_input(block_id, "\x1b[B")?; // ↓ once → option 2 (full session)
        nap(250);

        // Confirm, retrying Enter only, until the picker scrolls out of the tail (the loaded session pushes new
        // content past it). More attempts than the original 8 so a slow load under heavy restore load still clears.
        let mut dismissed = false;
        for _ in 0..15 {
            adapter.send_input(block_id, "\r")?;
            nap(900);
            if !picker_visible(8) {
                dismissed = true;
                break;
            }
        }
        if !dismissed {
            crate::log::warn("Could not confirm the resume picker was dismissed — switch to the tab and pick \"Resume full session as-is\".");
            return Ok(());
        }
    }

    // Sweep for the mobile-app info overlay and Esc it closed. Runs whether we came through the picker or resumed
    // directly; a no-op when absent.
    let mut saw_overlay = false;
    for _ in 0..8 {
        if rc_overlay_visible(20) {
            saw_overlay = true;
            break;
        }
        nap(400);
    }
    if !saw_overlay {
        return Ok(());
    }

    for _ in 0..6 {
        adapter.send_input(block_id, "\x1b")?; // Esc closes the overlay
        nap(500);
        if !rc_overlay_visible(20) {
            return Ok(());
        }
    }
    crate::log::warn("Could not confirm the mobile-app info overlay was dismissed — switch to the tab and press Esc.");
    Ok(())
}

static RESUME_FLAG: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"--resume\b").unwrap());
static LEADING_CLAUDE: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"^claude\s*").unwrap());
static WS_RUN: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"\s+").unwrap());
static SHELL_PROMPT: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"[$%>]\s*\z").unwrap());

/// Open a tab running Claude and return its tab id.
pub fn open_session(opts: &OpenSessionOptions) -> Result<String> {
    Ok(open_session_reporting(opts)?.tab_id)
}

/// [`open_session`], also reporting what became of Claude's question about another account.
pub fn open_session_reporting(opts: &OpenSessionOptions) -> Result<OpenedSession> {
    open_session_on(require_adapter().as_ref(), opts, &|_| {})
}

/// [`open_session_reporting`] in a given terminal. `on_open` hears of the tab as soon as it exists, before Claude's
/// startup questions are answered: a caller opening many keeps them in order that way and waits for them together.
pub fn open_session_on(adapter: &dyn TerminalAdapter, opts: &OpenSessionOptions, on_open: &dyn Fn(&NewBlock)) -> Result<OpenedSession> {
    let tab_name = opts.tab_name.as_str();
    let claude_cmd = opts.claude_cmd.as_str();
    let tail_delay_ms = opts.tail_delay_ms.unwrap_or(2000);
    // Resuming an existing session can pop the "Resume from summary / full session" picker, which blocks the tab
    // until answered — auto-advance it.
    let is_resume = RESUME_FLAG.is_match(claude_cmd);
    let mut account = AccountAnswer::NotAsked;
    // `resolve(dir.replace(/^~/, homedir()))`: any leading `~`, as the TS has it.
    let dir = match opts.dir.strip_prefix('~') {
        Some(rest) => resolve_path(&format!("{}{rest}", home_dir().to_string_lossy())),
        None => resolve_path(&opts.dir),
    };

    if !std::path::Path::new(&dir).exists() {
        bail!("Directory does not exist: {dir}");
    }

    let config = load_config();

    // Optional per-phase timing diagnostics (CCTABS_TIMING=1). Helps profile where the per-tab cost goes during a
    // large `restore`.
    let timing = std::env::var("CCTABS_TIMING").is_ok_and(|v| !v.is_empty());
    let t_phase = std::cell::Cell::new(Instant::now());
    let mark = |label: &str| {
        if !timing {
            return;
        }
        let now = Instant::now();
        crate::log::log(format!("    ⏱ {tab_name} {label}: {}ms", now.duration_since(t_phase.get()).as_millis()));
        t_phase.set(now);
    };

    let extra_flags = config.claude.flags.iter().map(|f| shell_quote_arg(f)).collect::<Vec<_>>().join(" ");
    let extra_part = if extra_flags.is_empty() { String::new() } else { format!(" {extra_flags}") };
    // `tab_name` is used verbatim for both the tab title and `--name`. Any configured `defaults.prefix` is already
    // baked in by the minting command (`new`/`resume`/`fork`); `restore`/`import` pass the session's existing
    // recorded name and must NOT be re-prefixed, so the prefix lives there, not here.
    let name_part = if claude_cmd.contains("--resume") { String::new() } else { format!(" --name {}", json_str(tab_name)) };
    let model_part = match opts.model_override.as_deref().filter(|m| !m.is_empty()) {
        Some(m) => format!(" --model {}", json_str(m)),
        None => String::new(),
    };
    let claude_rest = LEADING_CLAUDE.replace(claude_cmd, "");

    // Fast path: adapters that can launch a command in a fresh tab and return its id directly (Tabby's plugin) skip
    // the newTab → waitForNewBlock → rename → wait-for-shell-prompt dance entirely. We run claude inside a login
    // *interactive* shell so the user's profile (PATH, nvm, pyenv, …) is sourced — claude and its npx-based MCP
    // servers need it. When claude exits we hand control to a fresh interactive login shell (`; exec $SHELL -l -i`)
    // rather than `exec`-ing claude as the tab's pid: an exec'd claude leaves the tab dead at "[process completed]" —
    // a hung tab with no prompt — the moment you quit claude or Ctrl-C out of it. `;` (not `&&`) so the shell appears
    // even when claude exits non-zero or via signal, and the launch shell's own `-i` keeps it alive through the
    // SIGINT that interrupts claude.
    //
    // Why both -l and -i: `-l -c` alone is a non-interactive login shell, which sources `~/.zprofile` (path_helper →
    // /opt/homebrew/bin etc.) but NOT `~/.zshrc`. Users who add tooling to PATH from `.zshrc` (the macOS convention
    // for things like ~/.local/bin, pnpm/npm-global, mise/asdf shims) end up with "command not found: claude" in the
    // spawned tab. Adding `-i` makes zsh source `.zshrc` even with `-c`, matching what an interactive Terminal/Tabby
    // tab would see. Same logic applies to bash (`-l -i -c` sources both ~/.profile and ~/.bashrc on Linux).
    //
    // Resolve colour support up front so the colour can ride along with the create and the tab never renders
    // uncoloured first. An older plugin drops an unknown `color` field without complaint, so the probe is what turns
    // that silent no-op into one warning — see supports_tab_color().
    let color: Option<Option<String>> = match &opts.color {
        Some(c) if supports_tab_color(adapter) => Some(c.clone()),
        _ => None,
    };

    if adapter.implements(crate::core::adapter::AdapterMethod::OpenTabDirect) {
        // The shell is resolved rather than assumed: on Windows `SHELL` is either unset (in a Tabby tab) or
        // PowerShell (over SSH), and handing either of those a POSIX launch line opens a tab containing nothing but
        // parse errors while this command reports success. See resolve_tab_shell().
        let shell = resolve_tab_shell();
        let env_prefix = env_prefix_for(&shell, opts.env_vars.as_deref().unwrap_or(&[]));
        let claude_core = WS_RUN
            .replace_all(&format!("claude{extra_part} {claude_rest}{name_part}{model_part}"), " ")
            .trim()
            .to_string();

        let mut line = format!("{env_prefix}{claude_core}");
        if shell.posix && reports_resume(adapter) {
            line = watched_line(&self_exe(), &shell, &line);
        }
        let open = adapter.open_tab_direct(&OpenTabOpts {
            cwd: dir.clone(),
            title: tab_name.to_string(),
            command: shell.command.clone(),
            args: tab_launch_argv(&shell, &line),
            after_active: opts.after_active,
            color: color.clone(),
            background: opts.background,
            workspace: opts.workspace.clone(),
        });
        if let Some(open) = open {
            let nb = open?;
            on_open(&nb);
            mark("openTabDirect");

            if is_resume {
                confirm_resume_picker(adapter, &nb.block_id, &ResumePickerDeps { dir: Some(dir.clone()), ..Default::default() })?;
                mark("resumePicker");
                account = settle_account_question(adapter, &nb.block_id, tab_name, opts.continue_in_other_account)?;
                mark("accountQuestion");
            }

            if let Some(f) = opts.initial_prompt_file.as_deref() {
                send_initial_prompt(adapter, &nb.block_id, f)?;
            }

            adapter.close_socket();
            return Ok(OpenedSession { tab_id: nb.tab_id, account });
        }
    }

    let mut focus_window_id: Option<String> = None;

    if let Some(q) = opts.workspace_query.as_deref().filter(|q| !q.is_empty()) {
        let all = adapter.get_all_data()?;
        let matches = adapter.resolve_workspace(&all.workspaces, q);
        let Some(first) = matches.first() else {
            bail!("No workspace matching '{q}'");
        };
        if first.window_id.is_empty() {
            bail!("Workspace '{}' has no open window", first.data.name);
        }
        focus_window_id = Some(first.window_id.clone());
        crate::log::info(format!("Workspace: {}", first.data.name));
    }

    let before_ids: HashSet<String> =
        adapter.blocks_list()?.into_iter().filter(|b| b.view == "term").map(|b| b.blockid).collect();
    mark("beforeIds");

    adapter.new_tab(focus_window_id.as_deref())?;
    mark("newTab");

    let result = adapter.wait_for_new_block(&before_ids, 15_000)?.ok_or_else(|| anyhow!("Timed out waiting for new terminal block"))?;
    mark("waitForNewBlock");

    let block_id = result.block_id;
    let tab_id = result.tab_id;
    adapter.rename_tab(&tab_id, tab_name)?;
    mark("renameTab");

    // Slow path: no create-time colour field, so colour it right after the rename.
    if let Some(c) = &color {
        apply_tab_color(adapter, &tab_id, c.as_deref())?;
        mark("setTabColor");
    }

    // Wait for the shell prompt before sending the cd && claude command. Without this, the input can arrive before
    // the shell is ready and get lost. Match common prompt endings: bash ($), zsh (%), fish/other (>)
    if wait_for_scrollback_match(adapter, &block_id, &|s| SHELL_PROMPT.is_match(s), "shell prompt", 10_000, 250).is_err() {
        bail!("Shell prompt never appeared in new tab — aborting. Check your shell profile (e.g. nvm default alias).");
    }
    mark("shellPrompt");

    let env_prefix = opts.env_vars.as_deref().map(shell_quote_env).unwrap_or_default();
    let cmd = format!("cd {} && {env_prefix}claude{extra_part} {claude_rest}{name_part}{model_part}\r", json_str(&dir));
    adapter.send_input(&block_id, &cmd)?;

    if is_resume {
        confirm_resume_picker(adapter, &block_id, &ResumePickerDeps { dir: Some(dir.clone()), ..Default::default() })?;
        mark("resumePicker");
        account = settle_account_question(adapter, &block_id, tab_name, opts.continue_in_other_account)?;
        mark("accountQuestion");
    }

    if let Some(f) = opts.initial_prompt_file.as_deref() {
        send_initial_prompt(adapter, &block_id, f)?;
    }

    // Wait for the terminal to fully process the new tab before returning, so rapid back-to-back `cctabs new` calls
    // don't race on waitForNewBlock.
    if tail_delay_ms > 0 {
        real_sleep(tail_delay_ms);
    }
    mark("tail");

    adapter.close_socket();

    Ok(OpenedSession { tab_id, account })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::core::session_status::bypass_accept_visible;
    use anyhow::Result;
    use std::collections::HashMap;
    use std::sync::Mutex;

    const DOWN: &str = "\x1b[B";
    const UP: &str = "\x1b[A";
    const ENTER: &str = "\r";
    const ESC: &str = "\x1b";

    // The literal screens each state renders. Whitespace is irrelevant to the detectors (they strip it), but we keep
    // realistic spacing to mirror what Tabby's scrollback actually returns.
    fn screens(state: &str) -> String {
        match state {
            "picker" => "❯ 1. Resume from summary (recommended)\n  2. Resume full session as-is\n  3. Don't ask me again".into(),
            "rcOverlay" => "Continue coding in the Claude mobile app or https://claude.ai/code/abc123 — d to disconnect · space for QR · Enter/Esc to close".into(),
            "clean" => "❯ Try \"edit a file\"                        auto mode".into(),
            _ => String::new(),
        }
    }

    fn no_sleep(_: u64) {}
    const NO_SLEEP: Option<&dyn Fn(u64)> = Some(&no_sleep);

    /// A fake tab: a screen function over mutable state, and a key handler. `screen` is the stream (scrollback);
    /// `screen_text` is the optional rendered screen.
    struct Fake<S: Send> {
        state: Mutex<S>,
        inputs: Mutex<Vec<String>>,
        scrollback: Box<dyn Fn(&S) -> String + Send + Sync>,
        screen_text: Option<Box<dyn Fn(&S) -> Option<String> + Send + Sync>>,
        on_input: Box<dyn Fn(&mut S, &str) + Send + Sync>,
    }

    impl<S: Send> TerminalAdapter for Fake<S> {
        fn scrollback(&self, _: &str, _: usize) -> String {
            (self.scrollback)(&self.state.lock().unwrap())
        }
        fn screen_text(&self, _: &str) -> Option<Option<String>> {
            self.screen_text.as_ref().map(|f| f(&self.state.lock().unwrap()))
        }
        fn send_input(&self, _: &str, t: &str) -> Result<serde_json::Value> {
            self.inputs.lock().unwrap().push(t.to_string());
            (self.on_input)(&mut self.state.lock().unwrap(), t);
            Ok(serde_json::Value::Null)
        }
        fn blocks_list(&self) -> Result<Vec<crate::types::Block>> {
            unimplemented!()
        }
        fn get_all_data(&self) -> Result<crate::types::AllData> {
            unimplemented!()
        }
        fn close_socket(&self) {}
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

    impl<S: Send> Fake<S> {
        fn inputs(&self) -> Vec<String> {
            self.inputs.lock().unwrap().clone()
        }
    }

    fn fake<S: Send>(
        state: S,
        scrollback: impl Fn(&S) -> String + Send + Sync + 'static,
        on_input: impl Fn(&mut S, &str) + Send + Sync + 'static,
    ) -> Fake<S> {
        Fake { state: Mutex::new(state), inputs: Mutex::new(vec![]), scrollback: Box::new(scrollback), screen_text: None, on_input: Box::new(on_input) }
    }

    /// A scriptable mock driven by a tiny state machine. `initial` is the starting screen; `on[state][input]` names
    /// the screen to advance to when that exact input is sent (unmatched inputs leave the state unchanged).
    fn mock_adapter(initial: &str, on: &[(&str, &str, &str)]) -> Fake<String> {
        let on: Vec<(String, String, String)> = on.iter().map(|(a, b, c)| (a.to_string(), b.to_string(), c.to_string())).collect();
        fake(initial.to_string(), |s| screens(s), move |s, t| {
            if let Some((_, _, next)) = on.iter().find(|(st, i, _)| st == s && i == t) {
                *s = next.clone();
            }
        })
    }

    fn count(v: &[String], x: &str) -> usize {
        v.iter().filter(|i| *i == x).count()
    }
    fn index(v: &[String], x: &str) -> usize {
        v.iter().position(|i| i == x).unwrap()
    }
    fn picker(a: &Fake<String>) {
        confirm_resume_picker(a, "b1", &ResumePickerDeps { sleep: NO_SLEEP, ..Default::default() }).unwrap();
    }

    // confirmResumePicker
    #[test]
    fn selects_full_session_then_dismisses_the_follow_up_mobile_app_overlay() {
        // picker --Enter--> session loads showing the RC overlay --Esc--> clean
        let a = mock_adapter("picker", &[("picker", ENTER, "rcOverlay"), ("rcOverlay", ESC, "clean")]);
        picker(&a);
        let inputs = a.inputs();
        // ↓ sent exactly once (never risk landing on option 3).
        assert_eq!(count(&inputs, DOWN), 1);
        assert!(inputs.contains(&ENTER.to_string()));
        assert!(inputs.contains(&ESC.to_string()));
        // ↓ precedes the first Enter (moves highlight to option 2 before confirm).
        assert!(index(&inputs, DOWN) < index(&inputs, ENTER));
        assert_eq!(*a.state.lock().unwrap(), "clean");
    }

    #[test]
    fn handles_a_picker_with_no_follow_up_overlay() {
        let a = mock_adapter("picker", &[("picker", ENTER, "clean")]);
        picker(&a);
        let inputs = a.inputs();
        assert_eq!(count(&inputs, DOWN), 1);
        assert!(inputs.contains(&ENTER.to_string()));
        assert!(!inputs.contains(&ESC.to_string())); // no overlay → nothing to Esc
        assert_eq!(*a.state.lock().unwrap(), "clean");
    }

    #[test]
    fn sends_no_keys_when_the_session_resumes_directly_without_a_picker() {
        // Adaptive early-exit: the loaded footer proves no picker is coming, so we must not press ↓/Enter into a live
        // session (which could corrupt input or, worse, hit option 3 if a picker raced in).
        let a = mock_adapter("clean", &[]);
        picker(&a);
        assert!(a.inputs().is_empty());
    }

    #[test]
    fn dismisses_the_mobile_app_overlay_on_a_direct_resume_no_picker() {
        let a = mock_adapter("rcOverlay", &[("rcOverlay", ESC, "clean")]);
        picker(&a);
        let inputs = a.inputs();
        assert!(!inputs.contains(&DOWN.to_string())); // never touched the picker
        assert!(count(&inputs, ESC) >= 1);
        assert_eq!(*a.state.lock().unwrap(), "clean");
    }

    /// A scriptable mock whose `scrollback` echoes back whatever the last non-clear `send_input` call carried,
    /// optionally clipped — so tests can simulate the front-clipped-send failure mode directly.
    fn echo_adapter(clip_first_n: Vec<usize>) -> Fake<(String, usize)> {
        fake((String::new(), 0usize), |s| s.0.clone(), move |s, t| {
            if t == "\x15" {
                s.0 = String::new();
                return;
            }
            let clip = clip_first_n.get(s.1).copied().unwrap_or(0);
            s.1 += 1;
            s.0 = t.chars().skip(clip).collect();
        })
    }

    const TEXT: &str = "hello from tab-a: do the thing";

    fn send(a: &dyn TerminalAdapter, text: &str, bracketed: bool, attempts: Option<u32>, poll: Option<u32>) -> ConfirmedSendResult {
        send_text_with_confirmation(
            a,
            "b1",
            text,
            ConfirmedSendOptions { sleep: NO_SLEEP, bracketed_paste: bracketed, attempts, poll_count: poll, ..Default::default() },
        )
        .unwrap()
    }

    // sendTextWithConfirmation
    #[test]
    fn confirms_on_the_first_send_when_the_text_lands_intact() {
        let a = echo_adapter(vec![0]);
        let ok = send(&a, TEXT, false, None, None);
        assert!(ok.landed);
        assert_eq!(a.inputs(), vec![TEXT.to_string()]); // no retry needed
    }

    #[test]
    fn detects_a_front_clipped_send_and_retries_until_the_full_text_lands() {
        let a = echo_adapter(vec![10, 0]); // first send drops its front, second lands whole
        let ok = send(&a, TEXT, false, None, None);
        assert!(ok.landed);
        assert_eq!(a.inputs(), vec![TEXT.to_string(), "\x15".into(), TEXT.into()]); // cleared before the re-send, never stacked
    }

    #[test]
    fn wraps_the_payload_in_bracketed_paste_markers_when_asked() {
        let a = echo_adapter(vec![0]);
        send(&a, TEXT, true, None, None);
        assert_eq!(a.inputs(), vec![format!("\x1b[200~{TEXT}\x1b[201~")]);
    }

    #[test]
    fn sends_short_text_once_unconfirmed_without_retrying() {
        let a = fake((), |_| String::new(), |_, _| {}); // scrollback never shows anything landed
        let ok = send(&a, "y", false, None, None);
        assert!(ok.landed);
        // Reported as unchecked, so a caller can't present it as verified.
        assert!(ok.unchecked);
        assert_eq!(a.inputs(), vec!["y".to_string()]);
    }

    #[test]
    fn gives_up_and_reports_false_after_exhausting_retries() {
        let a = fake((), |_| String::new(), |_, _| {}); // never lands
        let ok = send(&a, TEXT, false, Some(2), Some(2));
        assert!(!ok.landed);
        assert!(!ok.confirmed);
        assert!(ok.detail.contains("nothing from the text appeared"));
    }

    // A collapsed paste is landed but unconfirmed, and that gap is the point: measured, a 6,892-byte payload
    // delivered COMPLETELY into an idle tab while its chip read "+10 lines", so a short chip cannot be treated as
    // truncation — but nor can the chip's presence be treated as proof of completeness.
    #[test]
    fn reports_a_collapsed_paste_as_landed_without_claiming_it_is_complete() {
        let big = (0..120).map(|i| format!("line {i} of the brief")).collect::<Vec<_>>().join("\n");
        let a = fake((), |_| "[Pasted text #1 +10 lines]".to_string(), |_, _| {});
        let verdict = send(&a, &big, false, Some(1), Some(1));
        assert!(verdict.landed);
        assert!(!verdict.confirmed);
        assert!(verdict.detail.contains("unverified"));
    }

    #[test]
    fn confirms_a_paste_it_can_actually_see_echoed() {
        let a = echo_adapter(vec![0]);
        assert!(send(&a, TEXT, false, None, None).confirmed);
    }

    // ---------------------------------------------------------------------------------------------------------------
    // The folder-trust dialog. Current Claude Code lists "No, exit" FIRST and highlighted, so the old bare-Enter
    // answer quit the session.

    #[derive(Clone, Copy, PartialEq, Debug)]
    enum Outcome {
        Pending,
        Trusted,
        Exited,
    }

    #[derive(Default, Clone, Copy)]
    struct TrustOpts {
        drop_arrows: bool,
        hide_cursor: bool,
        unnumbered: bool,
    }

    /// A trust dialog whose cursor moves with ↓/↑ and which clears on Enter-on-Yes.
    fn trust_adapter(no_first: bool, o: TrustOpts) -> Fake<(usize, Outcome)> {
        let options: Vec<&'static str> =
            if no_first { vec!["No, exit", "Yes, I trust this folder"] } else { vec!["Yes, I trust this folder", "No, exit"] };
        let opts2 = options.clone();
        fake(
            (0usize, Outcome::Pending),
            move |&(cursor, outcome)| match outcome {
                Outcome::Trusted => "⏵⏵ auto mode on (shift+tab to cycle) · ← for agents".into(),
                Outcome::Exited => "me@host ~ %".into(),
                Outcome::Pending => {
                    "Quick safety check: Is this a project you created or one you trust?\n".to_string()
                        + &options
                            .iter()
                            .enumerate()
                            .map(|(i, opt)| {
                                let g = if !o.hide_cursor && i == cursor { "❯" } else { " " };
                                let n = if o.unnumbered { String::new() } else { format!("{}. ", i + 1) };
                                format!("{g} {n}{opt}")
                            })
                            .collect::<Vec<_>>()
                            .join("\n")
                }
            },
            move |s, t| {
                if s.1 != Outcome::Pending {
                    return;
                }
                if t == DOWN && !o.drop_arrows {
                    s.0 = (s.0 + 1).min(opts2.len() - 1);
                }
                if t == UP && !o.drop_arrows {
                    s.0 = s.0.saturating_sub(1);
                }
                if t == ENTER {
                    s.1 = if opts2[s.0].starts_with("Yes") { Outcome::Trusted } else { Outcome::Exited };
                }
            },
        )
    }

    fn answer(a: &dyn TerminalAdapter) -> bool {
        answer_trust_dialog(a, "b", &TrustAnswerOpts { sleep: NO_SLEEP, ..Default::default() }).unwrap()
    }

    // answerTrustDialog
    #[test]
    fn moves_to_yes_before_pressing_enter_when_no_exit_is_first_and_highlighted() {
        let t = trust_adapter(true, TrustOpts::default());
        assert!(answer(&t));
        assert_eq!(t.state.lock().unwrap().1, Outcome::Trusted);
        assert_eq!(t.inputs(), vec![DOWN, ENTER]);
    }

    #[test]
    fn does_the_same_on_the_live_layout_which_draws_no_option_numbers() {
        let t = trust_adapter(true, TrustOpts { unnumbered: true, ..Default::default() });
        assert!(answer(&t));
        assert_eq!(t.state.lock().unwrap().1, Outcome::Trusted);
        assert_eq!(t.inputs(), vec![DOWN, ENTER]);
    }

    #[test]
    fn presses_enter_directly_on_the_older_yes_first_layout() {
        let t = trust_adapter(false, TrustOpts::default());
        assert!(answer(&t));
        assert_eq!(t.state.lock().unwrap().1, Outcome::Trusted);
        assert_eq!(t.inputs(), vec![ENTER]);
    }

    #[test]
    fn never_presses_enter_when_the_down_did_not_visibly_land() {
        let t = trust_adapter(true, TrustOpts { drop_arrows: true, ..Default::default() });
        assert!(!answer(&t));
        assert!(!t.inputs().contains(&ENTER.to_string()));
        assert_eq!(t.state.lock().unwrap().1, Outcome::Pending);
    }

    #[test]
    fn never_presses_enter_when_the_cursor_cannot_be_read_at_all() {
        let t = trust_adapter(true, TrustOpts { hide_cursor: true, ..Default::default() });
        assert!(!answer(&t));
        assert!(t.inputs().is_empty());
    }

    // dialogs read off the screen (Windows)
    #[test]
    fn answers_the_trust_dialog_from_the_screen_when_the_stream_shows_no_cursor() {
        // Windows: ConPTY repaints the dialog in fragments, so the output stream never shows which option is
        // highlighted, and the dialog was left open. The screen shows it.
        const OPTIONS: [&str; 2] = ["No, exit", "Yes, I trust this folder"];
        fn body(&(cursor, outcome): &(usize, Outcome), glyph: bool) -> String {
            if outcome == Outcome::Trusted {
                return "⏵⏵ auto mode on (shift+tab to cycle) · ← for agents".into();
            }
            "Quick safety check: Is this a project you created or one you trust?\n".to_string()
                + &OPTIONS
                    .iter()
                    .enumerate()
                    .map(|(i, o)| format!("{} {o}", if glyph && i == cursor { "❯" } else { " " }))
                    .collect::<Vec<_>>()
                    .join("\n")
        }
        let mut a = fake((0usize, Outcome::Pending), |s| body(s, false), |s, t| {
            if t == DOWN {
                s.0 = (s.0 + 1).min(1);
            }
            if t == ENTER {
                s.1 = if OPTIONS[s.0].starts_with("Yes") { Outcome::Trusted } else { Outcome::Exited };
            }
        });
        a.screen_text = Some(Box::new(|s| Some(body(s, true))));
        assert!(answer(&a));
        assert_eq!(a.state.lock().unwrap().1, Outcome::Trusted);
        assert_eq!(a.inputs(), vec![DOWN, ENTER]);
    }

    #[test]
    fn read_tab_prefers_the_screen_and_falls_back_to_the_stream() {
        let mut a = fake((), |_| "stream".to_string(), |_, _| {});
        a.screen_text = Some(Box::new(|_| Some("screen".to_string())));
        assert_eq!(read_tab(&a, "b", 10), "screen");
        let mut old = fake((), |_| "stream".to_string(), |_, _| {});
        old.screen_text = Some(Box::new(|_| None));
        assert_eq!(read_tab(&old, "b", 10), "stream");
        let none = fake((), |_| "stream".to_string(), |_, _| {});
        assert_eq!(read_tab(&none, "b", 10), "stream");
    }

    // the Bypass Permissions acceptance
    const BYPASS: &str = "WARNING: Claude Code running in Bypass Permissions mode\n\
        By proceeding, you accept all responsibility for actions taken while running in Bypass Permissions mode.\n\
        ❯ No, exit\n  Yes, I accept\nEnter to confirm · Esc to cancel";

    #[test]
    fn bypass_is_recognised() {
        assert!(bypass_accept_visible(BYPASS));
        assert!(!bypass_accept_visible("❯ Try \"edit a file\"   auto mode"));
    }

    #[test]
    fn bypass_is_never_answered_clear_startup_dialogs_types_nothing_and_reports_it_open() {
        let a = fake((), |_| BYPASS.to_string(), |_, _| {});
        assert!(!clear_startup_dialogs(&a, "b", &StartupDialogOpts { trusted: true, sleep: NO_SLEEP, dir: None }).unwrap());
        assert!(a.inputs().is_empty());
    }

    // trust, then the bypass acceptance (a fresh machine)
    #[test]
    fn answers_trust_then_stops_at_bypass_with_a_message_about_bypass_claude_left_running() {
        // state: (bypass stage?, cursor)
        let a = fake(
            (false, 0usize),
            |&(bypass, cursor)| {
                if !bypass {
                    format!(
                        "Quick safety check\n{} No, exit\n{} Yes, I trust this folder",
                        if cursor == 0 { "❯" } else { " " },
                        if cursor == 1 { "❯" } else { " " }
                    )
                } else {
                    "WARNING: Claude Code running in Bypass Permissions mode\n❯ No, exit\n  Yes, I accept".into()
                }
            },
            |s, t| {
                if !s.0 && t == DOWN {
                    s.1 = 1;
                }
                if !s.0 && t == ENTER && s.1 == 1 {
                    s.0 = true;
                }
            },
        );
        assert!(!clear_startup_dialogs(&a, "b", &StartupDialogOpts { trusted: true, sleep: NO_SLEEP, dir: None }).unwrap());
        assert!(a.state.lock().unwrap().0);
        assert_eq!(a.inputs(), vec![DOWN, ENTER]); // nothing typed at the bypass dialog
    }

    #[test]
    fn shell_quote_env_matches_json_quoting() {
        assert_eq!(shell_quote_env(&[]), "");
        assert_eq!(shell_quote_env(&[("A".into(), "x y".into()), ("B".into(), "\"q\"".into())]), "A=\"x y\" B=\"\\\"q\\\"\" ");
    }
}
