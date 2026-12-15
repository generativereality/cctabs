//! Port of `src/core/session-lookup.ts`: why a tab's `session_id` is null — because "null" alone has been read as
//! three different things and acted on wrongly.
//!
//! A caller seeing `session_id: null` cannot tell whether cctabs looked and found nothing (the tab really has no
//! session), looked and *couldn't* (the project dir was unreadable), or never looked at all (the tab reported no cwd).
//! Those want opposite responses: the first is a tab to spawn fresh, the second and third are bugs to fix before
//! touching the fleet. Observed on a real fleet as a tab whose session was perfectly readable but whose transcript was
//! filed under a title that no longer matched the tab.

use std::fmt;

use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum SessionLookup {
    /// Resolved — `session_id` is set.
    Found,
    /// The tab reported no working directory, so there was nothing to look up.
    NoCwd,
    /// Searched every config dir; no session is titled after this tab.
    NotFound,
    /// The search itself threw — a permissions or filesystem problem, not an answer.
    LookupFailed,
}

impl SessionLookup {
    pub fn as_str(&self) -> &'static str {
        match self {
            SessionLookup::Found => "found",
            SessionLookup::NoCwd => "no-cwd",
            SessionLookup::NotFound => "not-found",
            SessionLookup::LookupFailed => "lookup-failed",
        }
    }
}

impl fmt::Display for SessionLookup {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SessionLookupResult {
    pub status: SessionLookup,
    /// How many transcripts exist for this tab's directory regardless of title, for the `not-found` case. `> 0` means
    /// the directory has history and it is the *name* that stopped matching — a renamed tab, not a dead one. Only set
    /// when it's the distinction that matters.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub sessions_in_dir: Option<usize>,
    /// The error text, for `lookup-failed`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub detail: Option<String>,
}

impl SessionLookupResult {
    fn of(status: SessionLookup) -> Self {
        SessionLookupResult { status, sessions_in_dir: None, detail: None }
    }
}

/// Classify one tab's session lookup. Pure, so the four outcomes are testable without a terminal or a home
/// directory. `count_in_dir` is called only when the count is the deciding factor.
pub fn classify_session_lookup(
    cwd: &str,
    found: bool,
    error: Option<&str>,
    count_in_dir: impl FnOnce() -> usize,
) -> SessionLookupResult {
    if found {
        return SessionLookupResult::of(SessionLookup::Found);
    }
    if let Some(e) = error {
        return SessionLookupResult { detail: Some(e.to_string()), ..SessionLookupResult::of(SessionLookup::LookupFailed) };
    }
    if cwd.is_empty() {
        return SessionLookupResult::of(SessionLookup::NoCwd);
    }
    SessionLookupResult { sessions_in_dir: Some(count_in_dir()), ..SessionLookupResult::of(SessionLookup::NotFound) }
}

/// One-line explanation of a lookup that produced no id, for the human view.
pub fn explain_session_lookup(r: &SessionLookupResult) -> Option<String> {
    match r.status {
        SessionLookup::Found => None,
        SessionLookup::NoCwd => {
            Some("no session id: the tab reports no working directory, so none could be looked up".into())
        }
        SessionLookup::LookupFailed => Some(format!(
            "no session id: the lookup failed ({}) — this is unknown, not absent",
            r.detail.as_deref().unwrap_or("undefined")
        )),
        SessionLookup::NotFound => Some(match r.sessions_in_dir {
            Some(n) if n > 0 => format!(
                "no session id: nothing here is titled after this tab, but {n} transcript(s) exist for its directory — it was probably renamed after Claude started"
            ),
            _ => "no session id: no Claude session has ever run in this directory".into(),
        }),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn never() -> usize {
        panic!("should not count")
    }

    #[test]
    fn reports_found_without_paying_for_a_count() {
        assert_eq!(classify_session_lookup("/repo", true, None, never), SessionLookupResult::of(SessionLookup::Found));
    }

    #[test]
    fn reports_no_cwd_when_there_was_nothing_to_look_up() {
        assert_eq!(classify_session_lookup("", false, None, never), SessionLookupResult::of(SessionLookup::NoCwd));
    }

    // The distinction the whole type exists for: a lookup that threw is UNKNOWN, not absent.
    #[test]
    fn reports_lookup_failed_with_the_error_in_preference_to_not_found() {
        let r = classify_session_lookup("/repo", false, Some("EACCES"), never);
        assert_eq!(r.status, SessionLookup::LookupFailed);
        assert_eq!(r.detail.as_deref(), Some("EACCES"));
    }

    #[test]
    fn an_error_with_no_cwd_is_still_lookup_failed() {
        assert_eq!(classify_session_lookup("", false, Some("boom"), never).status, SessionLookup::LookupFailed);
    }

    #[test]
    fn reports_not_found_with_the_directory_transcript_count() {
        assert_eq!(
            classify_session_lookup("/repo", false, None, || 4),
            SessionLookupResult { status: SessionLookup::NotFound, sessions_in_dir: Some(4), detail: None }
        );
    }

    #[test]
    fn says_nothing_for_a_resolved_session() {
        assert_eq!(explain_session_lookup(&SessionLookupResult::of(SessionLookup::Found)), None);
    }

    // "renamed" vs "never ran here" are the two readings of not-found, and they call for opposite responses.
    #[test]
    fn distinguishes_a_renamed_tab_from_a_directory_with_no_history() {
        let nf = |n| SessionLookupResult { status: SessionLookup::NotFound, sessions_in_dir: Some(n), detail: None };
        assert!(explain_session_lookup(&nf(3)).unwrap().contains("renamed"));
        assert!(explain_session_lookup(&nf(0)).unwrap().contains("has ever run"));
    }

    #[test]
    fn marks_a_failed_lookup_as_unknown_rather_than_absent() {
        let r = SessionLookupResult { status: SessionLookup::LookupFailed, sessions_in_dir: None, detail: Some("EACCES".into()) };
        assert!(explain_session_lookup(&r).unwrap().contains("unknown, not absent"));
    }

    #[test]
    fn explains_a_missing_cwd() {
        assert!(explain_session_lookup(&SessionLookupResult::of(SessionLookup::NoCwd))
            .unwrap()
            .contains("no working directory"));
    }

    #[test]
    fn serialises_as_the_ts_strings() {
        assert_eq!(serde_json::to_string(&SessionLookup::LookupFailed).unwrap(), "\"lookup-failed\"");
        assert_eq!(SessionLookup::NoCwd.to_string(), "no-cwd");
    }
}
