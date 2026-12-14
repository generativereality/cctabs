//! Port of `src/core/codex-history.ts`: a Codex session's whole history, through the rollouts it was forked from, and
//! moving those rollouts between machines.
//!
//! The TS took `sessions = readCodexSessions()` as a default; here callers pass the list
//! (`read_codex_sessions(None)` for the machine's own).

use std::collections::HashSet;
use std::fs;
use std::path::Path;
use std::sync::LazyLock;

use regex::Regex;
use serde_json::Value;

use crate::core::codex_sessions::{read_codex_sessions, CodexSession};
use crate::core::restore_age::js_date_parse;
use crate::core::session::pjoin;
use crate::core::transcript::AssistantTurn;

/// One rollout line: `{type, ordinal?, timestamp?, payload}`, kept as JSON.
pub type HistoryRecord = Value;

fn read_text(file: &str) -> anyhow::Result<String> {
    Ok(String::from_utf8_lossy(&fs::read(file)?).to_string())
}

fn first_line_json(file: &str) -> anyhow::Result<Value> {
    let text = read_text(file)?;
    Ok(serde_json::from_str(text.split('\n').next().unwrap_or(""))?)
}

/// JS truthiness of a JSON value.
fn truthy(v: Option<&Value>) -> bool {
    match v {
        None | Some(Value::Null) | Some(Value::Bool(false)) => false,
        Some(Value::String(s)) => !s.is_empty(),
        Some(Value::Number(n)) => n.as_f64().is_some_and(|f| f != 0.0 && !f.is_nan()),
        Some(_) => true,
    }
}

fn id_string(v: &Value) -> String {
    v.as_str().map(str::to_string).unwrap_or_else(|| v.to_string())
}

/// `Number.isSafeInteger(v) ? v : undefined`.
fn safe_integer(v: Option<&Value>) -> Option<i64> {
    let n = v?.as_number()?;
    const MAX: f64 = 9_007_199_254_740_991.0;
    if let Some(i) = n.as_i64() {
        return ((i as f64).abs() <= MAX).then_some(i);
    }
    let f = n.as_f64()?;
    (f.fract() == 0.0 && f.abs() <= MAX).then_some(f as i64)
}

/// `r.ordinal ?? index`.
fn ordinal_or(r: &Value, index: usize) -> f64 {
    match r.get("ordinal") {
        Some(v) if !v.is_null() => v.as_f64().unwrap_or(f64::NAN),
        _ => index as f64,
    }
}

fn find<'a>(sessions: &'a [CodexSession], id: &str) -> anyhow::Result<&'a CodexSession> {
    sessions.iter().find(|s| s.id == id).ok_or_else(|| anyhow::anyhow!("Missing Codex rollout {id}"))
}

/// Every record of a session, its fork ancestors' records up to the fork point first.
pub fn codex_history(id: &str, sessions: &[CodexSession]) -> anyhow::Result<Vec<HistoryRecord>> {
    history(id, sessions, &mut HashSet::new())
}

fn history(id: &str, sessions: &[CodexSession], seen: &mut HashSet<String>) -> anyhow::Result<Vec<HistoryRecord>> {
    if !seen.insert(id.to_string()) {
        anyhow::bail!("Cycle in Codex history ancestry");
    }
    let session = find(sessions, id)?;
    let own: Vec<Value> = read_text(&session.file)?
        .split('\n')
        .filter(|l| !l.trim().is_empty())
        .filter_map(|l| serde_json::from_str(l).ok())
        .collect();
    let meta = own.iter().find(|r| r.get("type").and_then(Value::as_str) == Some("session_meta")).and_then(|r| r.get("payload"));
    let base = meta.and_then(|m| m.get("history_base"));
    let thread = base.and_then(|b| b.get("thread_id"));
    if !truthy(thread) {
        return Ok(own);
    }
    let base = base.unwrap();
    let end = match safe_integer(base.get("end_ordinal_exclusive")) {
        Some(e) if e >= 0 => e as f64,
        _ => anyhow::bail!("Invalid Codex fork boundary"),
    };
    let mut out: Vec<Value> = history(&id_string(thread.unwrap()), sessions, seen)?
        .into_iter()
        .enumerate()
        .filter(|(index, r)| ordinal_or(r, *index) < end && r.get("type").and_then(Value::as_str) != Some("session_meta"))
        .map(|(_, r)| r)
        .collect();
    out.extend(own);
    Ok(out)
}

/// The text of a message's content parts of the given types, joined by newlines.
fn content_text(p: &Value, kinds: [&str; 2]) -> String {
    p.get("content")
        .and_then(Value::as_array)
        .map(|parts| {
            parts
                .iter()
                .filter(|c| c.get("type").and_then(Value::as_str).is_some_and(|t| kinds.contains(&t)))
                .map(|c| c.get("text").and_then(Value::as_str).unwrap_or(""))
                .collect::<Vec<_>>()
                .join("\n")
        })
        .unwrap_or_default()
}

fn message_of<'a>(r: &'a Value, role: &str) -> Option<&'a Value> {
    let p = r.get("payload")?;
    (r.get("type").and_then(Value::as_str) == Some("response_item")
        && p.get("type").and_then(Value::as_str) == Some("message")
        && p.get("role").and_then(Value::as_str) == Some(role))
    .then_some(p)
}

/// What the assistant said in a session, inherited history included.
pub fn codex_assistant_turns(id: &str, sessions: &[CodexSession]) -> anyhow::Result<Vec<AssistantTurn>> {
    Ok(codex_history(id, sessions)?
        .iter()
        .filter_map(|r| {
            let p = message_of(r, "assistant")?;
            let text = content_text(p, ["output_text", "text"]);
            (!text.is_empty()).then(|| AssistantTurn { text, timestamp: r.get("timestamp").and_then(Value::as_str).map(str::to_string) })
        })
        .collect())
}

/// Preserve each ancestor separately: Codex's history_base ordinals must stay valid.
pub fn codex_history_files(id: &str, sessions: &[CodexSession]) -> anyhow::Result<Vec<CodexSession>> {
    history_files(id, sessions, &mut HashSet::new())
}

fn history_files(id: &str, sessions: &[CodexSession], seen: &mut HashSet<String>) -> anyhow::Result<Vec<CodexSession>> {
    if !seen.insert(id.to_string()) {
        anyhow::bail!("Cycle in Codex history ancestry");
    }
    let s = find(sessions, id)?;
    let first = first_line_json(&s.file)?;
    let Some(payload) = first.get("payload").filter(|p| p.is_object()) else {
        anyhow::bail!("Invalid Codex rollout metadata: {}", s.file);
    };
    let thread = payload.get("history_base").and_then(|b| b.get("thread_id"));
    let mut out = if truthy(thread) { history_files(&id_string(thread.unwrap()), sessions, seen)? } else { Vec::new() };
    out.push(s.clone());
    Ok(out)
}

static ARCHIVE_ID: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"(?i)^[0-9a-f-]{36}$").unwrap());

fn basename(file: &str) -> String {
    Path::new(file).file_name().map(|n| n.to_string_lossy().to_string()).unwrap_or_default()
}

/// Put exported rollouts under a Codex sessions root (`<root>/YYYY/MM/DD/`), never overwriting a different live
/// rollout unless `force`.
pub fn import_codex_history(files: &[String], root: &str, force: bool) -> anyhow::Result<()> {
    // Preflight all files before writing any. Never overwrite a different live rollout implicitly.
    let local = read_codex_sessions(Some(root));
    let mut targets: Vec<(String, String, bool)> = Vec::new();
    for file in files {
        let text = read_text(file)?;
        let row: Value = serde_json::from_str(text.split('\n').next().unwrap_or(""))?;
        let p = row.get("payload");
        let id = p
            .and_then(|p| match p.get("session_id") {
                Some(v) if !v.is_null() => Some(v),
                _ => p.get("id"),
            })
            .and_then(Value::as_str)
            .unwrap_or("");
        if row.get("type").and_then(Value::as_str) != Some("session_meta") || !ARCHIVE_ID.is_match(id) {
            anyhow::bail!("Invalid Codex archive metadata");
        }
        let ts = match p.and_then(|p| p.get("timestamp")) {
            Some(v) if !v.is_null() => Some(v),
            _ => row.get("timestamp"),
        };
        let Some(ms) = ts.and_then(Value::as_str).and_then(js_date_parse) else {
            anyhow::bail!("Invalid Codex timestamp");
        };
        let matches: Vec<&CodexSession> = local.iter().filter(|s| s.id == id).collect();
        if let Some(longer) = matches.iter().find(|s| read_text(&s.file).is_ok_and(|t| t.starts_with(&text))) {
            targets.push((longer.file.clone(), text, true));
            continue;
        }
        if matches.len() > 1 {
            anyhow::bail!("Multiple local Codex rollouts for {id}; resolve them before importing");
        }
        let target = match matches.first() {
            Some(m) => m.file.clone(),
            None => {
                let date = chrono::DateTime::from_timestamp_millis(ms)
                    .ok_or_else(|| anyhow::anyhow!("Invalid Codex timestamp"))?
                    .format("%Y-%m-%d")
                    .to_string();
                let mut path = root.to_string();
                for part in date.split('-') {
                    path = pjoin(&path, part);
                }
                pjoin(&path, &basename(file))
            }
        };
        let existing = if Path::new(&target).exists() { Some(read_text(&target)?) } else { None };
        // A complete local parent may contain turns after the exported fork. Keep them.
        let keep = existing.as_ref().is_some_and(|e| e.starts_with(&text));
        if let Some(e) = &existing {
            if !keep && *e != text && !force {
                anyhow::bail!("Codex rollout already exists: {id}; pass --force");
            }
        }
        targets.push((target, text, keep));
    }
    for (target, text, keep) in targets {
        if !keep {
            if let Some(dir) = Path::new(&target).parent() {
                fs::create_dir_all(dir)?;
            }
            fs::write(&target, text)?;
        }
    }
    Ok(())
}

/// Bundle only history visible to this fork, preserving byte offsets used by history_base.
pub fn export_codex_history(id: &str, destination: &str, sessions: &[CodexSession]) -> anyhow::Result<()> {
    let chain = codex_history_files(id, sessions)?;
    fs::create_dir_all(destination)?;
    for (i, s) in chain.iter().enumerate() {
        let mut data = fs::read(&s.file)?;
        if let Some(child) = chain.get(i + 1) {
            let first = first_line_json(&child.file)?;
            let base = first.get("payload").and_then(|p| p.get("history_base")).cloned().unwrap_or(Value::Null);
            if let Some(off) = safe_integer(base.get("end_byte_offset")) {
                if off < 0 || off as u64 > data.len() as u64 {
                    anyhow::bail!("Incomplete Codex ancestor: fork byte boundary is unavailable");
                }
                data.truncate(off as usize);
            } else {
                let end = base.get("end_ordinal_exclusive").and_then(Value::as_f64);
                let text = String::from_utf8_lossy(&data).to_string();
                let mut kept: Vec<&str> = Vec::new();
                for (index, line) in text.split('\n').enumerate() {
                    if line.is_empty() {
                        continue;
                    }
                    let row: Value = serde_json::from_str(line)?;
                    if row.get("type").and_then(Value::as_str) == Some("session_meta") || end.is_some_and(|e| ordinal_or(&row, index) < e) {
                        kept.push(line);
                    }
                }
                data = (kept.join("\n") + "\n").into_bytes();
            }
        }
        fs::write(pjoin(destination, &basename(&s.file)), data)?;
    }
    Ok(())
}

/// What the user typed in a session, inherited history included. A message with no text part is an empty string.
pub fn codex_user_messages(id: &str, sessions: &[CodexSession]) -> anyhow::Result<Vec<String>> {
    Ok(codex_history(id, sessions)?.iter().filter_map(|r| message_of(r, "user").map(|p| content_text(p, ["input_text", "text"]))).collect())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::core::session::test_support::tmp;
    use serde_json::json;

    const A: &str = "11111111-1111-1111-1111-111111111111";
    const B: &str = "22222222-2222-2222-2222-222222222222";

    fn meta(id: &str, more: Value) -> Value {
        let mut payload = json!({ "id": id, "timestamp": "2026-10-17T10:00:00Z", "cwd": "/tmp" });
        if let Value::Object(m) = more {
            payload.as_object_mut().unwrap().extend(m);
        }
        json!({ "type": "session_meta", "ordinal": 0, "payload": payload })
    }
    fn message(text: &str, ordinal: u32) -> Value {
        json!({ "type": "response_item", "ordinal": ordinal, "payload": { "type": "message", "role": "assistant", "content": [{ "type": "output_text", "text": text }] } })
    }
    fn lines(rows: &[Value]) -> String {
        rows.iter().map(|r| r.to_string()).collect::<Vec<_>>().join("\n")
    }

    // codex-parity.test.ts
    #[test]
    fn fork_transcripts_include_inherited_history_only_through_the_fork_boundary_and_export_all_ancestors() {
        let (_g, d) = tmp("cx-parity-");
        let source = pjoin(&d, &format!("rollout-{A}.jsonl"));
        let fork = pjoin(&d, &format!("rollout-{B}.jsonl"));
        fs::write(&source, lines(&[meta(A, json!({})), message("shared", 1), message("later source-only", 4)])).unwrap();
        fs::write(
            &fork,
            lines(&[meta(B, json!({ "history_base": { "thread_id": A, "end_ordinal_exclusive": 3 } })), message("fork-only", 5)]) + "\n{partial",
        )
        .unwrap();
        let sessions = vec![
            CodexSession { id: A.into(), cwd: "/tmp".into(), started_at: 1, file: source.clone(), forked_from_id: None },
            CodexSession { id: B.into(), cwd: "/tmp".into(), started_at: 2, file: fork.clone(), forked_from_id: None },
        ];
        assert_eq!(codex_assistant_turns(B, &sessions).unwrap().iter().map(|t| t.text.as_str()).collect::<Vec<_>>(), vec!["shared", "fork-only"]);
        assert_eq!(codex_history_files(B, &sessions).unwrap().iter().map(|s| s.id.as_str()).collect::<Vec<_>>(), vec![A, B]);
        let bundled = pjoin(&d, "bundle");
        export_codex_history(B, &bundled, &sessions).unwrap();
        let bundled_a = pjoin(&bundled, &format!("rollout-{A}.jsonl"));
        assert!(!fs::read_to_string(&bundled_a).unwrap().contains("later source-only"));
        let full_target = pjoin(&d, "keep-full");
        let local_date = pjoin(&pjoin(&pjoin(&full_target, "2026"), "10"), "18");
        fs::create_dir_all(&local_date).unwrap();
        fs::write(pjoin(&local_date, &format!("rollout-{A}.jsonl")), fs::read(&source).unwrap()).unwrap();
        import_codex_history(&[bundled_a], &full_target, false).unwrap();
        assert!(fs::read_to_string(pjoin(&local_date, &format!("rollout-{A}.jsonl"))).unwrap().contains("later source-only"));
        assert!(fs::read(pjoin(&pjoin(&pjoin(&pjoin(&full_target, "2026"), "10"), "17"), &format!("rollout-{A}.jsonl"))).is_err());
        assert!(codex_history(B, &sessions[1..]).unwrap_err().to_string().contains("Missing"));
        let target = pjoin(&d, "import");
        import_codex_history(&[source.clone(), fork.clone()], &target, false).unwrap();
        assert_eq!(
            fs::read_to_string(pjoin(&pjoin(&pjoin(&pjoin(&target, "2026"), "10"), "17"), &format!("rollout-{A}.jsonl"))).unwrap(),
            fs::read_to_string(&source).unwrap()
        );
        fs::write(&source, meta(A, json!({})).to_string() + "\nchanged").unwrap();
        assert!(import_codex_history(&[source], &target, false).unwrap_err().to_string().contains("already exists"));
    }

    #[test]
    fn user_messages_and_cycles() {
        let (_g, d) = tmp("cx-history-");
        let file = pjoin(&d, "rollout-a.jsonl");
        let user = json!({ "type": "response_item", "payload": { "type": "message", "role": "user", "content": [{ "type": "input_text", "text": "hi" }] } });
        let looped = meta(A, json!({ "history_base": { "thread_id": A, "end_ordinal_exclusive": 1 } }));
        fs::write(&file, lines(&[meta(A, json!({})), user.clone()])).unwrap();
        let sessions = vec![CodexSession { id: A.into(), cwd: "/tmp".into(), started_at: 1, file: file.clone(), forked_from_id: None }];
        assert_eq!(codex_user_messages(A, &sessions).unwrap(), vec!["hi"]);
        fs::write(&file, lines(&[looped, user])).unwrap();
        assert_eq!(codex_history(A, &sessions).unwrap_err().to_string(), "Cycle in Codex history ancestry");
    }
}
