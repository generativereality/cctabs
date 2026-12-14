//! Port of `src/core/rename-plan.ts`: how `cctabs rename` makes a new name stick. Pure.
//!
//! A running Claude holds its title in memory and appends it to the transcript — a `custom-title` + `agent-name`
//! pair — after every turn. So a title cctabs appends behind its back lasts exactly until the next turn, and the name
//! that survives a restart is the OLD one. Measured on Claude Code 2.1.296: a cctabs-written `custom-title` was
//! followed by the previous title on the very next turn; and in the fleet, `pay-bills-2609` was re-asserted 13 times
//! after `cctabs rename … pay-bills-3009` (2026-10-05), so name-based restore missed it.
//!
//! Claude's own `/rename <name>` changes the in-memory title and writes the pair at once. Sent mid-turn it is queued
//! and applied when the turn ends — also measured. So the running case goes through Claude, and the disk append is
//! kept for a tab with no Claude running, where nothing will overwrite it.

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RenameRoute {
    /// Claude is running in the tab: have it rename itself.
    Slash { text: String },
    /// No Claude running, session known: append the title to its transcript.
    Disk,
    /// Nothing to persist — a plain shell, or a session cctabs cannot find.
    TabOnly,
}

pub fn rename_route(claude_running: bool, session_file: Option<&str>, new_name: &str) -> RenameRoute {
    if claude_running {
        return RenameRoute::Slash { text: format!("/rename {new_name}") };
    }
    if session_file.is_some_and(|f| !f.is_empty()) {
        return RenameRoute::Disk;
    }
    RenameRoute::TabOnly
}

/// Why `name` can't be a tab/session name, or `None` if it can. A control character would end the `/rename` line
/// early (a newline submits it) or be typed into the TUI as a keystroke.
pub fn invalid_name_reason(name: &str) -> Option<&'static str> {
    if name.trim().is_empty() {
        return Some("the name is empty");
    }
    if name.chars().any(|c| (c as u32) < 0x20 || c == '\x7f') {
        return Some("the name contains a control character (newline, tab, escape…)");
    }
    None
}

/// The LAST `customTitle` in a transcript's text — the one name lookup uses.
pub fn last_custom_title(jsonl: &str) -> Option<String> {
    let mut title = None;
    for line in jsonl.split('\n') {
        if !line.contains("\"custom-title\"") {
            continue;
        }
        // A torn last line doesn't parse; skip it.
        let Ok(e) = serde_json::from_str::<serde_json::Value>(line) else { continue };
        if e.get("type").and_then(|t| t.as_str()) == Some("custom-title") {
            if let Some(t) = e.get("customTitle").and_then(|t| t.as_str()) {
                title = Some(t.to_string());
            }
        }
    }
    title
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn goes_through_claude_when_it_is_running_even_with_the_transcript_in_hand() {
        // The disk append is what a running Claude overwrites on its next turn.
        assert_eq!(rename_route(true, Some("/x.jsonl"), "pay-bills-3009"), RenameRoute::Slash { text: "/rename pay-bills-3009".into() });
    }
    #[test]
    fn goes_through_claude_when_running_even_if_the_session_is_unknown() {
        assert!(matches!(rename_route(true, None, "n"), RenameRoute::Slash { .. }));
    }
    #[test]
    fn appends_to_disk_only_when_nothing_is_running_to_overwrite_it() {
        assert_eq!(rename_route(false, Some("/x.jsonl"), "n"), RenameRoute::Disk);
    }
    #[test]
    fn relabels_only_the_tab_when_there_is_no_session() {
        assert_eq!(rename_route(false, None, "n"), RenameRoute::TabOnly);
    }

    #[test]
    fn accepts_ordinary_names_spaces_included() {
        assert_eq!(invalid_name_reason("naf-release vault"), None);
    }
    #[test]
    fn rejects_empty_and_whitespace_only_names() {
        assert!(invalid_name_reason("").is_some());
        assert!(invalid_name_reason("  ").is_some());
    }
    #[test]
    fn rejects_a_newline_which_would_submit_rename_early() {
        assert!(invalid_name_reason("a\nb").is_some());
        assert!(invalid_name_reason("a\x1b").is_some());
    }

    fn t(title: &str) -> String {
        serde_json::json!({ "type": "custom-title", "customTitle": title, "sessionId": "77aef65b-10a0-48ac-9625-9a9a169b8155" }).to_string()
    }

    #[test]
    fn reads_the_last_title_not_the_first() {
        // The fleet case: cctabs' write, then the running Claude re-asserting its own.
        let jsonl = [t("pay-bills-2609"), t("pay-bills-3009"), t("pay-bills-2609")].join("\n");
        assert_eq!(last_custom_title(&jsonl).as_deref(), Some("pay-bills-2609"));
    }
    #[test]
    fn ignores_a_torn_final_line_and_lines_that_only_mention_the_type() {
        let mention = serde_json::json!({ "type": "user", "message": { "content": "\"custom-title\"" } }).to_string();
        let jsonl = [t("a"), mention, "{\"type\":\"custom-ti".to_string()].join("\n");
        assert_eq!(last_custom_title(&jsonl).as_deref(), Some("a"));
    }
    #[test]
    fn is_none_for_a_transcript_with_no_title() {
        assert_eq!(last_custom_title(""), None);
    }
}
