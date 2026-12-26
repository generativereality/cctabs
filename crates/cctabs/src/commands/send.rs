//! Port of `src/commands/send.ts`: `cctabs send <tab> [text]` — send input to a tab or block (text arg, `--file`,
//! `--path`, or stdin pipe).
//!
//! The positionals are read from the raw argv (`ctx.raw`) with `core::send_argv`, not from the parser's
//! `positionals`: the walker joins everything after a bare `--` back into ONE text with single spaces, where the parser
//! keeps those tokens apart in `ctx.rest`. So `cctabs send tab -- --push` sends `--push` and
//! `cctabs send tab "fix the -- thing"` sends `fix the -- thing`, as the TS did.

use std::io::Read;
use std::thread::sleep;
use std::time::{Duration, Instant};

use crate::cli::{Arg, Command, Ctx};
use crate::core::adapter::{require_adapter, PromptDelivery, TerminalAdapter};
use crate::core::claude_procs::read_process_table;
use crate::core::codex::Engine;
use crate::core::codex_history::codex_user_messages;
use crate::core::codex_sessions::read_codex_sessions;
use crate::core::config_dirs::{resolve_path, ConfigDirScope};
use crate::core::draft_guard::{
    clear_own_text, draft_preview, submit_and_confirm, wait_out_draft, DraftGuardResult, SubmitOpts, SubmitResult,
    WaitOutDraftOpts, DRAFT_WAIT_SECONDS,
};
use crate::core::input_draft::DraftState;
use crate::core::open_session::{read_tab, send_text_with_confirmation, ConfirmedSendOptions};
use crate::core::paste_confirm::{judge_delivery, DeliveryVerdict};
use crate::core::send_argv::{enter_disabled_by_value, send_argv_from_raw};
use crate::core::session::{reset_title_index_cache, resolve_tab_session};
use crate::core::session_status::{classify_terminal_buffer, prompt_is_ready};
use crate::core::suspend_ops::{report_wake, revive_dormant, suspended_tabs_in, wake_suspended_tab, WakeTarget};
use crate::core::tab_agent::{tab_agent, TabAgent};
use crate::core::tab_gone::gone_tabs;
use crate::core::tab_session::{exact_tab_session, live_tab_session, proc_tabs_of};
use crate::core::tab_target::{resolve_tab_target, TabTargetResult};
use crate::core::transcript::{locate_transcript_file, read_user_messages};
use crate::log;
use crate::types::SessionStatus;

/// Re-exported so `send`'s callers keep one import site for the handoff contract, which lives in core/ because
/// `new --path` shares it.
pub use crate::core::handoff::build_path_handoff;

/// Payload size above which sending into a busy tab is refused outright.
///
/// Short replies are the whole point of sending into an active tab — `yes` to a tool call, `2` to a picker — and
/// refusing those would break the flow this command exists for. A multi-kilobyte brief is a different act, and pushing
/// one into a tab mid-turn is what produced the measured clipping. So the guard is on size, not merely on busyness.
pub const CLIP_RISK_BYTES: usize = 1024;

pub const COMMAND: Command = Command {
    name: "send",
    description: "Send input to a tab or block (text arg, --file, --path, or stdin pipe)",
    args: &[
        Arg::positional("target", "Tab name, tab ID prefix, or block ID prefix"),
        Arg::string("file", "Read the text to send from a file").short('f'),
        Arg::string("path", "Hand the tab this file PATH and let the receiving session read it, instead of pasting the contents. The robust way to deliver anything large: only the path crosses the prompt line, so there is no truncation surface. Note the receiving session then READS the file, so its transcript will contain the contents as a tool result — that is the handoff working, not a paste.").short('p'),
        Arg::boolean("submit", "Send Enter only, submitting whatever is already parked in the tab's input box. Explicit alternative to guessing at an empty send."),
        Arg::boolean("enter", "Press Enter after the text (default). --no-enter leaves it in the input box unsent.").short('e').negatable(),
        Arg::boolean("force", "Send even when the target has a turn in flight. Without this, payloads over 1024 bytes are refused for a busy tab, because that is when text gets silently clipped."),
        Arg::boolean("no-confirm", "Skip the did-it-land check and report only that the bytes were handed over. Faster, and honest about knowing less."),
        Arg::boolean("verify", "After submitting, read the target session's own transcript and check that what it RECEIVED matches what was sent, front and tail. The only reliable completeness check: a collapsed paste chip cannot be read for it. Fails loudly on a mismatch."),
        Arg::number("verify-timeout", "Seconds to wait for the target to record the message when using --verify (default: 30)"),
        Arg::boolean("allow-draft", "Type even when the input box already holds an unsent draft (someone half-way through writing). Without this, send waits for the box to clear, then refuses — because the text would be appended to the draft and submitted with it."),
        Arg::number("draft-wait", "Seconds to wait for an unsent draft to clear, re-checking on a backoff, before refusing (default: 60). 0 refuses at once."),
        Arg::boolean("wait-for-prompt", "Poll the buffer until a ready prompt is visible before sending — a shell prompt ($, %, >) or a ready Claude TUI (❯ input line / \"auto mode\" footer). Useful for freshly-spawned tabs.").short('w'),
        Arg::number("wait-timeout", "Timeout in seconds for --wait-for-prompt (default: 10)"),
    ],
    run,
};

fn ms(n: u64) {
    sleep(Duration::from_millis(n));
}

/// `s.slice(0, 8)`.
fn short8(s: &str) -> String {
    s.chars().take(8).collect()
}

/// JS `s.length`: UTF-16 code units.
fn len16(s: &str) -> usize {
    s.encode_utf16().count()
}

/// JS `s.slice(0, n)` on UTF-16 units.
fn slice16(s: &str, n: usize) -> String {
    let units: Vec<u16> = s.encode_utf16().take(n).collect();
    String::from_utf16_lossy(&units)
}

fn secs_ms(sec: f64) -> u64 {
    if sec <= 0.0 || sec.is_nan() {
        0
    } else {
        (sec * 1000.0) as u64
    }
}

/// `Math.round(ms / 1000)`.
fn round_secs(ms: u64) -> u64 {
    (ms as f64 / 1000.0).round() as u64
}

fn read_stdin() -> String {
    let mut buf = Vec::new();
    let _ = std::io::stdin().read_to_end(&mut buf);
    String::from_utf8_lossy(&buf).into_owned()
}

/// JS truthiness of a JSON value.
fn truthy(v: &serde_json::Value) -> bool {
    match v {
        serde_json::Value::Null => false,
        serde_json::Value::Bool(b) => *b,
        serde_json::Value::Number(n) => n.as_f64().is_some_and(|f| f != 0.0),
        serde_json::Value::String(s) => !s.is_empty(),
        _ => true,
    }
}

/// Report a usage failure and exit, before any terminal has been touched.
fn adapterless_exit(message: String) -> ! {
    log::fail(message)
}

/// `consola.error(m)` after closing the socket, then exit 1.
fn close_and_fail(adapter: &dyn TerminalAdapter, message: String) -> ! {
    adapter.close_socket();
    log::fail(message)
}

/// The inline text's escapes: a literal `\n` or `\r` becomes CR, a literal `\t` a tab.
fn unescape_inline(text: &str) -> String {
    text.replace("\\n", "\r").replace("\\r", "\r").replace("\\t", "\t")
}

/// The preview printed in the result line.
fn label_for(raw_text: &str, send_enter: bool) -> String {
    if raw_text.is_empty() {
        return "⏎".to_string();
    }
    let preview = slice16(raw_text, 80).replace('\n', "↵").replace('\t', "→");
    format!(
        "{}{}{}",
        serde_json::to_string(&preview).unwrap_or_default(),
        if len16(raw_text) > 80 { "…" } else { "" },
        if send_enter { " ⏎" } else { "" }
    )
}

fn run(ctx: &Ctx) -> anyhow::Result<()> {
    // Positionals come from the RAW command line, not from the option parser: the walker joins the text after `--`
    // into one message. See core/send_argv.rs.
    let raw_argv = &ctx.raw;
    let cli_args = send_argv_from_raw(raw_argv);
    let query = cli_args.target.clone();
    let inline_text = cli_args.text.clone();
    let file_path = ctx.str("file").map(str::to_string);
    let handoff_path = ctx.str("path").map(str::to_string);
    let submit_only = ctx.flag("submit");
    let append_enter = if enter_disabled_by_value(raw_argv) { false } else { ctx.bool_opt("enter").unwrap_or(true) };
    let force = ctx.flag("force");
    let skip_confirm = ctx.flag("no-confirm");
    let mut verify = ctx.flag("verify");
    let verify_timeout_sec = ctx.num("verify-timeout").unwrap_or(30.0);
    let wait_for_prompt = ctx.flag("wait-for-prompt");
    let wait_timeout_sec = ctx.num("wait-timeout").unwrap_or(10.0);
    let allow_draft = ctx.flag("allow-draft");
    let draft_wait_sec = ctx.num("draft-wait").unwrap_or(DRAFT_WAIT_SECONDS as f64);

    let Some(query) = query else { log::fail("Usage: cctabs send <tab-or-block> [text]") };

    // Reject contradictory sources up front rather than silently preferring one: "I passed --path and it sent the
    // file contents" is the kind of surprise this command can't afford any more of.
    let mut sources: Vec<&str> = Vec::new();
    if inline_text.is_some() {
        sources.push("inline text");
    }
    if file_path.is_some() {
        sources.push("--file");
    }
    if handoff_path.is_some() {
        sources.push("--path");
    }
    if submit_only {
        sources.push("--submit");
    }
    if sources.len() > 1 {
        log::fail(format!("Pick one text source — {} were all given.", sources.join(", ")));
    }

    // Resolve text source: --submit > inline arg > --path > --file > stdin
    let mut raw_text: String = if submit_only {
        String::new()
    } else if let Some(t) = &inline_text {
        unescape_inline(t)
    } else if let Some(p) = &handoff_path {
        let abs = resolve_path(p);
        if !std::path::Path::new(&abs).exists() {
            log::fail(format!("--path {abs} does not exist. The receiving session would be sent a path to nothing."));
        }
        build_path_handoff(&abs)
    } else if let Some(f) = file_path.as_deref().filter(|f| !f.is_empty()) {
        let bytes = std::fs::read(f).map_err(|e| anyhow::anyhow!("{e}: {f}"))?;
        String::from_utf8_lossy(&bytes).replace('\n', "\r")
    } else {
        read_stdin().replace('\n', "\r")
    };

    // The submit Enter is sent as its OWN event, separate from the body (see the send below). So strip any trailing
    // CR off the body here and track whether to fire an Enter afterwards.
    let mut send_enter = append_enter;
    if raw_text.ends_with('\r') {
        raw_text = raw_text.trim_end_matches('\r').to_string();
        send_enter = true;
    }
    if submit_only {
        send_enter = true;
    }

    // An empty body that nobody asked for is a FAILURE, not a warning.
    //
    // This is the tell the operator spotted: `✔ Sent to 5f3e853e: ⏎` with an empty preview, for a ~900-byte report
    // that arrived nowhere. Pressing Enter and reporting success is the worst possible response to "I ended up with no
    // payload" — it looks like a delivery. An explicit empty is still honoured: `--submit`, or a literal `""`
    // argument, both mean "just submit".
    let explicitly_empty = submit_only || inline_text.as_deref() == Some("") || cli_args.explicit_text;
    if !explicitly_empty && raw_text.is_empty() {
        adapterless_exit(if let Some(f) = &file_path {
            format!("{f} is empty, so there is nothing to send. Pass --submit if you meant to press Enter on a prompt already in the box.")
        } else if let Some(p) = &handoff_path {
            format!("{p} produced no message to send.")
        } else if inline_text.is_none() {
            format!("No text to send: no inline argument, no --file, no --path, and stdin was empty. If your text contains `--`, put it after a `--` terminator: cctabs send {query} -- <your text>")
        } else {
            "Nothing to send.".to_string()
        });
    }

    let adapter = require_adapter();
    let adapter: &dyn TerminalAdapter = adapter.as_ref();
    let data = adapter.get_all_data()?;

    let resolved = resolve_tab_target(adapter, &query, &data.tabs_by_id, &data.tab_order, &data.tab_names)?;
    let target = match resolved {
        TabTargetResult::Ok(t) => t,
        TabTargetResult::Err { message, lines } => {
            adapter.close_socket();
            // Candidates first, the error last: a caller reading only the end of the output must still see that
            // nothing was sent.
            for line in lines.unwrap_or_default() {
                log::log(line);
            }
            log::fail(message);
        }
    };
    let mut block_id = target.block_id.clone();
    let target_tab_id = target.tab_id.clone();
    let tab_name = target.name.clone();
    let tab_cwd = target.cwd.clone();

    let agent = match &target_tab_id {
        Some(tid) => tab_agent(adapter, &data, tid)?,
        None => TabAgent { engine: None, id: None, cwd: String::new() },
    };
    let is_codex = agent.engine == Some(Engine::Codex);
    let codex_session_id = if is_codex { agent.id.clone() } else { None };

    // A suspended target is woken first, and the sender never has to know it was asleep. The wake does not return
    // until Claude is at a ready prompt — past the trust dialog, the resume picker and the rest — because text sent
    // into a tab that is still starting up is silently dropped.
    let mut woken_session_id: Option<String> = None;
    if let Some(tid) = &target_tab_id {
        let rows = read_process_table();
        let susp = suspended_tabs_in(adapter, &data, rows.as_deref()).remove(tid);
        if let Some(susp) = susp {
            let tn = tab_name.clone().unwrap_or_else(|| "undefined".to_string());
            if susp.record.session_id.is_empty() {
                close_and_fail(adapter, format!("\"{tn}\" shows the suspended marker, but cctabs has no record of which session it holds (and no process table to ask). Press Enter in the tab to wake it, then send again."));
            }
            log::info(format!("\"{tn}\" is suspended — waking it first…"));
            let display = tab_name.clone().unwrap_or_else(|| query.clone());
            let mut wt = WakeTarget { block_id: block_id.clone(), tab_id: tid.clone(), name: display.clone(), record: susp.record.clone() };
            if susp.dormant {
                match revive_dormant(adapter, &wt, &data) {
                    Ok(t) => wt = t,
                    Err(err) => close_and_fail(adapter, format!("Could not wake \"{tn}\": {err}")),
                }
            }
            let woke = match wake_suspended_tab(adapter, &wt, None) {
                Ok(w) => w,
                Err(err) => {
                    adapter.close_socket();
                    return Err(err);
                }
            };
            if !woke.ok {
                close_and_fail(adapter, format!("Could not wake \"{tn}\", so nothing was sent: {}", woke.detail));
            }
            report_wake(&display, &woke);
            block_id = wt.block_id.clone();
            woken_session_id = Some(susp.record.session_id.clone());
            // The screen of a tab that has just repainted a whole conversation is the least trustworthy evidence
            // there is, so a message sent on a wake is checked against the session's own transcript by default.
            if !skip_confirm && send_enter && !raw_text.is_empty() {
                verify = true;
            }
        } else if gone_tabs(adapter, &data, rows.as_deref()).gone.contains(tid) {
            let tn = tab_name.clone().unwrap_or_else(|| query.clone());
            close_and_fail(
                adapter,
                format!("NOT SENT to \"{tn}\": its program has ended, and the tab only shows its last screen. Bring it back with `cctabs resume {tn} <dir>`, then send again."),
            );
        }
    }

    if verify && woken_session_id.is_none() && (tab_name.as_deref().unwrap_or("").is_empty() || tab_cwd.as_deref().unwrap_or("").is_empty()) {
        close_and_fail(adapter, "--verify needs a named tab: it reads the target session's transcript, and a bare block has no session to read.".to_string());
    }

    if wait_for_prompt {
        let deadline = Instant::now() + Duration::from_millis(secs_ms(wait_timeout_sec));
        let mut ready = false;
        while Instant::now() < deadline {
            // 20 rows, not 8: Claude renders notices (`Restart to update`) BELOW the input line, and a short window
            // plus a last-line-only test is what made this time out against tabs that were ready.
            let buf = if is_codex { read_tab(adapter, &block_id, 60) } else { adapter.scrollback(&block_id, 20) };
            if prompt_is_ready(&buf) {
                ready = true;
                break;
            }
            ms(250);
        }
        if !ready {
            close_and_fail(adapter, format!("Timed out after {}s waiting for a ready prompt in {}", js_num(wait_timeout_sec), short8(&block_id)));
        }
    }

    // Shown in every refusal below. The tab's name, not just its id, because the refusal is often read by an agent
    // that addressed the tab by name.
    let who = match tab_name.as_deref().filter(|n| !n.is_empty()) {
        Some(n) => format!("\"{n}\" ({})", short8(&block_id)),
        None => short8(&block_id),
    };

    // Don't type into someone's unsent draft. The text would land at the end of it and Enter would submit both — and
    // a retry's Ctrl-U would wipe the draft. `--submit` is exempt: submitting what is parked is its job.
    //
    // Whether the box was seen EMPTY is kept: only then is everything in it after typing ours, and safe to take back
    // if it can't be submitted.
    let mut box_was_empty = false;
    if !raw_text.is_empty() && !allow_draft {
        let short = short8(&block_id);
        let mut on_waiting = |text: &str, total_ms: u64| {
            log::info(format!(
                "{short} has an unsent draft in its input box ({}) — waiting up to {}s for it to clear…",
                draft_preview(text, 60),
                round_secs(total_ms)
            ))
        };
        let guard = wait_out_draft(
            adapter,
            &block_id,
            WaitOutDraftOpts { total_ms: Some(secs_ms(draft_wait_sec)), sleep: None, on_waiting: Some(&mut on_waiting) },
        )?;
        match guard {
            DraftGuardResult::GaveUp { text, waited_ms } => close_and_fail(
                adapter,
                format!(
                    "NOT SENT to {who}: its input box still holds an unsent draft ({}) after {}s, and typing would append to it and submit both. Send again once it is sent or cleared, wait longer with --draft-wait <sec>, or pass --allow-draft to type into it anyway.",
                    draft_preview(&text, 60),
                    round_secs(waited_ms)
                ),
            ),
            DraftGuardResult::Ok { state, .. } => box_was_empty = matches!(state, DraftState::Empty { .. }),
        }
    }

    // Refuse to push a large payload into a tab with a turn in flight. This is one of the two ways a send gets
    // clipped, and unlike the other it is knowable beforehand.
    if !force && !raw_text.is_empty() {
        let buf = if is_codex { read_tab(adapter, &block_id, 200) } else { adapter.scrollback(&block_id, 200) };
        if classify_terminal_buffer(&buf) == SessionStatus::Active {
            if len16(&raw_text) > CLIP_RISK_BYTES {
                close_and_fail(
                    adapter,
                    format!(
                        "{} has a turn in flight, and {} bytes sent into a busy input handler is how text gets silently clipped. Wait for it to finish, hand it a file with `--path` (no truncation surface), or pass --force if you accept the risk.",
                        short8(&block_id),
                        len16(&raw_text)
                    ),
                );
            }
            log::warn(format!("{} has a turn in flight — sending anyway, as this is short enough to be a reply rather than a brief.", short8(&block_id)));
        }
    }

    let verify_body = verify && send_enter && !raw_text.is_empty();
    if verify_body && agent.engine.is_none() {
        log::fail("Cannot verify an unknown engine; no transcript was selected by name.");
    }
    if verify_body && is_codex && codex_session_id.is_none() {
        log::fail("Cannot verify an unresolved Codex session; wait for its session ID and retry.");
    }
    let codex_baseline = match (&codex_session_id, verify_body) {
        (Some(id), true) => codex_user_messages(id, &read_codex_sessions(None))?.len(),
        _ => 0,
    };

    // Send the body — confirming it actually landed and re-sending if not, since text sent into a not-yet-ready input
    // handler can be silently lost, front first, or arrive as a fraction of itself behind a paste chip that looks
    // identical to a complete one (see send_text_with_confirmation) — then the submit Enter as a SEPARATE event. A
    // Claude TUI treats a "text + \r" burst as one paste and absorbs the \r as a newline in the input box instead of
    // submitting; a lone \r a beat later lands as a real Enter keypress. (Harmless for a plain shell — same as typing
    // then pressing return.)
    let mut landed = true;
    let mut confirmed = false;
    let mut unchecked = skip_confirm;
    let mut detail = "not checked (--no-confirm)".to_string();

    // The backend's own delivery, when it has one for this tab (Orca, for a pane it knows runs an agent): it
    // bracket-pastes the text and reports whether the turn started, which is the question the fingerprint loop below
    // and submit_and_confirm only answer indirectly. `None` means it typed nothing and the keystroke path runs as
    // before.
    let mut native: Option<PromptDelivery> = None;
    if !raw_text.is_empty() && send_enter && !skip_confirm {
        if let Some(r) = adapter.submit_prompt(&block_id, &raw_text, None) {
            native = r?;
            if let Some(n) = &native {
                if !n.accepted {
                    close_and_fail(adapter, format!("NOT SENT to {who}: {}", n.detail));
                }
                confirmed = n.observed && n.submitted;
                unchecked = !n.observed;
                detail = n.detail.clone();
            }
        }
    }

    if !raw_text.is_empty() && native.is_none() {
        if skip_confirm {
            adapter.send_input(&block_id, &raw_text)?;
        } else {
            let result = send_text_with_confirmation(adapter, &block_id, &raw_text, ConfirmedSendOptions::default())?;
            landed = result.landed;
            confirmed = result.confirmed;
            unchecked = result.unchecked;
            detail = result.detail;
        }
    }

    // A body that did not land must NOT be submitted. Pressing Enter now would send whatever fraction arrived as
    // though it were the whole message, and a truncated brief reads as a complete one to whoever receives it — which
    // is exactly the failure being fixed, with the retry moved one step later.
    //
    // Nor may it be LEFT there, when the box was empty before this send typed: text abandoned in a box is
    // indistinguishable from someone's draft, and every later send to the tab refuses on it (see take_back).
    if !landed {
        let fate = take_back(adapter, &block_id, box_was_empty)?;
        close_and_fail(
            adapter,
            format!(
                "NOT SENT to {who}: delivery could not be confirmed ({detail}), so it was not submitted — a partial message looks like a whole one. {fate} For anything large, `cctabs send {query} --path <file>` avoids the prompt line entirely."
            ),
        );
    }

    // The submit. Checked, not assumed: an Enter can be swallowed, and a send that typed its text, lost its Enter and
    // printed ✔ is how one tab's message came to block another tab's input box for hours (2026-10-17).
    let mut submit_unchecked = false;
    if let Some(n) = &native {
        if n.observed && !n.submitted {
            // Accepted, watched, and no turn started within the wait: the text may be sitting in the box. Say so
            // rather than print a success.
            close_and_fail(adapter, format!("{who}: the text was accepted but no turn was seen to start ({}). Check the tab before re-sending — it may be in the input box.", n.detail));
        }
    }
    if send_enter && native.is_none() {
        // 350ms, not 200: Codex swallows an Enter that follows the text by less than ~300ms (measured by
        // codex-support, 2026-10-15). Claude is unaffected.
        if !raw_text.is_empty() {
            ms(350);
        }
        if skip_confirm {
            let resp = adapter.send_input(&block_id, "\r")?;
            if let Some(err) = resp.get("error").filter(|e| truthy(e)) {
                let shown = match err {
                    serde_json::Value::String(s) => s.clone(),
                    other => other.to_string(),
                };
                close_and_fail(adapter, format!("NOT SENT to {who}: Enter could not be delivered: {shown}"));
            }
        } else {
            match submit_and_confirm(adapter, &block_id, SubmitOpts::default())? {
                SubmitResult::NotSubmitted { text, enters } => {
                    let fate = if !raw_text.is_empty() {
                        take_back(adapter, &block_id, box_was_empty)?
                    } else {
                        "What was parked in the box is still there.".to_string()
                    };
                    close_and_fail(
                        adapter,
                        format!(
                            "NOT SENT to {who}: the text was typed, but {enters} Enter presses did not submit it ({} is still in its input box). {fate}",
                            draft_preview(&text, 60)
                        ),
                    );
                }
                SubmitResult::Submitted { checked, enters } => {
                    submit_unchecked = !checked;
                    if enters > 1 {
                        detail = format!("{detail}; Enter took {enters} presses");
                    }
                }
            }
        }
    }
    adapter.close_socket();

    let label = label_for(&raw_text, send_enter);
    let short = short8(&block_id);

    // --verify: ask the RECEIVING session what it got. The screen cannot answer this for a collapsed paste (see
    // paste_confirm.rs), and the transcript can — it records the user message as received, so the payload's front and
    // tail are checkable against ground truth.
    if verify && !raw_text.is_empty() && send_enter {
        // The running Claude's own session, for a tab the title search can't place (renamed after Claude started).
        // Asked once: it doesn't change.
        let live_id = match (&woken_session_id, &target_tab_id) {
            (Some(w), _) => Some(w.clone()),
            (None, Some(tid)) if codex_session_id.is_none() => {
                let rows = read_process_table();
                live_tab_session(tid, &proc_tabs_of(&data), rows.as_deref()).map(|s| s.id)
            }
            _ => None,
        };
        // The running Claude's own record, over a title that another tab of the same name may share.
        let exact_id = match (&woken_session_id, &target_tab_id) {
            (None, Some(tid)) if codex_session_id.is_none() => {
                exact_tab_session(tid, &proc_tabs_of(&data), read_process_table().as_deref())
            }
            _ => None,
        };
        let outcome = verify_delivered(
            tab_name.as_deref().unwrap_or(&query),
            tab_cwd.as_deref().unwrap_or(""),
            &raw_text,
            verify_timeout_sec,
            woken_session_id.as_deref().or(exact_id.as_deref()),
            codex_session_id.as_deref(),
            codex_baseline,
            live_id.as_deref(),
        );
        if !outcome.delivered {
            log::fail(format!("Sent to {short}, but delivery does NOT check out: {}", outcome.detail));
        }
        log::success(format!("Sent to {short} and verified: {}", outcome.detail));
        return Ok(());
    }
    if verify && !raw_text.is_empty() && !send_enter {
        log::warn("--verify has nothing to check without a submit: the message is only recorded once the turn starts.");
    }

    // "Sent", "landed", and "verified to have arrived whole" are three different claims. They used to be one ✔ line,
    // which is how a partial delivery came to look like a success.
    if raw_text.is_empty() {
        // Named, not shown as an empty preview. An empty preview after a ✔ was the tell that a ~900-byte payload had
        // been eaten by the arg parser, so that shape must never appear for anything but a deliberate bare Enter.
        log::success(format!("Submitted Enter only (no body) to {short}"));
    } else if unchecked {
        log::info(format!("Sent to {short} (unconfirmed — {detail}): {label}"));
    } else if submit_unchecked && send_enter {
        log::info(format!("Sent to {short} (submit unconfirmed — the input box could not be read after Enter): {label}"));
    } else if !confirmed {
        log::warn(format!("Sent to {short} — arrived, but completeness UNVERIFIED: {detail}. {label}"));
    } else if let Some(n) = &native {
        log::success(format!("Sent to {short} ({}): {label}", n.detail));
    } else {
        log::success(format!("Sent to {short}: {label}"));
    }
    Ok(())
}

/// JS `String(n)` for a number of seconds.
fn js_num(n: f64) -> String {
    if n.fract() == 0.0 && n.abs() < 1e15 {
        format!("{}", n as i64)
    } else {
        n.to_string()
    }
}

/// Take back text this send typed and could not submit, and say what became of it, as the tail of the refusal
/// message.
///
/// Leaving it was the old behaviour ("left in the box for you to inspect"), and it is a trap in a fleet: the next
/// agent to send there finds what looks like a human's half-written draft, and refuses — correctly, by its lights —
/// for as long as the text sits there. Only cleared when the box was seen empty before typing; otherwise someone's
/// draft is in there too, and it stays.
fn take_back(adapter: &dyn TerminalAdapter, block_id: &str, box_was_empty: bool) -> anyhow::Result<String> {
    if !box_was_empty {
        return Ok("The text was left in the input box, which also held text before this send (ctrl+u in the tab clears it).".to_string());
    }
    Ok(if clear_own_text(adapter, block_id, None)? {
        "It was cleared from the input box, so it is not left there looking like a draft. Send again.".to_string()
    } else {
        "Clearing it from the input box failed too, so it is still there: clear it in the tab (ctrl+u) before sending again.".to_string()
    })
}

/// Poll the target's transcript until it records the message, then compare.
///
/// Everything here retries until the deadline, including finding the session. Resolving it once up front was a real
/// defect: a freshly spawned tab has no transcript on disk for a second or two, so `--verify` failed instantly with
/// "no session resolved for tab" against a tab that was perfectly fine and about to record the message. The title
/// index is dropped each round for the same reason — it is cached per process, and the session we are waiting for is
/// precisely the one that appears after the cache was built. (A read error in a round is retried too.)
///
/// A timeout is reported as a failed verification rather than a pass, because "I could not check" must not read as
/// "it arrived".
#[allow(clippy::too_many_arguments)]
fn verify_delivered(
    tab_name: &str,
    tab_cwd: &str,
    payload: &str,
    timeout_sec: f64,
    // Known session id (a woken suspended tab, or the running Claude's own record) — skips the by-title lookup.
    known_session_id: Option<&str>,
    codex_session_id: Option<&str>,
    codex_baseline: usize,
    // The running Claude's session, used when the by-title lookup finds none.
    live_session_id: Option<&str>,
) -> DeliveryVerdict {
    let deadline = Instant::now() + Duration::from_millis(secs_ms(timeout_sec));
    let mut last = judge_delivery(payload, None);
    let mut saw_session = false;

    while Instant::now() < deadline {
        ms(1000);

        if let Some(cid) = codex_session_id {
            saw_session = true;
            let Ok(msgs) = codex_user_messages(cid, &read_codex_sessions(None)) else { continue };
            let tail: Vec<String> = msgs.into_iter().skip(codex_baseline).collect();
            last = judge_delivery(payload, Some(&tail));
            if last.delivered {
                return last;
            }
            continue;
        }

        reset_title_index_cache();
        let session_id: Option<String> = match known_session_id {
            Some(k) => Some(k.to_string()),
            None => resolve_tab_session(tab_cwd, tab_name, &ConfigDirScope::All)
                .ok()
                .flatten()
                .map(|s| s.id)
                .or_else(|| live_session_id.map(str::to_string)),
        };
        let Some(session_id) = session_id else { continue };
        saw_session = true;

        let Some(located) = locate_transcript_file(&session_id, &ConfigDirScope::All).ok().flatten() else { continue };
        // A transcript being appended to mid-read; try again.
        let Ok(messages) = read_user_messages(&located.file) else { continue };
        last = judge_delivery(payload, Some(&messages));
        if last.delivered {
            return last;
        }
    }

    if !saw_session {
        return DeliveryVerdict {
            delivered: false,
            detail: format!(
                "no session for tab \"{tab_name}\" in {tab_cwd} appeared within {}s, so there was no transcript to check",
                js_num(timeout_sec)
            ),
        };
    }
    last
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::cli::{parse, Kind, Parsed};
    use crate::core::send_argv::SEND_VALUE_FLAGS;

    #[test]
    fn handoff_names_the_absolute_path_and_says_the_contents_are_the_message() {
        let msg = build_path_handoff("/Users/x/.cctabs-prompts/brief.txt");
        assert!(msg.contains("/Users/x/.cctabs-prompts/brief.txt"));
        assert!(msg.contains("in full"));
        // Without this the receiving session treats a brief as reading material and summarises it back instead of
        // acting on it.
        assert!(msg.contains("not a document to summarise"));
    }

    // The property that makes --path the robust mode: what crosses the prompt line is bounded by the path length, not
    // by the payload.
    #[test]
    fn handoff_stays_far_below_the_size_where_clipping_was_measured() {
        let msg = build_path_handoff("/Users/someone/a/fairly/deep/path/to/a/brief-file.txt");
        assert!(len16(&msg) < CLIP_RISK_BYTES);
    }

    // send reads its positionals from raw argv (see send_argv.rs); a value option missing from SEND_VALUE_FLAGS has its
    // value read as the message — `--draft-wait 30` would send "30".
    #[test]
    fn every_option_that_takes_a_value_is_skipped_by_the_raw_argv_parser() {
        let value_opts: Vec<_> = COMMAND.args.iter().filter(|a| a.kind != Kind::Boolean && a.kind != Kind::Positional).collect();
        assert!(!value_opts.is_empty());
        for a in value_opts {
            assert!(SEND_VALUE_FLAGS.contains(&format!("--{}", a.name).as_str()), "--{}", a.name);
            if let Some(c) = a.short {
                assert!(SEND_VALUE_FLAGS.contains(&format!("-{c}").as_str()), "-{c}");
            }
        }
    }

    fn argv(v: &[&str]) -> Vec<String> {
        v.iter().map(|s| s.to_string()).collect()
    }

    /// What `run` sends for this argv: the parser must accept it, and the raw walker gives the text.
    fn text_of(v: &[&str]) -> (Option<String>, Option<String>, bool) {
        let ctx = match parse("send", COMMAND.args, &argv(v)) {
            Parsed::Run(c) => c,
            other => panic!("{other:?}"),
        };
        let a = send_argv_from_raw(&ctx.raw);
        (a.target, a.text, a.explicit_text)
    }

    #[test]
    fn text_after_the_terminator_is_delivered_whole() {
        assert_eq!(text_of(&["send", "tab", "--", "--push"]), (Some("tab".into()), Some("--push".into()), true));
        assert_eq!(
            text_of(&["send", "tab", "--no-enter", "--", "--verify", "is", "broken"]),
            (Some("tab".into()), Some("--verify is broken".into()), true)
        );
    }

    #[test]
    fn text_that_contains_dashes_is_text() {
        assert_eq!(text_of(&["send", "tab", "fix the -- thing"]), (Some("tab".into()), Some("fix the -- thing".into()), false));
        assert_eq!(text_of(&["send", "tab", "--push is the flag"]), (Some("tab".into()), Some("--push is the flag".into()), false));
        assert_eq!(text_of(&["send", "tab", "-f", "x.md"]), (Some("tab".into()), None, false));
        assert_eq!(text_of(&["send", "tab", "--draft-wait", "30", "hi"]), (Some("tab".into()), Some("hi".into()), false));
    }

    #[test]
    fn inline_escapes_and_label() {
        assert_eq!(unescape_inline("a\\nb\\tc\\r"), "a\rb\tc\r");
        assert_eq!(label_for("", true), "⏎");
        assert_eq!(label_for("hi", true), "\"hi\" ⏎");
        assert_eq!(label_for("hi", false), "\"hi\"");
        let long = "x".repeat(81);
        assert_eq!(label_for(&long, false), format!("\"{}\"…", "x".repeat(80)));
    }
}
