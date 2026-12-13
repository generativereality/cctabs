//! **A session's last messages, from the end of its record**: the agent's own words and one line per tool call,
//! for Claude Code records and Codex rollouts. Tool *results* are never read: they can be megabytes, and they carry
//! whatever the agent read.
//!
//! Ported from the monorepo's `decisions/src/round_transcript.rs` (`Engine`, `Message`, `clip`, `tool_line`,
//! `recent_messages`) with `naf_ask::parse_iso`. The section-building parts (`rounds`, `report_text`, the health
//! wall) are the app's and stay there.

use serde::{Deserialize, Serialize};

/// How many messages a session shows by default.
pub const RECENT_COUNT: usize = 5;
/// The longest a message is by default, in characters.
pub const CLIP_CHARS: usize = 300;

/// Which engine wrote a record; their line formats differ.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Engine {
    Claude,
    Codex,
}

impl Engine {
    /// `claude` | `codex`.
    pub fn from_wire(s: &str) -> Option<Engine> {
        match s {
            "claude" => Some(Engine::Claude),
            "codex" => Some(Engine::Codex),
            _ => None,
        }
    }

    pub fn wire(self) -> &'static str {
        match self {
            Engine::Claude => "claude",
            Engine::Codex => "codex",
        }
    }
}

/// One message: the agent's words (`said`) or one tool call (`tool`, `Name: what`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Message {
    /// Unix seconds, when the line says.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub at: Option<i64>,
    /// `said` | `tool`
    pub kind: String,
    pub text: String,
}

/// **`text` on one line, at most `max` characters**, whitespace collapsed, cut with `…`.
pub fn clip(text: &str, max: usize) -> String {
    let one: String = text.split_whitespace().collect::<Vec<_>>().join(" ");
    if one.chars().count() <= max {
        return one;
    }
    let mut cut: String = one.chars().take(max.saturating_sub(1)).collect();
    cut = cut.trim_end().to_string();
    cut.push('…');
    cut
}

/// **The one line a tool call reads as**: its name and the one argument that says what it did.
pub fn tool_line(name: &str, input: &serde_json::Value) -> String {
    let field = |k: &str| input.get(k).and_then(|v| v.as_str()).map(str::to_string);
    let what = [
        "command",
        "cmd",
        "file_path",
        "path",
        "pattern",
        "url",
        "query",
        "description",
        "prompt",
        "skill",
    ]
    .iter()
    .find_map(|k| field(k))
    .or_else(|| {
        // Codex's `exec` and `shell` take the command as an array.
        input.get("command").and_then(|c| c.as_array()).map(|a| {
            a.iter()
                .filter_map(|p| p.as_str())
                .collect::<Vec<_>>()
                .join(" ")
        })
    })
    .or_else(|| {
        input
            .as_str()
            .map(|s| s.lines().next().unwrap_or("").to_string())
    })
    .or_else(|| {
        input
            .as_object()
            .and_then(|o| o.values().find_map(|v| v.as_str().map(str::to_string)))
    });
    match what {
        Some(w) if !w.trim().is_empty() => format!("{name}: {}", w.trim()),
        _ => name.to_string(),
    }
}

/// `2026-10-28T09:12:05.000Z` or `…+02:00` as unix seconds; `None` for anything else.
pub fn parse_iso(s: &str) -> Option<i64> {
    let b = s.trim();
    let num = |r: std::ops::Range<usize>| -> Option<i64> { b.get(r)?.parse().ok() };
    let bytes = b.as_bytes();
    if bytes.len() < 20
        || bytes[4] != b'-'
        || bytes[7] != b'-'
        || bytes[10] != b'T'
        || bytes[13] != b':'
        || bytes[16] != b':'
    {
        return None;
    }
    let (y, mo, d, h, mi, se) = (
        num(0..4)?,
        num(5..7)?,
        num(8..10)?,
        num(11..13)?,
        num(14..16)?,
        num(17..19)?,
    );
    let mut rest = &b[19..];
    if let Some(r) = rest.strip_prefix('.') {
        rest = r.trim_start_matches(|c: char| c.is_ascii_digit());
    }
    let offset = match rest {
        "Z" => 0,
        r if r.len() == 6 && (r.starts_with('+') || r.starts_with('-')) && &r[3..4] == ":" => {
            let sign = if r.starts_with('-') { -1 } else { 1 };
            sign * (r[1..3].parse::<i64>().ok()? * 3600 + r[4..6].parse::<i64>().ok()? * 60)
        }
        _ => return None,
    };
    Some(days_from_civil(y, mo, d) * 86_400 + h * 3600 + mi * 60 + se - offset)
}

/// Days since 1970-01-01 (Howard Hinnant's `days_from_civil`).
pub(crate) fn days_from_civil(y: i64, m: i64, d: i64) -> i64 {
    let y = if m <= 2 { y - 1 } else { y };
    let era = y.div_euclid(400);
    let yoe = y.rem_euclid(400);
    let mp = if m > 2 { m - 3 } else { m + 9 };
    let doy = (153 * mp + 2) / 5 + d - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    era * 146_097 + doe - 719_468
}

/// The messages one record line holds, in order.
fn messages_in(engine: Engine, line: &serde_json::Value, clip_chars: usize) -> Vec<Message> {
    let at = line
        .get("timestamp")
        .and_then(|t| t.as_str())
        .and_then(parse_iso);
    let mut out = Vec::new();
    let mut push = |kind: &str, text: String| {
        let text = clip(&text, clip_chars);
        if !text.is_empty() {
            out.push(Message {
                at,
                kind: kind.to_string(),
                text,
            });
        }
    };
    match engine {
        Engine::Claude => {
            // Only the conversation's own assistant turns: not a subagent's (`isSidechain`), and not the request
            // blobs Claude Code also logs, which repeat earlier turns.
            if line.get("type").and_then(|t| t.as_str()) != Some("assistant")
                || line.get("isSidechain").and_then(|s| s.as_bool()) == Some(true)
            {
                return out;
            }
            let content = line.get("message").and_then(|m| m.get("content"));
            for item in content.and_then(|c| c.as_array()).into_iter().flatten() {
                match item.get("type").and_then(|t| t.as_str()) {
                    Some("text") => push(
                        "said",
                        item.get("text")
                            .and_then(|t| t.as_str())
                            .unwrap_or("")
                            .to_string(),
                    ),
                    Some("tool_use") => {
                        let name = item.get("name").and_then(|n| n.as_str()).unwrap_or("tool");
                        push(
                            "tool",
                            tool_line(name, item.get("input").unwrap_or(&serde_json::Value::Null)),
                        );
                    }
                    _ => {}
                }
            }
        }
        Engine::Codex => {
            if line.get("type").and_then(|t| t.as_str()) != Some("response_item") {
                return out;
            }
            let Some(p) = line.get("payload") else {
                return out;
            };
            match p.get("type").and_then(|t| t.as_str()) {
                Some("message") if p.get("role").and_then(|r| r.as_str()) == Some("assistant") => {
                    for item in p
                        .get("content")
                        .and_then(|c| c.as_array())
                        .into_iter()
                        .flatten()
                    {
                        if item.get("type").and_then(|t| t.as_str()) == Some("output_text") {
                            push(
                                "said",
                                item.get("text")
                                    .and_then(|t| t.as_str())
                                    .unwrap_or("")
                                    .to_string(),
                            );
                        }
                    }
                }
                Some("function_call") => {
                    let name = p.get("name").and_then(|n| n.as_str()).unwrap_or("tool");
                    // `arguments` is a JSON string.
                    let args = p
                        .get("arguments")
                        .and_then(|a| a.as_str())
                        .and_then(|a| serde_json::from_str::<serde_json::Value>(a).ok())
                        .unwrap_or(serde_json::Value::Null);
                    push("tool", tool_line(name, &args));
                }
                Some("custom_tool_call") => {
                    let name = p.get("name").and_then(|n| n.as_str()).unwrap_or("tool");
                    push(
                        "tool",
                        tool_line(name, p.get("input").unwrap_or(&serde_json::Value::Null)),
                    );
                }
                Some("local_shell_call") => {
                    let action = p.get("action").cloned().unwrap_or(serde_json::Value::Null);
                    push("tool", tool_line("shell", &action));
                }
                _ => {}
            }
        }
    }
    out
}

/// **The last `n` messages in a record's tail**, oldest first. `tail` is the end of the file; a first line cut by
/// the read is not JSON and is skipped, as is anything else that does not parse.
pub fn recent_messages(engine: Engine, tail: &str, n: usize, clip_chars: usize) -> Vec<Message> {
    let mut found: Vec<Message> = Vec::new();
    for line in tail.lines().rev() {
        if found.len() >= n {
            break;
        }
        let line = line.trim();
        if !line.starts_with('{') {
            continue;
        }
        let Ok(v) = serde_json::from_str::<serde_json::Value>(line) else {
            continue;
        };
        let mut these = messages_in(engine, &v, clip_chars);
        while let Some(m) = these.pop() {
            if found.len() < n {
                found.push(m);
            }
        }
    }
    found.reverse();
    found
}

/// The end of a file, `want` bytes at most, as text (a cut first line is left for [`recent_messages`] to skip).
pub fn read_tail(path: &std::path::Path, want: u64) -> std::io::Result<String> {
    use std::io::{Read, Seek, SeekFrom};
    let mut f = std::fs::File::open(path)?;
    let len = f.metadata()?.len();
    f.seek(SeekFrom::Start(len.saturating_sub(want)))?;
    let mut buf = Vec::new();
    f.take(want).read_to_end(&mut buf)?;
    Ok(String::from_utf8_lossy(&buf).into_owned())
}

/// **The last `n` messages of a record file**: its last 256 KB, then 1 MB, then 4 MB while fewer than `n` are found.
pub fn recent_in_file(
    engine: Engine,
    path: &std::path::Path,
    n: usize,
    clip_chars: usize,
) -> Vec<Message> {
    let len = std::fs::metadata(path).map(|m| m.len()).unwrap_or(0);
    let mut msgs = Vec::new();
    for want in [256 * 1024u64, 1024 * 1024, 4 * 1024 * 1024] {
        let Ok(text) = read_tail(path, want) else {
            break;
        };
        msgs = recent_messages(engine, &text, n, clip_chars);
        if msgs.len() >= n || want >= len {
            break;
        }
    }
    msgs
}

#[cfg(test)]
mod tests {
    use super::*;

    fn claude_tail() -> String {
        [
            // A line cut by the tail read.
            r#"ntent":"half a line"}]}}"#,
            r#"{"type":"user","message":{"role":"user","content":[{"type":"tool_result","content":"SECRET BANK PAGE"}]},"timestamp":"2026-10-28T09:12:00.000Z"}"#,
            r#"{"type":"assistant","isSidechain":false,"message":{"role":"assistant","content":[{"type":"thinking","thinking":"hmm"},{"type":"text","text":"Reading the map's   notes\nfirst."}]},"timestamp":"2026-10-28T09:12:05.000Z"}"#,
            r#"{"type":"assistant","isSidechain":false,"message":{"role":"assistant","content":[{"type":"tool_use","name":"Bash","input":{"command":"ls Notes/revenuemagnet","description":"list"}}]},"timestamp":"2026-10-28T09:12:06.000Z"}"#,
            r#"{"type":"assistant","isSidechain":true,"message":{"role":"assistant","content":[{"type":"text","text":"a subagent's words"}]}}"#,
            r#"{"type":"api-request-blob","message":{"role":"assistant","content":[{"type":"text","text":"a request blob"}]}}"#,
            r#"{"type":"assistant","message":{"role":"assistant","content":[{"type":"tool_use","name":"Read","input":{"file_path":"/v/a.md"}}]},"timestamp":"2026-10-28T09:12:07.000Z"}"#,
        ]
        .join("\n")
    }

    #[test]
    fn a_claude_tail_reads_as_words_and_tool_lines_never_results() {
        let m = recent_messages(Engine::Claude, &claude_tail(), 5, CLIP_CHARS);
        let texts: Vec<_> = m
            .iter()
            .map(|m| (m.kind.as_str(), m.text.as_str()))
            .collect();
        assert_eq!(
            texts,
            vec![
                ("said", "Reading the map's notes first."),
                ("tool", "Bash: ls Notes/revenuemagnet"),
                ("tool", "Read: /v/a.md")
            ]
        );
        assert_eq!(m[0].at, parse_iso("2026-10-28T09:12:05Z"));
        let all = serde_json::to_string(&m).unwrap();
        assert!(!all.contains("SECRET"), "a tool result is never read");
        assert!(!all.contains("subagent") && !all.contains("request blob"));
    }

    #[test]
    fn only_the_last_n_are_kept_oldest_first() {
        let m = recent_messages(Engine::Claude, &claude_tail(), 2, CLIP_CHARS);
        assert_eq!(
            m.iter().map(|m| m.text.as_str()).collect::<Vec<_>>(),
            vec!["Bash: ls Notes/revenuemagnet", "Read: /v/a.md"]
        );
    }

    #[test]
    fn a_codex_tail_reads_the_same_way() {
        let tail = [
            r#"{"timestamp":"2026-10-28T09:12:00Z","type":"session_meta","payload":{"id":"x","cwd":"/v"}}"#,
            r#"{"timestamp":"2026-10-28T09:12:01Z","type":"response_item","payload":{"type":"message","role":"user","content":[{"type":"input_text","text":"the prompt"}]}}"#,
            r#"{"timestamp":"2026-10-28T09:12:02Z","type":"response_item","payload":{"type":"message","role":"assistant","content":[{"type":"output_text","text":"I'll look at the map."}]}}"#,
            r#"{"timestamp":"2026-10-28T09:12:03Z","type":"response_item","payload":{"type":"function_call","name":"exec_command","arguments":"{\"cmd\":\"revenuemagnet tool vault_sync\"}"}}"#,
            r#"{"timestamp":"2026-10-28T09:12:04Z","type":"response_item","payload":{"type":"function_call_output","output":"PRIVATE"}}"#,
            r#"{"timestamp":"2026-10-28T09:12:05Z","type":"response_item","payload":{"type":"custom_tool_call","name":"exec","input":"const r = await tools.exec_command({cmd: \"ls\"});\nmore"}}"#,
            r#"{"timestamp":"2026-10-28T09:12:06Z","type":"response_item","payload":{"type":"local_shell_call","action":{"type":"exec","command":["git","status"]}}}"#,
        ]
        .join("\n");
        let m = recent_messages(Engine::Codex, &tail, 5, CLIP_CHARS);
        assert_eq!(
            m.iter().map(|m| m.text.as_str()).collect::<Vec<_>>(),
            vec![
                "I'll look at the map.",
                "exec_command: revenuemagnet tool vault_sync",
                "exec: const r = await tools.exec_command({cmd: \"ls\"});",
                "shell: git status"
            ]
        );
        assert!(!serde_json::to_string(&m).unwrap().contains("PRIVATE"));
    }

    #[test]
    fn a_long_message_is_clipped_on_a_character_boundary() {
        let long = "å".repeat(400);
        let c = clip(&long, 300);
        assert_eq!(c.chars().count(), 300);
        assert!(c.ends_with('…'));
        assert_eq!(clip("  a \n b  ", 300), "a b");
    }

    #[test]
    fn an_iso_time_is_read_with_its_offset() {
        assert_eq!(parse_iso("1970-01-01T00:00:00Z"), Some(0));
        assert_eq!(parse_iso("2026-11-05T08:01:47.147Z"), Some(1_793_865_707));
        assert_eq!(parse_iso("2026-11-05T10:01:47+02:00"), Some(1_793_865_707));
        assert_eq!(parse_iso("yesterday"), None);
    }

    #[test]
    fn the_tail_of_a_big_file_is_read_until_enough_messages_are_found() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("t.jsonl");
        let mut text = format!(
            "{{\"type\":\"user\",\"message\":{{\"content\":\"{}\"}}}}\n",
            "x".repeat(600_000)
        );
        for i in 0..7 {
            text.push_str(&format!(
                "{{\"type\":\"assistant\",\"message\":{{\"content\":[{{\"type\":\"text\",\"text\":\"step {i}\"}}]}}}}\n"
            ));
        }
        std::fs::write(&path, &text).unwrap();
        let m = recent_in_file(Engine::Claude, &path, RECENT_COUNT, CLIP_CHARS);
        assert_eq!(
            m.iter().map(|m| m.text.as_str()).collect::<Vec<_>>(),
            vec!["step 2", "step 3", "step 4", "step 5", "step 6"]
        );
    }
}
