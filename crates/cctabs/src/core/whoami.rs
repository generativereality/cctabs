//! Port of `src/core/whoami.ts`: "Which cctabs tab am I running in?" — the question a Claude session needs answered
//! in order to attribute its own work (a PR body, a commit trailer, a status post) to something a human can find
//! again.
//!
//! Deliberately cheap. The obvious implementation goes through `cctabs sessions --json`, which resolves every tab's
//! session by scanning the transcripts in each project directory — measured at 9s warm on a 65-tab fleet with ~1.7GB
//! of history, and minutes cold. That cost is fine once; it is not fine on every PR. Nothing here reads a transcript.

use serde::Serialize;

use crate::core::worktree::{SEP, WORKTREE_SEGMENT};

/// Printed (and matched on) when the session isn't in a cctabs tab at all.
pub const UNKNOWN_TAB: &str = "unknown";

/// A tab reduced to the fields identity needs.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct WhoamiTab {
    pub tab_id: String,
    pub name: String,
    pub cwd: Option<String>,
    /// `None` = not reported; `Some(None)` = reported as no colour.
    pub color: Option<Option<String>>,
}

/// How the tab was identified, so a miss can be diagnosed rather than guessed at.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "kebab-case")]
pub enum WhoamiVia {
    /// The process-tree match.
    Pid,
    CodexSession,
    SessionSlug,
    ArgvName,
}

impl WhoamiVia {
    pub fn as_str(&self) -> &'static str {
        match self {
            WhoamiVia::Pid => "pid",
            WhoamiVia::CodexSession => "codex-session",
            WhoamiVia::SessionSlug => "session-slug",
            WhoamiVia::ArgvName => "argv-name",
        }
    }
}

#[derive(Debug, Clone, Default, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct WhoamiIdentity {
    /// Tab name, or `None` when this session isn't in a cctabs tab.
    pub tab: Option<String>,
    pub tab_id: Option<String>,
    /// The session's own id, from CLAUDE_CODE_SESSION_ID.
    pub session_id: Option<String>,
    pub cwd: Option<String>,
    /// `.claude/worktrees/<name>` when the cwd is inside a worktree. Relative, because that is the form a reader is
    /// given to check.
    pub worktree: Option<String>,
    pub via: Option<WhoamiVia>,
    /// Claude account this session belongs to, when not the default.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub backend: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub config_dir: Option<String>,
    /// As on [`WhoamiTab::color`]; `None` when no tab was found.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub color: Option<Option<String>>,
}

/// The worktree a directory sits in, as `.claude/worktrees/<name>`.
///
/// Textual, so it still answers after the worktree has been deleted — which is when a reader most wants to know what
/// the session was working on.
pub fn worktree_of(cwd: Option<&str>) -> Option<String> {
    let cwd = cwd.filter(|c| !c.is_empty())?;
    let marker = format!("{SEP}{WORKTREE_SEGMENT}{SEP}");
    let idx = cwd.find(&marker)?;
    let name = cwd[idx + marker.len()..].split(SEP).next().unwrap_or("");
    if name.is_empty() {
        None
    } else {
        Some(format!("{WORKTREE_SEGMENT}{SEP}{name}"))
    }
}

/// The inputs to [`resolve_identity`].
#[derive(Default)]
pub struct IdentityInput<'a> {
    pub session_id: Option<String>,
    pub tabs: &'a [WhoamiTab],
    /// Tab the terminal matched to our process tree, if any.
    pub current_tab_id: Option<String>,
    /// `Pid` (default) or `CodexSession`.
    pub current_tab_via: Option<WhoamiVia>,
    /// Project slug holding `session_id`'s transcript, if it was found on disk.
    pub session_slug: Option<String>,
    /// Maps a tab cwd to its project slug (injected so this stays pure).
    pub slug_of: Option<&'a dyn Fn(&str) -> String>,
    pub origin_backend: Option<String>,
    pub origin_config_dir: Option<String>,
    /// `--name` from the argv of the Claude process we are running under.
    pub own_claude_name: Option<String>,
}

/// Pick the tab this session is running in.
///
/// Two independent routes, because neither is sufficient alone:
///
///   1. `pid` — the terminal matched our process tree to a tab. Definitive when it answers: it is the tab the
///      process is actually inside.
///   2. `session-slug` — the fallback for when it doesn't answer (an SSH hop or a deep process chain can break the
///      pid walk, and the horizon convention that motivated this command warns about exactly that). We know our own
///      session id, so we know which project directory its transcript lives in; a tab whose cwd maps to that same
///      directory is us. Only accepted when exactly one tab matches — two tabs in one directory are
///      indistinguishable this way, and guessing is the thing to avoid.
///
/// Note neither route is "the focused tab". Focus is a different question and answers `false` for a background tab
/// running this command.
pub fn resolve_identity(opts: &IdentityInput) -> WhoamiIdentity {
    let nonempty = |s: &Option<String>| s.clone().filter(|v| !v.is_empty());
    let base = WhoamiIdentity {
        session_id: opts.session_id.clone(),
        backend: nonempty(&opts.origin_backend),
        config_dir: nonempty(&opts.origin_config_dir),
        ..Default::default()
    };

    let found = |tab: &WhoamiTab, via: WhoamiVia| WhoamiIdentity {
        tab: Some(tab.name.clone()),
        tab_id: Some(tab.tab_id.clone()),
        cwd: tab.cwd.clone(),
        worktree: worktree_of(tab.cwd.as_deref()),
        color: tab.color.clone(),
        via: Some(via),
        ..base.clone()
    };

    if let Some(current) = opts.current_tab_id.as_deref().filter(|c| !c.is_empty()) {
        if let Some(hit) = opts.tabs.iter().find(|t| t.tab_id == current) {
            return found(hit, opts.current_tab_via.unwrap_or(WhoamiVia::Pid));
        }
    }

    let session_slug = opts.session_slug.as_deref().filter(|s| !s.is_empty());
    if let (Some(slug), Some(slug_of)) = (session_slug, opts.slug_of) {
        let matches: Vec<&WhoamiTab> = opts
            .tabs
            .iter()
            .filter(|t| t.cwd.as_deref().is_some_and(|c| !c.is_empty() && slug_of(c) == slug))
            .collect();
        if matches.len() == 1 {
            return found(matches[0], WhoamiVia::SessionSlug);
        }
    }

    // 3. `argv-name` — the name our own Claude was launched with. This is the route that answers on a stock Tabby,
    //    where the pid walk above finds nothing because the plugin's pid for every older tab is a dead helper
    //    process (see the `stable-pid` capability). A spawn-time name goes stale when the tab is renamed, so it is
    //    taken only when exactly one tab has it and, when both are known, that tab's directory is where our
    //    transcript lives — a renamed tab whose old name now belongs to a different tab elsewhere must not be
    //    claimed.
    if let Some(own) = opts.own_claude_name.as_deref().filter(|n| !n.is_empty()) {
        let named: Vec<&WhoamiTab> = opts.tabs.iter().filter(|t| t.name == own).collect();
        if named.len() == 1 {
            let t = named[0];
            let agrees = match (session_slug, opts.slug_of, t.cwd.as_deref().filter(|c| !c.is_empty())) {
                (Some(slug), Some(slug_of), Some(cwd)) => slug_of(cwd) == slug,
                _ => true,
            };
            if agrees {
                return found(t, WhoamiVia::ArgvName);
            }
        }
    }

    base
}

#[cfg(test)]
mod tests {
    use super::*;
    use cctabs_core::records::project_slug;

    // `pathToProjectSlug` in the TS tests; for these short paths cctabs-core's `project_slug` gives the same answer.
    fn slug(p: &str) -> String {
        project_slug(p)
    }

    fn tab(id: &str, name: &str, cwd: Option<&str>) -> WhoamiTab {
        WhoamiTab { tab_id: id.into(), name: name.into(), cwd: cwd.map(Into::into), color: None }
    }

    fn tabs() -> Vec<WhoamiTab> {
        vec![
            tab("t1", "coordination", Some("/Users/x/Dev/horizon")),
            tab("t2", "dropoff-ux", Some("/Users/x/Dev/horizon/.claude/worktrees/dropoff-ux")),
            tab("t3", "other", Some("/Users/x/Dev/other")),
        ]
    }

    fn s(v: &str) -> Option<String> {
        Some(v.to_string())
    }

    #[cfg(not(windows))]
    #[test]
    fn worktree_of_names_the_worktree() {
        assert_eq!(worktree_of(Some("/Users/x/Dev/horizon/.claude/worktrees/dropoff-ux")), s(".claude/worktrees/dropoff-ux"));
        // From a subdirectory of the worktree, not just its root.
        assert_eq!(
            worktree_of(Some("/Users/x/Dev/horizon/.claude/worktrees/dropoff-ux/app/src")),
            s(".claude/worktrees/dropoff-ux")
        );
        assert_eq!(worktree_of(Some("/Users/x/Dev/horizon")), None);
        assert_eq!(worktree_of(Some("/Users/x/Dev/horizon-cache-cleanup")), None);
        // Textual: still answers for a worktree that has been deleted.
        assert_eq!(worktree_of(Some("/nonexistent/repo/.claude/worktrees/gone")), s(".claude/worktrees/gone"));
        assert_eq!(worktree_of(Some("/Users/x/worktrees/thing")), None);
        assert_eq!(worktree_of(None), None);
        assert_eq!(worktree_of(Some("")), None);
    }

    #[cfg(not(windows))]
    #[test]
    fn uses_the_process_tree_match_when_the_terminal_supplies_one() {
        let t = tabs();
        let id = resolve_identity(&IdentityInput { session_id: s("s1"), tabs: &t, current_tab_id: s("t2"), ..Default::default() });
        assert_eq!(id.tab, s("dropoff-ux"));
        assert_eq!(id.via, Some(WhoamiVia::Pid));
        assert_eq!(id.worktree, s(".claude/worktrees/dropoff-ux"));
    }

    #[test]
    fn falls_back_to_the_sessions_own_project_slug() {
        let t = tabs();
        let id = resolve_identity(&IdentityInput {
            session_id: s("s1"),
            tabs: &t,
            session_slug: Some(slug("/Users/x/Dev/horizon/.claude/worktrees/dropoff-ux")),
            slug_of: Some(&slug),
            ..Default::default()
        });
        assert_eq!(id.tab, s("dropoff-ux"));
        assert_eq!(id.via, Some(WhoamiVia::SessionSlug));
    }

    #[test]
    fn refuses_the_fallback_when_two_tabs_share_the_directory() {
        let mut t = tabs();
        t.push(tab("t4", "coordination-2", Some("/Users/x/Dev/horizon")));
        let id = resolve_identity(&IdentityInput {
            session_id: s("s1"),
            tabs: &t,
            session_slug: Some(slug("/Users/x/Dev/horizon")),
            slug_of: Some(&slug),
            ..Default::default()
        });
        assert_eq!(id.tab, None);
        assert_eq!(id.via, None);
    }

    #[test]
    fn prefers_the_pid_match_over_the_slug_fallback() {
        let t = tabs();
        let id = resolve_identity(&IdentityInput {
            session_id: s("s1"),
            tabs: &t,
            current_tab_id: s("t3"),
            session_slug: Some(slug("/Users/x/Dev/horizon")),
            slug_of: Some(&slug),
            ..Default::default()
        });
        assert_eq!(id.tab, s("other"));
        assert_eq!(id.via, Some(WhoamiVia::Pid));
    }

    #[test]
    fn falls_back_to_its_own_claudes_name() {
        // Two tabs share one directory, so the slug route refuses — the case a stock Tabby hits for every tab older
        // than five minutes.
        let mut t = tabs();
        let cwd0 = t[0].cwd.clone().unwrap();
        t.push(tab("t4", "coordination-2", Some(&cwd0)));
        let id = resolve_identity(&IdentityInput {
            session_id: s("s1"),
            tabs: &t,
            session_slug: Some(slug(&cwd0)),
            slug_of: Some(&slug),
            own_claude_name: s("coordination-2"),
            ..Default::default()
        });
        assert_eq!(id.tab, s("coordination-2"));
        assert_eq!(id.via, Some(WhoamiVia::ArgvName));
    }

    #[test]
    fn refuses_a_stale_name_that_now_belongs_to_a_tab_in_another_directory() {
        let t = tabs();
        let id = resolve_identity(&IdentityInput {
            session_id: s("s1"),
            tabs: &t,
            session_slug: Some(slug(t[1].cwd.as_deref().unwrap())),
            slug_of: Some(&slug),
            own_claude_name: s("other"),
            ..Default::default()
        });
        assert_ne!(id.tab, s("other"));
    }

    #[test]
    fn refuses_a_name_two_tabs_share() {
        let twins = vec![tab("a", "same", Some("/p")), tab("b", "same", Some("/p"))];
        let id = resolve_identity(&IdentityInput {
            session_id: s("s1"),
            tabs: &twins,
            own_claude_name: s("same"),
            ..Default::default()
        });
        assert_eq!(id.tab, None);
    }

    #[test]
    fn reports_no_tab_rather_than_guessing() {
        let t = tabs();
        let id = resolve_identity(&IdentityInput { session_id: s("s1"), tabs: &t, ..Default::default() });
        assert_eq!(id.tab, None);
        assert_eq!(id.tab_id, None);
        assert_eq!(id.via, None);
        assert_eq!(id.session_id, s("s1"));
    }

    #[test]
    fn still_reports_the_session_id_when_there_is_no_tab_at_all() {
        let id = resolve_identity(&IdentityInput { session_id: s("s9"), tabs: &[], ..Default::default() });
        assert_eq!(id.tab, None);
        assert_eq!(id.session_id, s("s9"));
    }

    #[test]
    fn carries_the_claude_account_through() {
        let t = tabs();
        let id = resolve_identity(&IdentityInput {
            session_id: s("s1"),
            tabs: &t,
            current_tab_id: s("t1"),
            origin_backend: s("enterprise"),
            origin_config_dir: s("/Users/x/.claude-enterprise"),
            ..Default::default()
        });
        assert_eq!(id.backend, s("enterprise"));
        assert_eq!(id.config_dir, s("/Users/x/.claude-enterprise"));
    }

    #[test]
    fn never_consults_a_focused_tab_notion() {
        let t = tabs();
        let id = resolve_identity(&IdentityInput { session_id: s("s1"), tabs: &t, current_tab_id: s("t1"), ..Default::default() });
        assert_eq!(id.tab, s("coordination"));
    }

    #[test]
    fn exposes_the_sentinel_callers_match_on() {
        assert_eq!(UNKNOWN_TAB, "unknown");
    }

    #[test]
    fn carries_the_tabs_colour_as_reported() {
        let mut t = tabs();
        t[0].color = Some(None);
        t[1].color = Some(Some("blue".into()));
        let pick = |id: &str| {
            resolve_identity(&IdentityInput { tabs: &t, current_tab_id: s(id), ..Default::default() }).color
        };
        assert_eq!(pick("t1"), Some(None));
        assert_eq!(pick("t2"), Some(Some("blue".into())));
        assert_eq!(pick("t3"), None);
    }
}
