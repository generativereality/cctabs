//! Port of `src/core/context-usage.ts`.
//!
//! How full a session's context window is, read from its transcript rather than its screen.
//!
//! Both agents write what the next turn will cost into their session file: Claude Code puts the API `usage` on every
//! assistant entry, and Codex writes a `token_count` event carrying `model_context_window`. The last one is the
//! answer, so only the file's tail is read — a long session's transcript runs to tens of megabytes and reading all of
//! it per tab would make a listing slow.
//!
//! `scan_codex_lines` is not `cctabs_core::quota::codex_reading`: that one gives a percentage from the newest
//! `token_count` even when its `info` is still null, where this skips such an event (a test pins it) and reports the
//! token counts.

use std::collections::HashMap;
use std::fs;
use std::io::{Read, Seek, SeekFrom};
use std::sync::LazyLock;

use regex::Regex;
use serde::Serialize;
use serde_json::Value;

use crate::core::claude_procs::{live_session_of, match_tabs_to_claude, registered_session_of, ProcRow, ProcTab};
use crate::core::codex_sessions::{codex_resume_id, match_codex_tabs, CodexSession};
use crate::core::config_dirs::ConfigDirScope;
use crate::core::session::js_slice;
use crate::core::transcript::locate_transcript_file;
use crate::types::AllData;

/// Where `window` came from. `reported`: the session file states it (Codex, or Claude Code's model attachment).
/// `usage`: past 200k, so it can only be the 1M window. `inferred`: the model alone, which cannot tell a 1M-context
/// session from a 200k one (older Claude Code wrote no model attachment).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum WindowSource {
    Reported,
    Usage,
    Inferred,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct ContextUsage {
    /// Tokens the next turn starts from: the last request's input plus its output.
    pub used: u64,
    /// The model's context window, in tokens.
    pub window: u64,
    /// `used / window`, 0–100, rounded.
    pub percent: u64,
    pub window_source: WindowSource,
}

const CLAUDE_DEFAULT_WINDOW: u64 = 200_000;
const CLAUDE_1M_WINDOW: u64 = 1_000_000;
const TAIL_START: u64 = 256 * 1024;
const TAIL_MAX: u64 = 8 * 1024 * 1024;
const HEAD_BYTES: u64 = 256 * 1024;
const IDENTITY_MAX: u64 = 16 * 1024 * 1024;
const CHUNK: u64 = 1024 * 1024;
const LINE_MAX: u64 = 64 * 1024;

static ONE_M_ID: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"(?i)\[1m\]").unwrap());
static ONE_M_NAME: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"(?i)\b1M context\b").unwrap());
static SUFFIX: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"\[[^\]]*\]$").unwrap());

/// The window a Claude model id or marketing name announces.
pub fn claude_window_of(model_id: &str, marketing_name: &str) -> u64 {
    if ONE_M_ID.is_match(model_id) || ONE_M_NAME.is_match(marketing_name) {
        CLAUDE_1M_WINDOW
    } else {
        CLAUDE_DEFAULT_WINDOW
    }
}

fn base_model(id: &str) -> String {
    SUFFIX.replace(id, "").to_string()
}

/// The newest model attachment: `{modelId, marketingName}`.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ModelIdentity {
    pub model_id: String,
    pub marketing_name: String,
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ClaudeScan {
    /// Tokens in context at the last point we could see, if found.
    pub used: Option<u64>,
    /// The model the last assistant entry ran on.
    pub model: Option<String>,
    pub identity: Option<ModelIdentity>,
}

/// JS `String(v)` for the JSON values a transcript holds.
fn js_string(v: &Value) -> String {
    match v {
        Value::String(s) => s.clone(),
        other => other.to_string(),
    }
}

fn truthy(v: Option<&Value>) -> bool {
    match v {
        None | Some(Value::Null) | Some(Value::Bool(false)) => false,
        Some(Value::String(s)) => !s.is_empty(),
        Some(Value::Number(n)) => n.as_f64().is_some_and(|f| f != 0.0),
        Some(_) => true,
    }
}

fn tokens(u: &Value, k: &str) -> u64 {
    u.get(k).and_then(Value::as_f64).map(|f| f as u64).unwrap_or(0)
}

/// Scan transcript lines newest-first for the context size and the model.
///
/// Pure: takes the lines, so it is tested without a file. A compact boundary met before any assistant entry means the
/// conversation was just compacted and nothing has run since — its `postTokens` is then the size.
pub fn scan_claude_lines<S: AsRef<str>>(lines: &[S], mut into: ClaudeScan) -> ClaudeScan {
    for line in lines.iter().rev() {
        let line = line.as_ref();
        if line.is_empty() {
            continue;
        }
        // Cheap prefilter: most lines are tool results and user text.
        let is_assistant = into.used.is_none() && line.contains(r#""type":"assistant""#) && line.contains(r#""usage""#);
        let is_boundary = into.used.is_none() && line.contains(r#""compact_boundary""#);
        let is_model = into.identity.is_none() && line.contains(r#""attachment":{"type":"model""#);
        if !is_assistant && !is_boundary && !is_model {
            continue;
        }
        // The tail's first line is usually cut.
        let Ok(e) = serde_json::from_str::<Value>(line) else { continue };
        let s = |v: Option<&Value>, k: &str| v.and_then(|v| v.get(k)).and_then(Value::as_str).map(str::to_string);
        if is_model {
            let att = e.get("attachment");
            if s(att, "type").as_deref() == Some("model") {
                let identity = att.and_then(|a| a.get("identity"));
                if let Some(model_id) = s(identity, "modelId") {
                    let marketing_name = match identity.and_then(|i| i.get("marketingName")) {
                        None | Some(Value::Null) => String::new(),
                        Some(v) => js_string(v),
                    };
                    into.identity = Some(ModelIdentity { model_id, marketing_name });
                }
            }
        }
        let ty = e.get("type").and_then(Value::as_str);
        if into.used.is_none() && ty == Some("assistant") && !truthy(e.get("isSidechain")) {
            let msg = e.get("message");
            let u = msg.and_then(|m| m.get("usage")).filter(|u| truthy(Some(u)));
            let model = match msg.and_then(|m| m.get("model")) {
                None | Some(Value::Null) => String::new(),
                Some(v) => js_string(v),
            };
            // `<synthetic>` entries (an interrupt, an API error) carry zeroed usage.
            if let Some(u) = u {
                if !model.is_empty() && model != "<synthetic>" {
                    into.used = Some(
                        tokens(u, "input_tokens")
                            + tokens(u, "cache_creation_input_tokens")
                            + tokens(u, "cache_read_input_tokens")
                            + tokens(u, "output_tokens"),
                    );
                    into.model = Some(model);
                }
            }
        } else if into.used.is_none() && ty == Some("system") && e.get("subtype").and_then(Value::as_str) == Some("compact_boundary") {
            if let Some(post) = e.get("compactMetadata").and_then(|m| m.get("postTokens")).and_then(Value::as_f64) {
                into.used = Some(post as u64);
            }
        }
        if into.used.is_some() && into.identity.is_some() {
            break;
        }
    }
    into
}

fn read_bytes(file: &str, start: u64, length: u64) -> std::io::Result<Vec<u8>> {
    let mut f = fs::File::open(file)?;
    f.seek(SeekFrom::Start(start))?;
    let mut buf = Vec::with_capacity(length as usize);
    f.take(length).read_to_end(&mut buf)?;
    Ok(buf)
}

fn read_range(file: &str, start: u64, length: u64) -> std::io::Result<Vec<String>> {
    Ok(String::from_utf8_lossy(&read_bytes(file, start, length)?).split('\n').map(str::to_string).collect())
}

/// The last `bytes` of a file, split into lines.
fn read_tail(file: &str, size: u64, bytes: u64) -> std::io::Result<Vec<String>> {
    let start = size.saturating_sub(bytes);
    read_range(file, start, size - start)
}

const MODEL_MARKER: &[u8] = br#""attachment":{"type":"model""#;

fn last_index_of(hay: &[u8], needle: &[u8]) -> Option<usize> {
    if needle.len() > hay.len() {
        return None;
    }
    (0..=hay.len() - needle.len()).rev().find(|&i| &hay[i..i + needle.len()] == needle)
}

/// The newest model attachment in a file's last `bytes`, found by a byte search so that only its own line is decoded
/// and parsed. Splitting and scanning a 16 MB tail line by line cost ~300 ms over a 43-tab listing.
fn last_model_line(file: &str, size: u64, bytes: u64) -> std::io::Result<Vec<String>> {
    let floor = size.saturating_sub(bytes);
    // Backwards in chunks, stopping at the first hit. A chunk ends where the previous one began plus the marker's
    // length, so a marker split across the boundary is still seen whole.
    let mut end = size;
    while end > floor {
        let start = floor.max(end.saturating_sub(CHUNK));
        let buf = read_bytes(file, start, size.min(end + MODEL_MARKER.len() as u64) - start)?;
        if let Some(at) = last_index_of(&buf, MODEL_MARKER) {
            // Its line starts a little before the marker, possibly in the chunk before this one: re-read a bounded
            // window around it.
            let pos = start + at as u64;
            let win_start = pos.saturating_sub(LINE_MAX);
            let win = read_bytes(file, win_start, size.min(pos + LINE_MAX) - win_start)?;
            let rel = (pos - win_start) as usize;
            let from = win[..=rel.min(win.len().saturating_sub(1))].iter().rposition(|b| *b == b'\n').map(|i| i + 1).unwrap_or(0);
            let to = win[rel.min(win.len())..].iter().position(|b| *b == b'\n').map(|i| i + rel).unwrap_or(win.len());
            return Ok(vec![String::from_utf8_lossy(&win[from..to]).to_string()]);
        }
        end = start;
    }
    Ok(Vec::new())
}

/// Context usage of a Claude Code transcript, or `None` when it has no turn yet or cannot be read.
pub fn claude_context_usage(file: &str) -> Option<ContextUsage> {
    let size = fs::metadata(file).ok()?.len();
    // Grow the tail until the last turn is in it. The model attachment is written at session start and after each
    // compaction, so it is often further back than the last turn: when the tail lacks one, the head has the first.
    let mut bytes = TAIL_START;
    let mut scan;
    loop {
        scan = scan_claude_lines(&read_tail(file, size, bytes).ok()?, ClaudeScan::default());
        if scan.used.is_some() || bytes >= size || bytes >= TAIL_MAX {
            break;
        }
        bytes *= 4;
    }
    let used = scan.used?;
    // Then look further back for the model attachment alone (a scan that already has `used` parses nothing else).
    // Measured: in a 13 MB transcript the newest attachment sat 4,000 lines from the end, past a 256 KB tail.
    if scan.identity.is_none() && size > bytes {
        scan = scan_claude_lines(&last_model_line(file, size, IDENTITY_MAX).ok()?, scan);
    }
    if scan.identity.is_none() && size > IDENTITY_MAX {
        scan = scan_claude_lines(&read_range(file, 0, HEAD_BYTES).ok()?, scan);
    }

    // The attachment only speaks for the model the last turn ran on: after a `/model` switch it may describe the
    // previous one.
    let reported = scan.identity.as_ref().filter(|id| match &scan.model {
        None => true,
        Some(m) => m.is_empty() || base_model(&id.model_id) == base_model(m),
    });
    let window = match reported {
        Some(id) => claude_window_of(&id.model_id, &id.marketing_name),
        None => claude_window_of(scan.model.as_deref().unwrap_or(""), ""),
    };
    // A session already past 200k can only be on a 1M window.
    if used > window {
        return Some(to_usage(used, CLAUDE_1M_WINDOW, WindowSource::Usage));
    }
    Some(to_usage(used, window, if reported.is_some() { WindowSource::Reported } else { WindowSource::Inferred }))
}

/// Tokens in context and the window, from a Codex `token_count` event.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct CodexTokens {
    pub used: u64,
    pub window: u64,
}

/// Pure: the last `token_count` event in Codex rollout lines. Codex reports the window itself, so nothing is
/// inferred.
pub fn scan_codex_lines<S: AsRef<str>>(lines: &[S]) -> Option<CodexTokens> {
    for line in lines.iter().rev() {
        let line = line.as_ref();
        if !line.contains(r#""token_count""#) {
            continue;
        }
        let Ok(e) = serde_json::from_str::<Value>(line) else { continue };
        let p = e.get("payload");
        if p.and_then(|p| p.get("type")).and_then(Value::as_str) != Some("token_count") {
            continue;
        }
        let info = p.and_then(|p| p.get("info"));
        let last = info.and_then(|i| i.get("last_token_usage")).filter(|l| truthy(Some(l)));
        let window = info.and_then(|i| i.get("model_context_window")).and_then(Value::as_f64);
        let (Some(last), Some(window)) = (last, window) else { continue };
        let used = match last.get("total_tokens").and_then(Value::as_f64) {
            Some(t) => t as u64,
            None => tokens(last, "input_tokens") + tokens(last, "output_tokens"),
        };
        return Some(CodexTokens { used, window: window as u64 });
    }
    None
}

/// Context usage of a Codex rollout file, or `None` when no turn has run or it cannot be read.
pub fn codex_context_usage(file: &str) -> Option<ContextUsage> {
    let size = fs::metadata(file).ok()?.len();
    let mut bytes = TAIL_START;
    loop {
        if let Some(hit) = scan_codex_lines(&read_tail(file, size, bytes).ok()?) {
            return Some(to_usage(hit.used, hit.window, WindowSource::Reported));
        }
        if bytes >= size || bytes >= TAIL_MAX {
            return None;
        }
        bytes *= 4;
    }
}

fn to_usage(used: u64, window: u64, source: WindowSource) -> ContextUsage {
    let percent = if window == 0 { 0 } else { ((used as f64 / window as f64) * 100.0).round() as u64 };
    ContextUsage { used, window, percent, window_source: source }
}

/// `ctx 42%`, or `ctx ~42%` when the window was inferred rather than reported.
pub fn format_context(u: &ContextUsage) -> String {
    format!("ctx {}{}%", if u.window_source == WindowSource::Inferred { "~" } else { "" }, u.percent)
}

/// Context usage per tab, found through the process table alone: the agent running in each tab names its session
/// (Claude Code's registry or `--resume`; Codex's rollout match). No title search, so this stays fast enough for the
/// human listings. A tab with no live agent is absent.
pub fn context_by_tab(data: &AllData, proc_rows: Option<&[ProcRow]>, codex_sessions: &[CodexSession]) -> HashMap<String, ContextUsage> {
    let mut out = HashMap::new();
    let Some(proc_rows) = proc_rows else { return out };
    let tabs: Vec<ProcTab> = data
        .tab_order
        .iter()
        .filter_map(|tab_id| {
            let b = data.tabs_by_id.get(tab_id)?.iter().find(|b| b.view == "term")?;
            Some(ProcTab {
                tab_id: tab_id.clone(),
                name: data.tab_names.get(tab_id).cloned().unwrap_or_else(|| js_slice(tab_id, 8)),
                shell_pid: b.shell_pid,
                cwd: b.meta_get("cmd:cwd").map(str::to_string),
            })
        })
        .collect();
    for (tab_id, tp) in match_tabs_to_claude(&tabs, proc_rows) {
        let Some(live) = live_session_of(&tp.proc, |pid| registered_session_of(pid, None)) else { continue };
        let Ok(Some(found)) = locate_transcript_file(&live.id, &ConfigDirScope::All) else { continue };
        if let Some(u) = claude_context_usage(&found.file) {
            out.insert(tab_id, u);
        }
    }
    for (tab_id, cx) in match_codex_tabs(&tabs, proc_rows, codex_sessions) {
        if out.contains_key(&tab_id) {
            continue;
        }
        let id = cx.id.clone().or_else(|| codex_resume_id(&cx.proc.command));
        let file = cx.session.as_ref().map(|s| s.file.clone()).or_else(|| codex_sessions.iter().find(|s| Some(&s.id) == id.as_ref()).map(|s| s.file.clone()));
        if let Some(u) = file.and_then(|f| codex_context_usage(&f)) {
            out.insert(tab_id, u);
        }
    }
    out
}

/// Context usage of a session known by id, for when there is no live process to ask: a suspended tab's registry names
/// its session and engine exactly.
pub fn context_of_session(id: &str, engine: Option<&str>, codex_sessions: &[CodexSession]) -> Option<ContextUsage> {
    if engine == Some("codex") {
        let file = &codex_sessions.iter().find(|s| s.id == id)?.file;
        return codex_context_usage(file);
    }
    let found = locate_transcript_file(id, &ConfigDirScope::All).ok()??;
    claude_context_usage(&found.file)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::core::session::{pjoin, test_support::tmp};
    use serde_json::json;

    fn assistant(model: &str, u: Value, extra: Value) -> String {
        let mut e = json!({ "type": "assistant" });
        if let Value::Object(m) = extra {
            e.as_object_mut().unwrap().extend(m);
        }
        e.as_object_mut().unwrap().insert("message".into(), json!({ "model": model, "usage": u }));
        e.to_string()
    }
    fn model_attachment(model_id: &str, marketing_name: &str) -> String {
        json!({ "type": "attachment", "attachment": { "type": "model", "identity": { "modelId": model_id, "marketingName": marketing_name } } }).to_string()
    }
    fn boundary(post: u64) -> String {
        json!({ "type": "system", "subtype": "compact_boundary", "compactMetadata": { "postTokens": post } }).to_string()
    }
    fn usage() -> Value {
        json!({ "input_tokens": 2, "cache_creation_input_tokens": 1000, "cache_read_input_tokens": 99_000, "output_tokens": 500 })
    }
    fn with_input(n: u64) -> Value {
        let mut u = usage();
        u["input_tokens"] = json!(n);
        u
    }
    fn with_file(lines: &[String], run: impl FnOnce(&str)) {
        let (_g, dir) = tmp("ctx-");
        let file = pjoin(&dir, "s.jsonl");
        fs::write(&file, lines.join("\n") + "\n").unwrap();
        run(&file);
    }

    #[test]
    fn one_m_or_a_1m_context_name_means_the_1m_window_anything_else_200k() {
        assert_eq!(claude_window_of("claude-opus-5-5[1m]", ""), 1_000_000);
        assert_eq!(claude_window_of("claude-opus-5-5", "Opus 5.5 (1M context)"), 1_000_000);
        assert_eq!(claude_window_of("claude-opus-5-5", "Opus 5.5"), 200_000);
    }

    #[test]
    fn the_last_main_thread_turn_counts_input_both_cache_kinds_and_output() {
        let s = scan_claude_lines(&[assistant("claude-opus-5-5", with_input(9), json!({})), assistant("claude-opus-5-5", usage(), json!({}))], ClaudeScan::default());
        assert_eq!(s.used, Some(100_502));
    }

    #[test]
    fn skips_subagent_turns_and_synthetic_entries() {
        let s = scan_claude_lines(
            &[
                assistant("claude-opus-5-5", usage(), json!({})),
                assistant("claude-haiku-5-5", json!({ "input_tokens": 5 }), json!({ "isSidechain": true })),
                assistant("<synthetic>", json!({ "input_tokens": 0 }), json!({})),
            ],
            ClaudeScan::default(),
        );
        assert_eq!(s.used, Some(100_502));
    }

    #[test]
    fn a_compaction_with_no_turn_after_it_reports_the_compacted_size() {
        assert_eq!(scan_claude_lines(&[assistant("claude-opus-5-5", usage(), json!({})), boundary(34_784)], ClaudeScan::default()).used, Some(34_784));
    }

    #[test]
    fn tolerates_the_cut_off_first_line_of_a_tail_read() {
        let lines = [r#"ge":{"input_tokens":1}}"#.to_string(), assistant("claude-opus-5-5", usage(), json!({}))];
        assert_eq!(scan_claude_lines(&lines, ClaudeScan::default()).used, Some(100_502));
    }

    #[test]
    fn the_window_comes_from_the_model_attachment() {
        with_file(&[model_attachment("claude-opus-5-5[1m]", "Opus 5.5 (1M context)"), assistant("claude-opus-5-5", usage(), json!({}))], |f| {
            assert_eq!(
                claude_context_usage(f),
                Some(ContextUsage { used: 100_502, window: 1_000_000, percent: 10, window_source: WindowSource::Reported })
            );
        });
    }

    #[test]
    fn finds_an_attachment_far_behind_the_last_turn_measured_4000_lines_back_in_a_13_mb_file() {
        let filler = json!({ "type": "user", "message": { "content": "x".repeat(2000) } }).to_string();
        // Put more than the head read in front, so neither the first tail nor the head holds it.
        let mut lines: Vec<String> = vec![filler.clone(); 300];
        lines.push(json!({ "type": "user" }).to_string());
        lines.push(model_attachment("claude-opus-5-5[1m]", ""));
        lines.extend(vec![filler; 1500]);
        lines.push(assistant("claude-opus-5-5", usage(), json!({})));
        with_file(&lines, |f| assert_eq!(claude_context_usage(f).map(|u| u.window), Some(1_000_000)));
    }

    #[test]
    fn an_attachment_for_a_different_model_is_not_trusted_a_model_switch() {
        with_file(&[model_attachment("claude-sonnet-5-5[1m]", ""), assistant("claude-opus-5-5", usage(), json!({}))], |f| {
            let u = claude_context_usage(f).unwrap();
            assert_eq!((u.window, u.percent, u.window_source), (200_000, 50, WindowSource::Inferred));
        });
    }

    #[test]
    fn past_200k_with_no_attachment_can_only_be_the_1m_window() {
        with_file(&[assistant("claude-opus-5-5", json!({ "cache_read_input_tokens": 400_000 }), json!({}))], |f| {
            let u = claude_context_usage(f).unwrap();
            assert_eq!((u.window, u.percent, u.window_source), (1_000_000, 40, WindowSource::Usage));
        });
    }

    #[test]
    fn no_turn_or_no_file_is_none() {
        with_file(&[model_attachment("claude-opus-5-5", "")], |f| assert_eq!(claude_context_usage(f), None));
        assert_eq!(claude_context_usage("/nonexistent/x.jsonl"), None);
    }

    fn token_count(total: u64, window: u64) -> String {
        json!({ "type": "event_msg", "payload": { "type": "token_count", "info": { "last_token_usage": { "input_tokens": total - 10, "output_tokens": 10, "total_tokens": total }, "model_context_window": window } } }).to_string()
    }

    #[test]
    fn the_last_token_count_event_against_the_window_codex_reports() {
        assert_eq!(scan_codex_lines(&[token_count(1000, 475_000), token_count(20_048, 475_000)]), Some(CodexTokens { used: 20_048, window: 475_000 }));
        with_file(&[token_count(47_500, 475_000)], |f| {
            let u = codex_context_usage(f).unwrap();
            assert_eq!((u.percent, u.window_source), (10, WindowSource::Reported));
        });
    }

    #[test]
    fn a_token_count_with_no_info_yet_before_the_first_turn_is_skipped() {
        let line = json!({ "type": "event_msg", "payload": { "type": "token_count", "info": null } }).to_string();
        assert_eq!(scan_codex_lines(&[line]), None);
    }

    #[test]
    fn format_context_marks_only_an_inferred_window_as_approximate() {
        let u = |s| ContextUsage { used: 1, window: 1, percent: 42, window_source: s };
        assert_eq!(format_context(&u(WindowSource::Reported)), "ctx 42%");
        assert_eq!(format_context(&u(WindowSource::Usage)), "ctx 42%");
        assert_eq!(format_context(&u(WindowSource::Inferred)), "ctx ~42%");
    }
}
