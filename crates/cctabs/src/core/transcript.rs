//! Port of `src/core/transcript.ts`: finding a session's transcript by id and reading what was said in it.
//!
//! `parse_assistant_turns` keeps the TS rule (text blocks only, one entry per message that carried text); cctabs-core's
//! `transcript::recent_messages` also emits a line per tool call, which `cctabs transcript` does not show.

use std::fs;
use std::io::{BufRead, BufReader, Read, Seek, SeekFrom};
use std::path::Path;

use serde::Serialize;
use serde_json::Value;

use crate::core::config_dirs::{origin_of, scope_to_dirs, ConfigDirScope, SessionOrigin};
use crate::core::restore_age::last_message_at;
use crate::core::session::{is_jsonl, js_len, js_slice, js_trim, mtime_ms, path_to_project_slug, pjoin, read_dir_names};
use crate::core::transcript_kind::is_trailer_file;

/// A session's transcript file, and which Claude account it was found under.
#[derive(Debug, Clone, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct LocatedTranscript {
    pub file: String,
    pub mtime: f64,
    #[serde(flatten)]
    pub origin: SessionOrigin,
}

/// Find a session's transcript by id, across EVERY Claude config dir on the machine and every project slug inside
/// them.
///
/// The breadth is the whole point, and it is not defensive programming: a tab running under a backend preset writes
/// its transcript beneath that preset's `CLAUDE_CONFIG_DIR` (say `~/.claude-enterprise/projects`), invisible to
/// anything that only looks in `~/.claude/projects`. A search that checks one root reports "no transcript" for a
/// perfectly healthy session — which a driver reads as "that tab is dead" and acts on. So: all roots, and the answer
/// carries the origin so callers can say which account it came from.
///
/// Unlike `find_session_file_by_id`, this needs no candidate directories — the id alone is enough, which is what a
/// tab-to-session lookup has to work from. Newest wins if the same id somehow exists under two roots.
pub fn locate_transcript_file(session_id: &str, scope: &ConfigDirScope) -> anyhow::Result<Option<LocatedTranscript>> {
    if session_id.is_empty() {
        return Ok(None);
    }
    let mut best: Option<LocatedTranscript> = None;

    for cfg in scope_to_dirs(scope) {
        if !Path::new(&cfg.projects_root).exists() {
            continue;
        }
        let origin = origin_of(&cfg);

        for slug in read_dir_names(&cfg.projects_root)? {
            let file = pjoin(&pjoin(&cfg.projects_root, &slug), &format!("{session_id}.jsonl"));
            let mtime = match fs::metadata(&file) {
                Ok(st) if st.is_file() => mtime_ms(&st),
                _ => continue,
            };
            // A trailer is newer than the conversation it shadows (it is written on the way out), so newest-wins
            // would pick it every time.
            if is_trailer_file(Path::new(&file), Some(session_id)) {
                continue;
            }
            if best.as_ref().is_none_or(|b| mtime > b.mtime) {
                best = Some(LocatedTranscript { file, mtime, origin: origin.clone() });
            }
        }
    }

    Ok(best)
}

/// One assistant message that carried text, in transcript order.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct AssistantTurn {
    pub text: String,
    /// The entry's own timestamp, when it recorded one.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub timestamp: Option<String>,
}

/// The text blocks of a message's content joined by newlines, or the content itself when it is a string.
fn content_text(content: Option<&Value>) -> String {
    match content {
        Some(Value::Array(a)) => a
            .iter()
            .filter(|c| c.get("type").and_then(Value::as_str) == Some("text"))
            .filter_map(|c| c.get("text").and_then(Value::as_str))
            .collect::<Vec<_>>()
            .join("\n"),
        Some(Value::String(s)) => s.clone(),
        _ => String::new(),
    }
}

/// The assistant's text messages in a transcript, oldest first.
///
/// Text messages, not "turns" in the conversational sense: a single turn is written as many entries when it calls
/// tools, and most of those carry only `tool_use` blocks. Those are dropped — they are the mechanics of the work, not
/// what the session concluded, and a caller asking "what has this tab learned?" wants the prose. Thinking blocks are
/// dropped for the same reason plus one more: they are not the session's stated answer.
///
/// Malformed lines are skipped rather than fatal. A transcript being appended to right now can have a half-written
/// last line, and refusing to read the other 4,000 entries because of it would make this useless on exactly the live
/// sessions it exists for.
pub fn parse_assistant_turns(jsonl: &str) -> Vec<AssistantTurn> {
    parse_assistant_turn_lines(jsonl.split('\n'))
}

/// [`parse_assistant_turns`] over lines already split (the TS overload taking an iterable).
pub fn parse_assistant_turn_lines<I, S>(lines: I) -> Vec<AssistantTurn>
where
    I: IntoIterator<Item = S>,
    S: AsRef<str>,
{
    let mut turns = Vec::new();
    for line in lines {
        let line = line.as_ref();
        if js_trim(line).is_empty() {
            continue;
        }
        let Ok(entry) = serde_json::from_str::<Value>(line) else { continue };
        let message = entry.get("message");
        if message.and_then(|m| m.get("role")).and_then(Value::as_str) != Some("assistant") {
            continue;
        }
        let text = content_text(message.and_then(|m| m.get("content")));
        let trimmed = js_trim(&text);
        if trimmed.is_empty() {
            continue;
        }
        turns.push(AssistantTurn {
            text: trimmed.to_string(),
            timestamp: entry.get("timestamp").and_then(Value::as_str).map(String::from),
        });
    }
    turns
}

/// [`parse_assistant_turns`] for a file on disk.
pub fn read_assistant_turns(file: &str) -> anyhow::Result<Vec<AssistantTurn>> {
    Ok(parse_assistant_turn_lines(read_lines(file)?))
}

/// A file's lines, read a chunk at a time (see [`read_lines`]).
pub struct ReadLines {
    reader: BufReader<fs::File>,
    done: bool,
}

impl Iterator for ReadLines {
    type Item = String;
    fn next(&mut self) -> Option<String> {
        if self.done {
            return None;
        }
        let mut buf = Vec::new();
        match self.reader.read_until(b'\n', &mut buf) {
            Ok(0) | Err(_) => {
                self.done = true;
                None
            }
            Ok(_) => {
                if buf.last() == Some(&b'\n') {
                    buf.pop();
                } else {
                    self.done = true;
                }
                Some(String::from_utf8_lossy(&buf).to_string())
            }
        }
    }
}

/// A file's lines, read a chunk at a time.
///
/// Not a read of the whole file into one string: a long-lived session's transcript passes Node's ~512 MB string limit
/// (clerk-dev's was 585 MB on 2026-10-19), which is why the TS streamed it; reading lines also keeps memory flat
/// here. Lines are split on the `\n` byte, so a multi-byte character is never cut in half.
pub fn read_lines(file: &str) -> anyhow::Result<ReadLines> {
    read_lines_chunked(file, 4 * 1024 * 1024)
}

/// [`read_lines`] with a chosen buffer size.
pub fn read_lines_chunked(file: &str, chunk_bytes: usize) -> anyhow::Result<ReadLines> {
    let f = fs::File::open(file)?;
    Ok(ReadLines { reader: BufReader::with_capacity(chunk_bytes.max(1), f), done: false })
}

/// How many sessions exist in a directory's project folder, across all config dirs, regardless of what they are
/// titled.
///
/// Used to tell two very different failures apart when a tab's session can't be resolved by name: nothing has ever
/// run here (count 0 — the tab really has no session), versus sessions exist but none is titled after this tab
/// (count > 0 — a title drifted, and the transcript is right there). Reported by `sessions` and `transcript` instead
/// of a bare null, because acting on the wrong one of those two means either restoring a session that isn't there or
/// abandoning one that is.
pub fn count_sessions_in_dir(dir: &str, scope: &ConfigDirScope) -> usize {
    let mut count = 0;
    for cfg in scope_to_dirs(scope) {
        let project_dir = pjoin(&cfg.projects_root, &path_to_project_slug(dir));
        if !Path::new(&project_dir).exists() {
            continue;
        }
        // An unreadable project dir contributes nothing.
        if let Ok(names) = read_dir_names(&project_dir) {
            count += names.iter().filter(|f| is_jsonl(f)).count();
        }
    }
    count
}

/// Trim a turn's text for display, marking that it was cut.
pub fn truncate_turn(text: &str, max_chars: Option<usize>) -> String {
    let n = js_len(text);
    match max_chars {
        Some(max) if max > 0 && n > max => format!(
            "{}\n… [{} more characters — raise --chars or read the transcript directly]",
            js_slice(text, max),
            n - max
        ),
        _ => text.to_string(),
    }
}

/// Every genuine user message in a transcript, oldest first.
///
/// "Genuine" is doing real work here. Claude records a tool's OUTPUT as a `role: "user"` message too, so the newest
/// user-role entry in a live session is usually a tool result, not something anyone sent. Measured: handing a tab a
/// file with `send --path` produced a 284-byte user message (the handoff) and then a 2,469-byte user-role
/// `tool_result` holding the file's contents — and a delivery check that read "the last user message" compared the
/// handoff against the file and reported that the payload matched neither end of itself.
///
/// Tool results are identified by the `toolUseResult` field on the entry, which a typed message never carries, and
/// dropped. All of them are returned rather than just the newest, so a caller looking for a specific payload can find
/// it even after the session has gone on to do work and appended more.
pub fn read_user_messages(file: &str) -> anyhow::Result<Vec<String>> {
    let mut messages = Vec::new();
    for line in read_lines(file)? {
        if js_trim(&line).is_empty() {
            continue;
        }
        let Ok(entry) = serde_json::from_str::<Value>(&line) else { continue };
        let message = entry.get("message");
        if message.and_then(|m| m.get("role")).and_then(Value::as_str) != Some("user") {
            continue;
        }
        // A tool's output, not a message. See above.
        if entry.get("toolUseResult").is_some() {
            continue;
        }
        let text = content_text(message.and_then(|m| m.get("content")));
        if !js_trim(&text).is_empty() {
            messages.push(text);
        }
    }
    Ok(messages)
}

/// When this session last had a real message, read from the END of its transcript (see `last_message_at` for why
/// not mtime). Reads a growing tail — 256 KB, then 4 MB, then the whole file — so a long session costs a small read,
/// and one whose last messages sit behind a big tool result still gets an answer.
pub fn read_last_message_at(file: &str) -> Option<i64> {
    let size = fs::metadata(file).ok()?.len();
    for want in [256 * 1024, 4 * 1024 * 1024, size] {
        let n = want.min(size);
        let mut f = fs::File::open(file).ok()?;
        f.seek(SeekFrom::Start(size - n)).ok()?;
        let mut buf = vec![0u8; n as usize];
        f.read_exact(&mut buf).ok()?;
        let t = last_message_at(&String::from_utf8_lossy(&buf));
        if t.is_some() || n == size {
            return t;
        }
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::core::config_dirs::ClaudeConfigDir;
    use crate::core::session::test_support::{set_mtime, tmp};
    use serde_json::json;

    /// A config dir as list_claude_config_dirs would report it.
    fn cfg(root: &str, backend: Option<&str>) -> ClaudeConfigDir {
        ClaudeConfigDir { root: root.into(), projects_root: pjoin(root, "projects"), backend: backend.map(String::from) }
    }
    fn dirs(v: &[&ClaudeConfigDir]) -> ConfigDirScope {
        ConfigDirScope::Dirs(v.iter().map(|c| (*c).clone()).collect())
    }

    fn write_transcript(projects_root: &str, dir_for_slug: &str, id: &str, lines: &[String], mtime_sec: Option<u64>) -> String {
        let project_dir = pjoin(projects_root, &path_to_project_slug(dir_for_slug));
        fs::create_dir_all(&project_dir).unwrap();
        let file = pjoin(&project_dir, &format!("{id}.jsonl"));
        fs::write(&file, lines.join("\n") + "\n").unwrap();
        if let Some(s) = mtime_sec {
            set_mtime(&file, s);
        }
        file
    }

    fn assistant_line(text: &str, timestamp: Option<&str>) -> String {
        let mut v = json!({ "type": "assistant" });
        if let Some(t) = timestamp {
            v["timestamp"] = json!(t);
        }
        v["message"] = json!({ "role": "assistant", "content": [{ "type": "text", "text": text }] });
        v.to_string()
    }
    fn texts(t: &[AssistantTurn]) -> Vec<&str> {
        t.iter().map(|x| x.text.as_str()).collect()
    }

    // --- parseAssistantTurns ---

    #[test]
    fn returns_assistant_text_messages_oldest_first() {
        let jsonl = [
            json!({ "type": "user", "message": { "role": "user", "content": "go" } }).to_string(),
            assistant_line("first", None),
            assistant_line("second", None),
        ]
        .join("\n");
        assert_eq!(texts(&parse_assistant_turns(&jsonl)), vec!["first", "second"]);
    }

    #[test]
    fn joins_multiple_text_blocks_in_one_message() {
        let jsonl = json!({ "message": { "role": "assistant", "content": [{ "type": "text", "text": "a" }, { "type": "text", "text": "b" }] } }).to_string();
        assert_eq!(parse_assistant_turns(&jsonl)[0].text, "a\nb");
    }

    #[test]
    fn accepts_a_plain_string_content() {
        let jsonl = json!({ "message": { "role": "assistant", "content": "plain" } }).to_string();
        assert_eq!(texts(&parse_assistant_turns(&jsonl)), vec!["plain"]);
    }

    #[test]
    fn skips_tool_only_and_thinking_only_assistant_messages() {
        let jsonl = [
            json!({ "message": { "role": "assistant", "content": [{ "type": "tool_use", "name": "Bash", "input": {} }] } }).to_string(),
            json!({ "message": { "role": "assistant", "content": [{ "type": "thinking", "thinking": "hmm" }] } }).to_string(),
            assistant_line("the answer", None),
        ]
        .join("\n");
        assert_eq!(texts(&parse_assistant_turns(&jsonl)), vec!["the answer"]);
    }

    #[test]
    fn skips_a_truncated_trailing_line_rather_than_failing() {
        let jsonl = [assistant_line("complete", None), "{\"message\":{\"role\":\"assist".to_string()].join("\n");
        assert_eq!(texts(&parse_assistant_turns(&jsonl)), vec!["complete"]);
    }

    #[test]
    fn carries_the_entry_timestamp_when_present() {
        assert_eq!(
            parse_assistant_turns(&assistant_line("x", Some("2026-09-08T10:00:00Z")))[0].timestamp.as_deref(),
            Some("2026-09-08T10:00:00Z")
        );
    }

    #[test]
    fn is_empty_for_a_transcript_with_no_assistant_messages() {
        assert!(parse_assistant_turns(&json!({ "type": "user", "message": { "role": "user", "content": "hi" } }).to_string()).is_empty());
    }

    // --- locateTranscriptFile ---

    #[test]
    fn finds_a_transcript_under_a_non_default_config_dir_and_reports_its_backend() {
        let (_g, tmp) = tmp("cctabs-transcript-");
        let enterprise = cfg(&pjoin(&tmp, ".claude-enterprise"), Some("enterprise"));
        let file = write_transcript(&enterprise.projects_root, "/work/repo", "sid-1", &[assistant_line("hi", None)], None);
        let found = locate_transcript_file("sid-1", &dirs(&[&cfg(&pjoin(&tmp, ".claude"), None), &enterprise])).unwrap().unwrap();
        assert_eq!(found.file, file);
        assert_eq!(found.origin.backend.as_deref(), Some("enterprise"));
    }

    #[test]
    fn finds_a_transcript_in_the_default_dir_with_no_backend_attached() {
        let (_g, tmp) = tmp("cctabs-transcript-");
        let dflt = cfg(&pjoin(&tmp, ".claude"), None);
        write_transcript(&dflt.projects_root, "/work/repo", "sid-2", &[assistant_line("hi", None)], None);
        let found = locate_transcript_file("sid-2", &dirs(&[&dflt])).unwrap().unwrap();
        assert!(found.origin.backend.is_none());
    }

    #[test]
    fn searches_every_project_slug_not_just_one() {
        let (_g, tmp) = tmp("cctabs-transcript-");
        let dflt = cfg(&pjoin(&tmp, ".claude"), None);
        write_transcript(&dflt.projects_root, "/a/one", "other", &[], None);
        let wanted = write_transcript(&dflt.projects_root, "/b/two", "sid-3", &[assistant_line("hi", None)], None);
        assert_eq!(locate_transcript_file("sid-3", &dirs(&[&dflt])).unwrap().unwrap().file, wanted);
    }

    #[test]
    fn prefers_the_newest_when_the_same_id_exists_under_two_roots() {
        let (_g, tmp) = tmp("cctabs-transcript-");
        let a = cfg(&pjoin(&tmp, ".claude"), None);
        let b = cfg(&pjoin(&tmp, ".claude-other"), Some("other"));
        write_transcript(&a.projects_root, "/work/repo", "dup", &[assistant_line("old", None)], Some(1000));
        let newer = write_transcript(&b.projects_root, "/work/repo", "dup", &[assistant_line("new", None)], Some(9000));
        assert_eq!(locate_transcript_file("dup", &dirs(&[&a, &b])).unwrap().unwrap().file, newer);
    }

    #[test]
    fn returns_none_for_an_unknown_id_and_for_an_empty_one() {
        let (_g, tmp) = tmp("cctabs-transcript-");
        let dflt = cfg(&pjoin(&tmp, ".claude"), None);
        fs::create_dir_all(&dflt.projects_root).unwrap();
        assert!(locate_transcript_file("nope", &dirs(&[&dflt])).unwrap().is_none());
        assert!(locate_transcript_file("", &dirs(&[&dflt])).unwrap().is_none());
    }

    #[test]
    fn tolerates_a_config_dir_that_does_not_exist_on_disk() {
        let (_g, tmp) = tmp("cctabs-transcript-");
        let missing = cfg(&pjoin(&tmp, "absent"), None);
        assert!(locate_transcript_file("any", &dirs(&[&missing])).unwrap().is_none());
    }

    #[test]
    fn read_assistant_turns_reads_a_file_from_disk() {
        let (_g, tmp) = tmp("cctabs-transcript-");
        let dflt = cfg(&pjoin(&tmp, ".claude"), None);
        let file = write_transcript(&dflt.projects_root, "/work/repo", "sid", &[assistant_line("one", None), assistant_line("two", None)], None);
        assert_eq!(texts(&read_assistant_turns(&file).unwrap()), vec!["one", "two"]);
    }

    // --- countSessionsInDir ---

    #[test]
    fn counts_jsonl_files_for_a_directory_across_config_dirs() {
        let (_g, tmp) = tmp("cctabs-transcript-");
        let a = cfg(&pjoin(&tmp, ".claude"), None);
        let b = cfg(&pjoin(&tmp, ".claude-other"), Some("other"));
        write_transcript(&a.projects_root, "/work/repo", "s1", &[], None);
        write_transcript(&a.projects_root, "/work/repo", "s2", &[], None);
        write_transcript(&b.projects_root, "/work/repo", "s3", &[], None);
        assert_eq!(count_sessions_in_dir("/work/repo", &dirs(&[&a, &b])), 3);
    }

    #[test]
    fn count_is_0_when_nothing_has_ever_run_there() {
        let (_g, tmp) = tmp("cctabs-transcript-");
        assert_eq!(count_sessions_in_dir("/never/used", &dirs(&[&cfg(&pjoin(&tmp, ".claude"), None)])), 0);
    }

    // --- truncateTurn ---

    #[test]
    fn leaves_text_alone_with_no_limit_or_under_the_limit() {
        assert_eq!(truncate_turn("short", None), "short");
        assert_eq!(truncate_turn("short", Some(100)), "short");
    }

    #[test]
    fn says_how_much_it_cut_rather_than_trimming_silently() {
        let out = truncate_turn("abcdefghij", Some(4));
        assert!(out.starts_with("abcd"));
        assert!(out.contains("6 more characters"));
    }

    // --- readUserMessages ---

    fn write_users(tmp: &str, lines: &[String]) -> String {
        let dflt = cfg(&pjoin(tmp, ".claude"), None);
        write_transcript(&dflt.projects_root, "/work/repo", "sid-users", lines, None)
    }

    #[test]
    fn returns_typed_user_messages_oldest_first() {
        let (_g, tmp) = tmp("cctabs-transcript-");
        let file = write_users(&tmp, &[
            json!({ "type": "user", "origin": "cli", "message": { "role": "user", "content": "first" } }).to_string(),
            assistant_line("an answer", None),
            json!({ "type": "user", "origin": "cli", "message": { "role": "user", "content": "second" } }).to_string(),
        ]);
        assert_eq!(read_user_messages(&file).unwrap(), vec!["first", "second"]);
    }

    #[test]
    fn excludes_tool_results_which_are_recorded_as_user_messages() {
        let (_g, tmp) = tmp("cctabs-transcript-");
        let file = write_users(&tmp, &[
            json!({
                "type": "user", "origin": "cli", "promptSource": "text",
                "message": { "role": "user", "content": "Read the file at /tmp/brief.txt in full" },
            })
            .to_string(),
            json!({
                "type": "user",
                "toolUseResult": { "type": "text", "file": { "filePath": "/tmp/brief.txt" } },
                "sourceToolAssistantUUID": "abc",
                "message": { "role": "user", "content": [{ "type": "tool_result", "content": "THE ENTIRE FILE CONTENTS" }] },
            })
            .to_string(),
        ]);
        assert_eq!(read_user_messages(&file).unwrap(), vec!["Read the file at /tmp/brief.txt in full"]);
    }

    #[test]
    fn excludes_a_tool_result_whose_content_is_a_bare_string() {
        let (_g, tmp) = tmp("cctabs-transcript-");
        let file = write_users(&tmp, &[
            json!({ "type": "user", "message": { "role": "user", "content": "the real message" } }).to_string(),
            json!({ "type": "user", "toolUseResult": "anything", "message": { "role": "user", "content": "file contents" } }).to_string(),
        ]);
        assert_eq!(read_user_messages(&file).unwrap(), vec!["the real message"]);
    }

    #[test]
    fn joins_multiple_text_blocks_and_skips_empty_ones() {
        let (_g, tmp) = tmp("cctabs-transcript-");
        let file = write_users(&tmp, &[
            json!({ "type": "user", "message": { "role": "user", "content": [{ "type": "text", "text": "a" }, { "type": "text", "text": "b" }] } }).to_string(),
            json!({ "type": "user", "message": { "role": "user", "content": [{ "type": "image", "source": {} }] } }).to_string(),
        ]);
        assert_eq!(read_user_messages(&file).unwrap(), vec!["a\nb"]);
    }

    #[test]
    fn user_messages_skip_a_truncated_trailing_line() {
        let (_g, tmp) = tmp("cctabs-transcript-");
        let file = write_users(&tmp, &[
            json!({ "type": "user", "message": { "role": "user", "content": "complete" } }).to_string(),
            "{\"message\":{\"role\":\"us".to_string(),
        ]);
        assert_eq!(read_user_messages(&file).unwrap(), vec!["complete"]);
    }

    #[test]
    fn user_messages_are_empty_for_a_transcript_with_no_user_messages() {
        let (_g, tmp) = tmp("cctabs-transcript-");
        assert!(read_user_messages(&write_users(&tmp, &[assistant_line("only me", None)])).unwrap().is_empty());
    }

    // --- metadata-only trailers ---

    #[test]
    fn skips_a_trailer_even_though_it_is_newer_than_the_conversation() {
        let id = "bbbb1111-2222-4333-8444-555566667777";
        let (_ga, a) = tmp("cctabs-loc-a-");
        let (_gb, b) = tmp("cctabs-loc-b-");
        let pa = Path::new(&a).join("projects").join("p1");
        let pb = Path::new(&b).join("projects").join("p2");
        fs::create_dir_all(&pa).unwrap();
        fs::create_dir_all(&pb).unwrap();
        let real = pa.join(format!("{id}.jsonl")).to_string_lossy().to_string();
        let stub = pb.join(format!("{id}.jsonl")).to_string_lossy().to_string();
        fs::write(&real, json!({ "type": "user", "sessionId": id, "message": { "content": "hi" } }).to_string() + "\n").unwrap();
        fs::write(&stub, json!({ "type": "custom-title", "customTitle": "x", "sessionId": id }).to_string() + "\n").unwrap();
        set_mtime(&real, 1_000);
        set_mtime(&stub, 2_000);
        let got = locate_transcript_file(id, &dirs(&[&cfg(&a, None), &cfg(&b, Some("other"))])).unwrap().unwrap();
        assert_eq!(got.file, real);
    }

    // --- readLines ---

    #[test]
    fn yields_every_line_across_chunk_boundaries_multi_byte_characters_intact() {
        let (_g, tmp) = tmp("cctabs-lines-");
        let f = pjoin(&tmp, "t.jsonl");
        let x50 = "x".repeat(50);
        let lines = ["{\"a\":\"åäö — ✔\"}", "", x50.as_str(), "{\"b\":\"ünïcødé\"}", "no trailing newline"];
        fs::write(&f, lines.join("\n")).unwrap();
        for chunk in [3, 7, 1024] {
            assert_eq!(read_lines_chunked(&f, chunk).unwrap().collect::<Vec<_>>(), lines);
        }
    }

    #[test]
    fn reads_the_last_message_time_from_the_tail() {
        let (_g, tmp) = tmp("cctabs-tail-");
        let f = pjoin(&tmp, "t.jsonl");
        fs::write(
            &f,
            [
                json!({ "type": "user", "timestamp": "2026-10-01T09:00:00.000Z" }).to_string(),
                json!({ "type": "custom-title", "customTitle": "x" }).to_string(),
            ]
            .join("\n")
                + "\n",
        )
        .unwrap();
        assert_eq!(read_last_message_at(&f), crate::core::restore_age::js_date_parse("2026-10-01T09:00:00.000Z"));
        assert_eq!(read_last_message_at(&pjoin(&tmp, "missing")), None);
    }
}
