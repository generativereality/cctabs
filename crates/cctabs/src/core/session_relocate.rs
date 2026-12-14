//! Port of `src/core/session-relocate.ts`: `cctabs resume <name> <repo> -s <id>` for a session whose worktree is gone.
//!
//! Claude Code files a transcript under the slug of the cwd it started in. Once that worktree is deleted the
//! transcript is still on disk, but under a folder no live directory maps to: an older Claude Code then answers
//! `--resume` with "No conversation found", and `restore` treats the leftover worktree-named folder as evidence the
//! worktree still exists. The skill used to give a `cp` recipe for this, and a copy of only the `.jsonl` lost every
//! subagent transcript in the sidecar beside it. This plans the same move the copy helpers already make safely
//! between accounts, within one config dir.

use std::path::Path;

use crate::core::session::{path_to_project_slug, pjoin, read_dir_names};
use crate::core::session_copy::{parent_name, resolve_copy_target_cwd, sidecar_of, CopyReason, CopyTargetCwd, SessionCopyPlan};
use crate::core::transcript_kind::is_trailer_file;

/// The transcript for `session_id` anywhere under one projects root.
pub fn find_transcript_in_projects(projects_root: &str, session_id: &str) -> anyhow::Result<Option<String>> {
    if !Path::new(projects_root).exists() {
        return Ok(None);
    }
    for d in read_dir_names(projects_root)? {
        let file = pjoin(&pjoin(projects_root, &d), &format!("{session_id}.jsonl"));
        if !Path::new(&file).exists() {
            continue;
        }
        if is_trailer_file(Path::new(&file), Some(session_id)) {
            continue;
        }
        return Ok(Some(file));
    }
    Ok(None)
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum NoRelocation {
    AlreadyHere,
    NotFound,
    CwdAlive,
}

impl NoRelocation {
    pub fn as_str(&self) -> &'static str {
        match self {
            NoRelocation::AlreadyHere => "already-here",
            NoRelocation::NotFound => "not-found",
            NoRelocation::CwdAlive => "cwd-alive",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RelocationDecision {
    None(NoRelocation),
    Relocate(SessionCopyPlan),
}

/// Should resuming `session_id` into `dir` first move its transcript? Only when it is filed somewhere else AND none
/// of the directories it recorded still exists: a session filed under a live worktree is that worktree's, and moving
/// it would take it away from there. Reads only; the caller copies.
pub fn plan_resume_relocation(session_id: &str, dir: &str, projects_root: &str) -> anyhow::Result<RelocationDecision> {
    let target_project_dir = pjoin(projects_root, &path_to_project_slug(dir));
    let target_jsonl = pjoin(&target_project_dir, &format!("{session_id}.jsonl"));
    if Path::new(&target_jsonl).exists() && !is_trailer_file(Path::new(&target_jsonl), Some(session_id)) {
        return Ok(RelocationDecision::None(NoRelocation::AlreadyHere));
    }

    let source_jsonl = match find_transcript_in_projects(projects_root, session_id)? {
        Some(s) if s != target_jsonl => s,
        _ => return Ok(RelocationDecision::None(NoRelocation::NotFound)),
    };

    if resolve_copy_target_cwd(&source_jsonl, None).is_some_and(|r| r.reason == CopyReason::RecordedCwd) {
        return Ok(RelocationDecision::None(NoRelocation::CwdAlive));
    }

    let (source_sidecar, sidecar_file_count) = sidecar_of(&source_jsonl)?;
    let target_name = Path::new(&target_project_dir).file_name().map(|s| s.to_string_lossy().to_string()).unwrap_or_default();
    let relocated = target_name != parent_name(&source_jsonl);
    Ok(RelocationDecision::Relocate(SessionCopyPlan {
        session_id: session_id.to_string(),
        source_jsonl,
        source_sidecar,
        sidecar_file_count,
        target: CopyTargetCwd { dir: dir.to_string(), reason: CopyReason::Fallback },
        target_project_dir,
        target_jsonl,
        relocated,
    }))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::core::session::test_support::tmp;
    use serde_json::json;
    use std::fs;

    const SESSION: &str = "aaaaaaaa-bbbb-cccc-dddd-eeeeeeeeeeee";

    fn msg(cwd: &str) -> String {
        json!({ "type": "user", "cwd": cwd, "sessionId": SESSION, "message": { "role": "user", "content": "hi" } }).to_string()
    }

    struct Fx {
        _g: tempfile::TempDir,
        root: String,
        projects: String,
        repo: String,
    }
    fn fx() -> Fx {
        let (g, root) = tmp("cctabs-relocate-");
        let projects = pjoin(&root, "projects");
        let repo = pjoin(&root, "repo");
        fs::create_dir_all(&repo).unwrap();
        Fx { _g: g, root, projects, repo }
    }
    impl Fx {
        /// A transcript filed under `cwd`'s slug, recording `cwd`, with a sidecar.
        fn file_under(&self, cwd: &str, sidecar_files: usize) -> String {
            let pd = pjoin(&self.projects, &path_to_project_slug(cwd));
            fs::create_dir_all(&pd).unwrap();
            let f = pjoin(&pd, &format!("{SESSION}.jsonl"));
            fs::write(&f, msg(cwd) + "\n").unwrap();
            if sidecar_files > 0 {
                let sub = Path::new(&pd).join(SESSION).join("subagents");
                fs::create_dir_all(&sub).unwrap();
                for i in 0..sidecar_files {
                    fs::write(sub.join(format!("a{i}.jsonl")), "{}\n").unwrap();
                }
            }
            f
        }
        fn plan(&self) -> RelocationDecision {
            plan_resume_relocation(SESSION, &self.repo, &self.projects).unwrap()
        }
    }
    fn wt(repo: &str, name: &str) -> String {
        Path::new(repo).join(".claude").join("worktrees").join(name).to_string_lossy().to_string()
    }

    // The recipe the skill used to give, as one decision: the worktree is gone, so the session moves to the repo's
    // folder, sidecar and all.
    #[test]
    fn moves_a_session_out_of_a_deleted_worktree_with_its_sidecar() {
        let f = fx();
        let src = f.file_under(&wt(&f.repo, "feature"), 3);
        let RelocationDecision::Relocate(plan) = f.plan() else { panic!("expected relocate") };
        assert_eq!(plan.source_jsonl, src);
        assert_eq!(plan.target_jsonl, pjoin(&pjoin(&f.projects, &path_to_project_slug(&f.repo)), &format!("{SESSION}.jsonl")));
        assert_eq!(plan.sidecar_file_count, 3);
    }

    #[test]
    fn leaves_a_session_alone_when_its_worktree_still_exists() {
        let f = fx();
        let live = wt(&f.repo, "feature");
        fs::create_dir_all(&live).unwrap();
        f.file_under(&live, 0);
        assert_eq!(f.plan(), RelocationDecision::None(NoRelocation::CwdAlive));
    }

    #[test]
    fn does_nothing_when_the_session_is_already_filed_here() {
        let f = fx();
        f.file_under(&f.repo, 0);
        assert_eq!(f.plan(), RelocationDecision::None(NoRelocation::AlreadyHere));
    }

    #[test]
    fn does_nothing_for_an_id_it_cannot_find() {
        let f = fx();
        assert_eq!(f.plan(), RelocationDecision::None(NoRelocation::NotFound));
    }

    // A closing Claude writes a metadata-only trailer back to the old path; it is not the session and must not be
    // what gets moved.
    #[test]
    fn ignores_a_metadata_only_trailer() {
        let f = fx();
        let pd = pjoin(&f.projects, &path_to_project_slug(&pjoin(&f.root, "gone")));
        fs::create_dir_all(&pd).unwrap();
        fs::write(
            pjoin(&pd, &format!("{SESSION}.jsonl")),
            json!({ "type": "custom-title", "customTitle": "x", "sessionId": SESSION }).to_string() + "\n",
        )
        .unwrap();
        assert_eq!(find_transcript_in_projects(&f.projects, SESSION).unwrap(), None);
    }
}
