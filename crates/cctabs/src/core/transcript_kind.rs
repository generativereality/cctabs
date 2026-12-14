//! Port of `src/core/transcript-kind.ts`: is a transcript a conversation, or only a metadata trailer?
//!
//! Its own module, with no imports from the rest of core, because every lookup needs it — title index, id lookup,
//! transcript location, session copy — and those modules import one another.
//!
//! A closing Claude Code process writes a short trailer — `custom-title`, `agent-name`, `mode`, `permission-mode`,
//! `pr-link` — to its transcript path. If the real transcript has already been moved away, that trailer *recreates*
//! the file: a handful of lines, no messages, and a `customTitle`. It can never be resumed (`claude --resume` answers
//! "No conversation found"), yet it matches by title and by id. Measured: three such stubs, left in one Claude config
//! dir after their sessions were moved to another, made `cctabs manifest` record the wrong account, and restore
//! launched all three into an empty conversation.
//!
//! The line-by-line check is cctabs-core's `records::is_metadata_only`, which `rust-core.test.ts` showed gives the
//! same answer as the TS on every case. The file is read lossily here (as `readFileSync(…, 'utf-8')` did) rather than
//! with the crate's `is_trailer_file`, which answers `false` for a file that is not valid UTF-8.

use std::path::Path;

/// Cheap, text-level check for whether transcript content holds any message. Claude writes compact JSON, so the
/// substring is exact; used on the hot path (the title index reads every transcript in a project dir).
pub fn has_conversation_text(content: &str) -> bool {
    content.contains("\"type\":\"user\"") || content.contains("\"type\":\"assistant\"")
}

/// True when a transcript holds only metadata and no conversation. Strict: any unparseable line, or a line naming a
/// different session, answers false — it is also the gate for DELETING a stub, so it must never fire on a damaged
/// real transcript.
pub fn is_metadata_only_transcript(file: &Path, session_id: Option<&str>) -> bool {
    let Ok(bytes) = std::fs::read(file) else { return false };
    let text = String::from_utf8_lossy(&bytes);
    // TS `if (sessionId && …)`: an empty id checks nothing.
    cctabs_core::records::is_metadata_only(&text, session_id.filter(|s| !s.is_empty()))
}

/// Size above which a transcript is taken to be a conversation without reading it. Measured trailers are 1.0–1.3 KB;
/// the check exists to keep id lookups — run once per entry across a 60-tab restore, against transcripts of 20 MB and
/// more — from reading every file in full.
const TRAILER_MAX_BYTES: u64 = 64 * 1024;

/// [`is_metadata_only_transcript`], reading the file only when it is small enough to be one.
pub fn is_trailer_file(file: &Path, session_id: Option<&str>) -> bool {
    match std::fs::metadata(file) {
        Ok(m) if m.len() <= TRAILER_MAX_BYTES => is_metadata_only_transcript(file, session_id),
        _ => false,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    // rust-core.test.ts "agrees on what a metadata trailer is": the TS answers, now from this module.
    #[test]
    fn agrees_on_what_a_metadata_trailer_is() {
        let tmp = tempfile::tempdir().unwrap();
        let cases = [
            ("{\"type\":\"custom-title\",\"sessionId\":\"s1\"}\n{\"type\":\"agent-name\"}\n", true),
            ("{\"type\":\"user\"}\n", false),
            ("{\"type\":\"custom-title\",\"sessionId\":\"s2\"}\n", false),
            ("{\"type\":\"custom-title\"}\nnot json\n", false),
            ("\n", false),
        ];
        for (i, (text, want)) in cases.iter().enumerate() {
            let f = tmp.path().join(format!("t{i}.jsonl"));
            std::fs::write(&f, text).unwrap();
            assert_eq!(is_metadata_only_transcript(&f, Some("s1")), *want, "case {i}");
            assert_eq!(is_trailer_file(&f, Some("s1")), *want, "case {i}");
        }
        assert!(!is_metadata_only_transcript(&tmp.path().join("missing"), Some("s1")));
    }

    #[test]
    fn a_large_file_is_a_conversation_without_reading_it() {
        let tmp = tempfile::tempdir().unwrap();
        let f = tmp.path().join("big.jsonl");
        let line = "{\"type\":\"custom-title\",\"sessionId\":\"s1\"}\n";
        std::fs::write(&f, line.repeat(2000)).unwrap();
        assert!(is_metadata_only_transcript(&f, Some("s1")));
        assert!(!is_trailer_file(&f, Some("s1")));
    }

    #[test]
    fn conversation_text_is_a_substring_check() {
        assert!(has_conversation_text("{\"type\":\"user\",\"x\":1}"));
        assert!(has_conversation_text("{\"type\":\"assistant\"}"));
        assert!(!has_conversation_text("{\"type\": \"user\"}"));
    }
}
