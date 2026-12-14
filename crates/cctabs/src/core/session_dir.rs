//! Port of `src/core/session-dir.ts`: where a session should be resumed.

use crate::core::config_dirs::resolve_path;
use crate::core::session_copy::resolve_copy_target_cwd;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SessionDir {
    /// Where to resume the session.
    pub dir: String,
    /// The directory that was proposed (a tab's cwd, a manifest's `dir`) when the transcript overruled it. `None`
    /// when they agree.
    pub overruled: Option<String>,
}

/// `a` and `b` are the same directory, or one is inside the other. Pure.
pub fn nested_or_same(a: &str, b: &str) -> bool {
    let x = resolve_path(a);
    let y = resolve_path(b);
    let sep = std::path::MAIN_SEPARATOR_STR;
    x == y || x.starts_with(&format!("{y}{sep}")) || y.starts_with(&format!("{x}{sep}"))
}

/// Where a session should be resumed: what its transcript recorded, not where a tab happens to sit.
///
/// A tab's cwd is only evidence about the shell in it. Once a session id comes from somewhere other than the tab's
/// directory — Claude's registry, its argv, a manifest — nothing ties the two together, and the wrong one is
/// self-perpetuating: the snapshot records the tab's dir, restore resumes there with `cd <dir> && claude --resume`,
/// and the next snapshot sees the same dir. Measured: a session whose whole conversation was in a notes vault came
/// back in an unrelated repo's worktree and loaded that repo's CLAUDE.md, so "commit and push" pointed at the wrong
/// repo.
///
/// The transcript's last recorded cwd that still exists wins (see `resolve_copy_target_cwd`). The proposed dir is
/// kept when it is the same directory or nested with the recorded one — the repo root of a worktree session, a
/// subdirectory — because those resume the same tree, and a manifest dir may be deliberate. When the transcript
/// records nothing usable, the proposed dir is all there is.
pub fn session_dir_from_transcript(transcript: Option<&str>, proposed: Option<&str>) -> Option<SessionDir> {
    let transcript = transcript.filter(|t| !t.is_empty());
    let proposed = proposed.filter(|p| !p.is_empty());
    let recorded = transcript.and_then(|t| resolve_copy_target_cwd(t, None));
    let Some(recorded) = recorded else {
        return proposed.map(|p| SessionDir { dir: p.to_string(), overruled: None });
    };
    let Some(proposed) = proposed else {
        return Some(SessionDir { dir: recorded.dir, overruled: None });
    };
    if nested_or_same(proposed, &recorded.dir) {
        return Some(SessionDir { dir: proposed.to_string(), overruled: None });
    }
    Some(SessionDir { dir: recorded.dir, overruled: Some(proposed.to_string()) })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::core::session::{pjoin, test_support::tmp};
    use serde_json::json;
    use std::fs;
    use std::path::Path;
    use std::sync::atomic::{AtomicUsize, Ordering};

    struct Fx {
        _g: tempfile::TempDir,
        root: String,
    }
    impl Fx {
        fn dir(&self, parts: &[&str]) -> String {
            let mut p = Path::new(&self.root).to_path_buf();
            for x in parts {
                p = p.join(x);
            }
            fs::create_dir_all(&p).unwrap();
            p.to_string_lossy().to_string()
        }
        fn transcript(&self, cwds: &[&str]) -> String {
            static N: AtomicUsize = AtomicUsize::new(0);
            let f = pjoin(&self.root, &format!("t-{}.jsonl", N.fetch_add(1, Ordering::SeqCst)));
            let body: Vec<String> = cwds
                .iter()
                .enumerate()
                .map(|(i, cwd)| json!({ "type": "user", "cwd": cwd, "timestamp": format!("2026-10-2{i}T00:00:00Z") }).to_string())
                .collect();
            fs::write(&f, body.join("\n") + "\n").unwrap();
            f
        }
    }
    fn fx() -> Fx {
        let (g, root) = tmp("session-dir-");
        Fx { _g: g, root }
    }
    fn sd(dir: &str, overruled: Option<&str>) -> Option<SessionDir> {
        Some(SessionDir { dir: dir.into(), overruled: overruled.map(String::from) })
    }

    #[test]
    fn overrules_a_tab_sitting_in_an_unrelated_repo_and_says_what_it_overruled() {
        let f = fx();
        let vault = f.dir(&["Notes Vault"]);
        let other = f.dir(&["repo", ".claude", "worktrees", "w37"]);
        assert_eq!(session_dir_from_transcript(Some(&f.transcript(&[&vault])), Some(&other)), sd(&vault, Some(&other)));
    }

    #[test]
    fn keeps_the_proposed_dir_when_it_is_the_same_tree() {
        let f = fx();
        let repo = f.dir(&["repo"]);
        let wt = f.dir(&["repo", ".claude", "worktrees", "snyk"]);
        let sub = f.dir(&["repo", ".claude", "worktrees", "snyk", "infra"]);
        assert_eq!(session_dir_from_transcript(Some(&f.transcript(&[&wt])), Some(&repo)), sd(&repo, None));
        assert_eq!(session_dir_from_transcript(Some(&f.transcript(&[&wt])), Some(&sub)), sd(&sub, None));
        assert_eq!(session_dir_from_transcript(Some(&f.transcript(&[&wt])), Some(&wt)), sd(&wt, None));
    }

    #[test]
    fn follows_a_session_that_moved_the_last_recorded_cwd_that_still_exists() {
        let f = fx();
        let a = f.dir(&["repo", ".claude", "worktrees", "a"]);
        let b = f.dir(&["repo", ".claude", "worktrees", "b"]);
        assert_eq!(session_dir_from_transcript(Some(&f.transcript(&[&a, &b])), Some(&b)), sd(&b, None));
        let elsewhere = f.dir(&["elsewhere"]);
        assert_eq!(
            session_dir_from_transcript(Some(&f.transcript(&[&a, &b])), Some(&elsewhere)),
            sd(&b, Some(&pjoin(&f.root, "elsewhere")))
        );
    }

    #[test]
    fn keeps_the_proposed_dir_when_the_transcript_records_nothing_usable() {
        let f = fx();
        let tab = f.dir(&["tab"]);
        assert_eq!(session_dir_from_transcript(None, Some(&tab)), sd(&tab, None));
        let gone = pjoin(&f.root, "gone");
        assert_eq!(session_dir_from_transcript(Some(&f.transcript(&[&gone])), Some(&tab)), sd(&tab, None));
        assert_eq!(session_dir_from_transcript(None, None), None);
    }

    #[test]
    fn takes_the_recorded_dir_when_nothing_was_proposed() {
        let f = fx();
        let vault = f.dir(&["vault"]);
        assert_eq!(session_dir_from_transcript(Some(&f.transcript(&[&vault])), None), sd(&vault, None));
    }

    #[cfg(not(windows))]
    #[test]
    fn nested_or_same_is_path_segment_aware() {
        assert!(nested_or_same("/a/b", "/a/b/c"));
        assert!(nested_or_same("/a/b/c", "/a/b"));
        assert!(!nested_or_same("/a/b", "/a/bc"));
        assert!(!nested_or_same("/a/b", "/x"));
    }
}
