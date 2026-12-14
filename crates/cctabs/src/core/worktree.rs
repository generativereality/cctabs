//! Port of `src/core/worktree.ts`: cctabs-managed git worktrees under `<repo>/.claude/worktrees/<name>`.
//!
//! `repo_root_of` / `is_worktree_path` keep the TS rule of matching the platform separator only. cctabs-core's
//! `records::repo_root_of` accepts either separator; the difference is a `\.claude\worktrees\` path on macOS/Linux
//! (or `/` on Windows), which cctabs as shipped leaves alone, so this port does too.

use std::path::Path;
use std::process::{Command, Stdio};

use serde::Serialize;

use crate::core::config::home_dir;
use crate::core::config_dirs::resolve_path;

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct WorktreeSetup {
    /// Absolute path of the worktree (`<dir>/.claude/worktrees/<name>`).
    pub worktree_path: String,
    /// Branch checked out in the worktree (`worktree-<name>`).
    pub branch_name: String,
    /// SHA actually checked out in the worktree after setup.
    pub base_sha: String,
    /// SHA of <dir>'s HEAD at setup time (what we tried to anchor to).
    pub parent_head_sha: String,
    /// True if the worktree was newly created; false if a pre-existing one was reused.
    pub created: bool,
    /// True if a branch named `worktree-<name>` already existed and was reused.
    pub reused_branch: bool,
}

/// `git -C <cwd> <args…>`, stdout trimmed; a non-zero exit is an error carrying git's stderr.
fn run_git(cwd: &str, args: &[&str]) -> anyhow::Result<String> {
    let out = Command::new("git")
        .arg("-C")
        .arg(cwd)
        .args(args)
        .stdin(Stdio::null())
        .output()?;
    if !out.status.success() {
        anyhow::bail!("{}", String::from_utf8_lossy(&out.stderr).trim().to_string());
    }
    Ok(String::from_utf8_lossy(&out.stdout).trim().to_string())
}

/// Path segment every cctabs-managed worktree lives under (`path.join('.claude', 'worktrees')`).
pub const WORKTREE_SEGMENT: &str = if cfg!(windows) { ".claude\\worktrees" } else { ".claude/worktrees" };

/// The platform separator (`path.sep`).
pub const SEP: &str = std::path::MAIN_SEPARATOR_STR;

fn marker() -> String {
    format!("{SEP}{WORKTREE_SEGMENT}{SEP}")
}

/// The repo root a directory belongs to: `<repo>/.claude/worktrees/<name>` maps back to `<repo>`, and anything else
/// is returned unchanged.
///
/// Purely textual on purpose — it has to keep working after the worktree directory itself has been deleted, which
/// is exactly when callers need it.
pub fn repo_root_of(dir: &str) -> String {
    match dir.find(&marker()) {
        Some(i) => dir[..i].to_string(),
        None => dir.to_string(),
    }
}

/// True when `dir` is a path inside `.claude/worktrees/`.
pub fn is_worktree_path(dir: &str) -> bool {
    dir.contains(&marker())
}

/// Create (or reuse) `<dir>/.claude/worktrees/<name>` anchored at <dir>'s current HEAD.
///
/// Why this exists: `claude --worktree <name>` historically does not always branch from the current HEAD — with
/// un-pushed local commits it can branch from the upstream tracking ref instead, silently producing a worktree at a
/// stale commit. cctabs creates the worktree explicitly so the new tab starts from exactly the commit the parent
/// session was working on.
pub fn setup_worktree(dir: &str, name: &str) -> anyhow::Result<WorktreeSetup> {
    // JS `dir.replace(/^~/, homedir())`.
    let expanded = match dir.strip_prefix('~') {
        Some(rest) => format!("{}{rest}", home_dir().to_string_lossy()),
        None => dir.to_string(),
    };
    let abs_dir = resolve_path(&expanded);
    let worktree_path = resolve_path(
        &Path::new(&abs_dir).join(".claude").join("worktrees").join(name).to_string_lossy(),
    );
    let branch_name = format!("worktree-{name}");

    if run_git(&abs_dir, &["rev-parse", "--is-inside-work-tree"]).is_err() {
        anyhow::bail!("Not a git repository: {abs_dir}");
    }

    let parent_head_sha = run_git(&abs_dir, &["rev-parse", "HEAD"])?;

    if Path::new(&worktree_path).exists() {
        let base_sha = run_git(&worktree_path, &["rev-parse", "HEAD"])?;
        return Ok(WorktreeSetup {
            worktree_path,
            branch_name,
            base_sha,
            parent_head_sha,
            created: false,
            reused_branch: false,
        });
    }

    let branch_exists = run_git(&abs_dir, &["show-ref", "--verify", &format!("refs/heads/{branch_name}")]).is_ok();

    let added = if branch_exists {
        run_git(&abs_dir, &["worktree", "add", &worktree_path, &branch_name])
    } else {
        run_git(&abs_dir, &["worktree", "add", "-b", &branch_name, &worktree_path, &parent_head_sha])
    };
    if let Err(e) = added {
        anyhow::bail!("git worktree add failed for {worktree_path}: {}", e.to_string().trim());
    }

    let base_sha = run_git(&worktree_path, &["rev-parse", "HEAD"])?;
    Ok(WorktreeSetup {
        worktree_path,
        branch_name,
        base_sha,
        parent_head_sha,
        created: true,
        reused_branch: branch_exists,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn git(cwd: &str, args: &[&str]) -> String {
        let out = Command::new("git")
            .arg("-C")
            .arg(cwd)
            .args(["-c", "commit.gpgsign=false"])
            .args(args)
            .stdin(Stdio::null())
            .env("GIT_AUTHOR_NAME", "t")
            .env("GIT_AUTHOR_EMAIL", "t@t")
            .env("GIT_COMMITTER_NAME", "t")
            .env("GIT_COMMITTER_EMAIL", "t@t")
            .output()
            .unwrap();
        assert!(out.status.success(), "git {args:?}: {}", String::from_utf8_lossy(&out.stderr));
        String::from_utf8_lossy(&out.stdout).trim().to_string()
    }

    struct Repo {
        _tmp: tempfile::TempDir,
        dir: String,
        main_head: String,
        next_head: String,
    }

    /// A repo with `main` at one commit and `next` two commits ahead.
    fn build_repo_on_next() -> Repo {
        let tmp = tempfile::Builder::new().prefix("cctabs-wt-").tempdir().unwrap();
        let dir = tmp.path().to_string_lossy().to_string();
        git(&dir, &["init", "-q"]);
        git(&dir, &["commit", "--allow-empty", "-q", "-m", "init main"]);
        let current = git(&dir, &["branch", "--show-current"]);
        if current != "main" {
            git(&dir, &["branch", "-m", &current, "main"]);
        }
        let main_head = git(&dir, &["rev-parse", "HEAD"]);
        git(&dir, &["switch", "-q", "-c", "next"]);
        git(&dir, &["commit", "--allow-empty", "-q", "-m", "next 1"]);
        git(&dir, &["commit", "--allow-empty", "-q", "-m", "next 2"]);
        let next_head = git(&dir, &["rev-parse", "HEAD"]);
        Repo { _tmp: tmp, dir, main_head, next_head }
    }

    fn join(a: &str, parts: &[&str]) -> String {
        let mut p = std::path::PathBuf::from(a);
        for x in parts {
            p.push(x);
        }
        p.to_string_lossy().to_string()
    }

    #[test]
    fn anchors_a_fresh_worktree_at_the_target_dirs_head() {
        let repo = build_repo_on_next();
        let r = setup_worktree(&repo.dir, "bench").unwrap();
        assert!(r.created);
        assert!(!r.reused_branch);
        assert_eq!(r.worktree_path, join(&repo.dir, &[".claude", "worktrees", "bench"]));
        assert_eq!(r.branch_name, "worktree-bench");
        assert_eq!(r.base_sha, repo.next_head);
        assert_eq!(r.parent_head_sha, repo.next_head);
        assert_eq!(git(&r.worktree_path, &["rev-parse", "HEAD"]), repo.next_head);
        assert_eq!(git(&r.worktree_path, &["branch", "--show-current"]), "worktree-bench");
    }

    #[test]
    fn reuses_an_existing_worktree_path_without_recreating() {
        let repo = build_repo_on_next();
        let first = setup_worktree(&repo.dir, "bench").unwrap();
        std::fs::write(Path::new(&first.worktree_path).join("sentinel.txt"), "still here").unwrap();
        let second = setup_worktree(&repo.dir, "bench").unwrap();
        assert!(!second.created);
        assert_eq!(second.worktree_path, first.worktree_path);
        assert_eq!(second.base_sha, repo.next_head);
        assert!(Path::new(&second.worktree_path).join("sentinel.txt").exists());
    }

    #[test]
    fn reuses_an_existing_branch_and_signals_reused_branch() {
        let repo = build_repo_on_next();
        // A prior run already claimed the worktree-bench name at a different commit.
        git(&repo.dir, &["branch", "worktree-bench", "main"]);
        let r = setup_worktree(&repo.dir, "bench").unwrap();
        assert!(r.created);
        assert!(r.reused_branch);
        assert_eq!(r.parent_head_sha, repo.next_head);
        // The worktree gets the pre-existing branch's tip, NOT the parent dir's HEAD.
        assert_eq!(r.base_sha, repo.main_head);
        assert_eq!(git(&r.worktree_path, &["branch", "--show-current"]), "worktree-bench");
    }

    #[test]
    fn throws_a_clear_error_when_target_dir_is_not_a_git_repo() {
        let non_repo = tempfile::Builder::new().prefix("cctabs-wt-nonrepo-").tempdir().unwrap();
        let e = setup_worktree(&non_repo.path().to_string_lossy(), "bench").unwrap_err();
        assert!(e.to_string().contains("Not a git repository"), "{e}");
    }

    #[test]
    fn works_from_a_detached_head() {
        let repo = build_repo_on_next();
        git(&repo.dir, &["checkout", "-q", "--detach", &repo.next_head]);
        let r = setup_worktree(&repo.dir, "detached-bench").unwrap();
        assert_eq!(r.parent_head_sha, repo.next_head);
        assert_eq!(r.base_sha, repo.next_head);
        assert_eq!(git(&r.worktree_path, &["rev-parse", "HEAD"]), repo.next_head);
    }

    #[cfg(not(windows))]
    #[test]
    fn repo_root_of_maps_and_leaves_alone() {
        assert_eq!(repo_root_of("/Users/x/Dev/horizon/.claude/worktrees/audit-source"), "/Users/x/Dev/horizon");
        assert_eq!(repo_root_of("/Users/x/Dev/horizon"), "/Users/x/Dev/horizon");
        // Purely textual: the callers that need this run precisely because the directory is gone.
        assert_eq!(repo_root_of("/nonexistent/repo/.claude/worktrees/gone"), "/nonexistent/repo");
        assert_eq!(repo_root_of("/r/.claude/worktrees/a/.claude/worktrees/b"), "/r");
        assert_eq!(repo_root_of("/Users/x/worktrees/thing"), "/Users/x/worktrees/thing");
    }

    #[cfg(not(windows))]
    #[test]
    fn is_worktree_path_recognises_a_cctabs_worktree() {
        assert!(is_worktree_path("/r/.claude/worktrees/a"));
        assert!(!is_worktree_path("/r/src"));
    }
}
