//! Port of `src/core/session-copy.ts`: copying a Claude session between config dirs.
//!
//! Copying a Claude session between config dirs is more than copying one file, and every extra piece here is
//! something that silently loses data if skipped. The ones that matter:
//!
//!   1. The sidecar directory (below) holds subagent transcripts and tool results. One real session had 357 files in
//!      it. Copying only the .jsonl leaves a conversation that resumes and has forgotten every subagent.
//!   2. Which project slug to file the copy under is a *choice*, not a given — see [`resolve_copy_target_cwd`].
//!      Reusing the source slug reproduces the dead-worktree failure in the target profile.
//!   3. A transcript that is metadata-only is not a conversation but still carries a customTitle, which is what name
//!      resolution matches on. Left in place it shadows the very session it was left behind by.
//!   4. The source account's Remote Control pointer must not travel with the copy — see [`strip_bridge_pointers`].
//!
//! `resolve_copy_target_cwd` keeps the TS rule (the LAST recorded cwd that still exists), which its tests pin;
//! cctabs-core's `records::copy_target_cwd` takes the first. `strip_bridge_pointers` is cctabs-core's
//! `records::without_bridge`, byte-identical to the TS.

use std::fs;
use std::path::Path;

use serde::Serialize;
use serde_json::Value;

pub use crate::core::transcript_kind::is_metadata_only_transcript;

use crate::core::session::{path_to_project_slug, pjoin, read_dir_names};
use crate::core::worktree::repo_root_of;

/// The directory Claude Code keeps beside a transcript, named for the session id and holding `subagents/` and
/// `tool-results/`.
///
/// Note it is matched by *name*, never by "any sibling directory": a project dir can also contain unrelated
/// directories (`memory/`, for one), and sweeping those into a session copy would be worse than missing the sidecar.
pub fn sidecar_dir_for(jsonl_path: &str) -> String {
    jsonl_path.strip_suffix(".jsonl").unwrap_or(jsonl_path).to_string()
}

/// Recursively count files under `dir` (0 when it doesn't exist).
pub fn count_files_recursive(dir: &str) -> anyhow::Result<usize> {
    if !Path::new(dir).exists() {
        return Ok(0);
    }
    let mut total = 0;
    for entry in fs::read_dir(dir)? {
        let entry = entry?;
        let full = entry.path().to_string_lossy().to_string();
        if entry.file_type()?.is_dir() {
            total += count_files_recursive(&full)?;
        } else {
            total += 1;
        }
    }
    Ok(total)
}

/// Recursively copy `src` to `dst`, returning the number of files written.
pub fn copy_dir_recursive(src: &str, dst: &str) -> anyhow::Result<usize> {
    fs::create_dir_all(dst)?;
    let mut copied = 0;
    for entry in fs::read_dir(src)? {
        let entry = entry?;
        let from = entry.path().to_string_lossy().to_string();
        let to = Path::new(dst).join(entry.file_name()).to_string_lossy().to_string();
        let ty = entry.file_type()?;
        if ty.is_dir() {
            copied += copy_dir_recursive(&from, &to)?;
        } else if ty.is_file() {
            fs::copy(&from, &to)?;
            copied += 1;
        }
        // Symlinks and sockets are skipped deliberately — Claude Code writes plain files here, and following a link
        // out of the sidecar would copy who knows what into another profile.
    }
    Ok(copied)
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "kebab-case")]
pub enum CopyReason {
    RecordedCwd,
    RepoRoot,
    Fallback,
}

impl CopyReason {
    pub fn as_str(&self) -> &'static str {
        match self {
            CopyReason::RecordedCwd => "recorded-cwd",
            CopyReason::RepoRoot => "repo-root",
            CopyReason::Fallback => "fallback",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct CopyTargetCwd {
    /// Directory whose project slug the copy should be filed under.
    pub dir: String,
    /// Why this directory, for the command to report.
    pub reason: CopyReason,
}

/// Which directory's project slug a copied session should be filed under.
///
/// Two independent traps here, both hit in practice:
///
///   - The transcript is filed under the slug of the cwd the session *started* in, but a session can move: started
///     in one worktree, `cd`'d elsewhere, ended in another. If the starting worktree has since been deleted and the
///     later one still exists, filing the copy under the transcript's own slug reproduces the dead-path problem in
///     the target profile. So we prefer the LAST recorded cwd that still exists, scanning backwards.
///   - If no recorded cwd exists any more (the usual "deleted worktree" case), fall back to the repo root.
///     `claude --resume <id>` fails with "No conversation found with session ID" when the id is filed under a slug
///     whose directory is gone, even though the transcript is right there; re-filing under the repo-root slug is
///     what makes it resumable again.
pub fn resolve_copy_target_cwd(jsonl_path: &str, fallback_cwd: Option<&str>) -> Option<CopyTargetCwd> {
    let text = fs::read(jsonl_path).map(|b| String::from_utf8_lossy(&b).to_string()).unwrap_or_default();

    // Backwards, so the common case (the newest cwd still exists) costs one parse rather than a full-file scan.
    // Distinct values only — a long session repeats its cwd on every message.
    let mut seen: std::collections::HashSet<String> = std::collections::HashSet::new();
    let mut newest: Option<String> = None;
    for line in text.split('\n').rev() {
        if line.is_empty() || !line.contains("\"cwd\"") {
            continue;
        }
        let Ok(entry) = serde_json::from_str::<Value>(line) else { continue };
        let Some(cwd) = entry.get("cwd").and_then(Value::as_str).filter(|c| !c.is_empty()) else { continue };
        if !seen.insert(cwd.to_string()) {
            continue;
        }
        if newest.is_none() {
            newest = Some(cwd.to_string());
        }
        if Path::new(cwd).exists() {
            return Some(CopyTargetCwd { dir: cwd.to_string(), reason: CopyReason::RecordedCwd });
        }
    }

    // Nothing recorded still exists. The repo root of the most recent one is the directory a human would resume
    // from.
    if let Some(newest) = newest {
        let root = repo_root_of(&newest);
        if root != newest && Path::new(&root).exists() {
            return Some(CopyTargetCwd { dir: root, reason: CopyReason::RepoRoot });
        }
    }
    if let Some(f) = fallback_cwd.filter(|f| !f.is_empty() && Path::new(f).exists()) {
        return Some(CopyTargetCwd { dir: f.to_string(), reason: CopyReason::Fallback });
    }
    None
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct SessionCopyPlan {
    pub session_id: String,
    pub source_jsonl: String,
    /// Sidecar beside the source transcript, when there is one.
    pub source_sidecar: Option<String>,
    pub sidecar_file_count: usize,
    /// Directory whose slug the copy is filed under, and why.
    pub target: CopyTargetCwd,
    pub target_project_dir: String,
    pub target_jsonl: String,
    /// True when the copy lands under a different slug than the source, i.e. the session is being relocated as well
    /// as copied. Worth reporting: it's the fix for a dead recorded cwd, and it's also the case that leaves a stale
    /// source project dir behind.
    pub relocated: bool,
}

/// The base name of the folder a file sits in (`basename(join(f, '..'))`).
pub(crate) fn parent_name(file: &str) -> String {
    Path::new(file)
        .parent()
        .and_then(|p| p.file_name())
        .map(|s| s.to_string_lossy().to_string())
        .unwrap_or_default()
}

fn base_name(p: &str) -> String {
    Path::new(p).file_name().map(|s| s.to_string_lossy().to_string()).unwrap_or_default()
}

/// The sidecar beside `jsonl` and how many files it holds, when it is a directory.
pub(crate) fn sidecar_of(jsonl: &str) -> anyhow::Result<(Option<String>, usize)> {
    let sidecar = sidecar_dir_for(jsonl);
    if Path::new(&sidecar).is_dir() {
        let n = count_files_recursive(&sidecar)?;
        Ok((Some(sidecar), n))
    } else {
        Ok((None, 0))
    }
}

/// Work out where a session copy goes without touching the filesystem, so the command can report a faithful `--dry`.
pub fn plan_session_copy(
    session_id: &str,
    source_jsonl: &str,
    target_projects_root: &str,
    fallback_cwd: Option<&str>,
) -> anyhow::Result<Option<SessionCopyPlan>> {
    let Some(target) = resolve_copy_target_cwd(source_jsonl, fallback_cwd) else { return Ok(None) };

    let (source_sidecar, sidecar_file_count) = sidecar_of(source_jsonl)?;
    let target_project_dir = pjoin(target_projects_root, &path_to_project_slug(&target.dir));
    let target_jsonl = pjoin(&target_project_dir, &format!("{session_id}.jsonl"));
    let relocated = base_name(&target_project_dir) != parent_name(source_jsonl);

    Ok(Some(SessionCopyPlan {
        session_id: session_id.to_string(),
        source_jsonl: source_jsonl.to_string(),
        source_sidecar,
        sidecar_file_count,
        target,
        target_project_dir,
        target_jsonl,
        relocated,
    }))
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SessionCopyResult {
    pub sidecar_files_copied: usize,
    /// `bridge-session` entries left out of the copy (see [`strip_bridge_pointers`]).
    pub bridge_pointers_stripped: usize,
}

/// Copy a session's transcript and sidecar into the planned location.
///
/// Always a copy, never a rename, even when `--move` was asked for: a rename within one filesystem keeps the inode,
/// so a still-running `claude` writes straight through to the moved file and two conversations interleave into one
/// unusable transcript. Removal of the source is a separate, explicitly-ordered step (see [`remove_source_session`])
/// that only runs once the source is known dead.
pub fn execute_session_copy(plan: &SessionCopyPlan, overwrite: bool) -> anyhow::Result<SessionCopyResult> {
    if Path::new(&plan.target_jsonl).exists() && !overwrite {
        anyhow::bail!("{} already exists (pass --force to overwrite)", plan.target_jsonl);
    }
    fs::create_dir_all(&plan.target_project_dir)?;
    let content = String::from_utf8_lossy(&fs::read(&plan.source_jsonl)?).to_string();
    let (copied, bridge_pointers_stripped) = strip_bridge_pointers(&content);
    if bridge_pointers_stripped > 0 {
        fs::write(&plan.target_jsonl, copied)?;
    } else {
        fs::copy(&plan.source_jsonl, &plan.target_jsonl)?;
    }

    let mut sidecar_files_copied = 0;
    if let Some(src) = &plan.source_sidecar {
        let target_sidecar = sidecar_dir_for(&plan.target_jsonl);
        sidecar_files_copied = copy_dir_recursive(src, &target_sidecar)?;
    }
    Ok(SessionCopyResult { sidecar_files_copied, bridge_pointers_stripped })
}

/// Drop the `bridge-session` entries from a transcript being copied into another profile; returns the content and
/// how many were removed.
///
/// Each one records the Remote Control session (`cse_…`) the conversation is mirrored to, and the account that owns
/// it. Claude Code reads the last one on resume and tries to reattach. In another profile that owner is a different
/// account, so Claude Code (2.1.296) vetoes the reattach as `restored_owner_mismatch`, appends a permanent
/// `history-suppression` entry, and from then on starts Remote Control with history channels suppressed — which
/// skips the customTitle and mints the session under a random `<hostname>-<adj>-<noun>` name. That is why moved tabs
/// showed the right name in Tabby and a different one in the Remote Control list, on every restart.
///
/// Claude Code's own fork does the same thing: it clears `bridgeSessionId` and the owner fields on the copy. What it
/// keeps — and so do we — is any `history-suppression` already in the source; that is a decision Claude Code made
/// about this conversation, not a pointer to someone else's session.
pub fn strip_bridge_pointers(content: &str) -> (String, usize) {
    cctabs_core::records::without_bridge(content)
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct SourceRemoval {
    pub removed_jsonl: bool,
    pub removed_sidecar: bool,
    /// A metadata-only trailer the dying process re-created, swept afterwards.
    pub swept_stub: bool,
}

/// `rmSync(p, { recursive: true, force: true })`.
fn rm_rf(p: &str) -> anyhow::Result<()> {
    match fs::symlink_metadata(p) {
        Ok(m) if m.is_dir() => fs::remove_dir_all(p)?,
        Ok(_) => fs::remove_file(p)?,
        Err(_) => {}
    }
    Ok(())
}

/// Delete a session's transcript and sidecar from the profile it was copied out of, then sweep the trailer its
/// process may have written on the way out.
///
/// The second half is not tidiness. A closing Claude Code writes a metadata trailer back to the original path
/// *after* the tab is reported closed, and that trailer carries a customTitle with a brand-new mtime — precisely the
/// artefact that shadows the session that was just moved. So: delete, then look again, and delete again if something
/// reappeared.
pub fn remove_source_session(source_jsonl: &str, session_id: &str) -> anyhow::Result<SourceRemoval> {
    let sidecar = sidecar_dir_for(source_jsonl);
    let mut result = SourceRemoval::default();

    if Path::new(&sidecar).exists() {
        rm_rf(&sidecar)?;
        result.removed_sidecar = true;
    }
    if Path::new(source_jsonl).exists() {
        rm_rf(source_jsonl)?;
        result.removed_jsonl = true;
    }

    // Re-check: only ever remove what is provably a metadata-only trailer for this exact session. Anything else is
    // left alone and reported.
    if Path::new(source_jsonl).exists() && is_metadata_only_transcript(Path::new(source_jsonl), Some(session_id)) {
        rm_rf(source_jsonl)?;
        result.swept_stub = true;
    }
    Ok(result)
}

/// Any metadata-only trailer for `session_id` still sitting at `source_jsonl`.
pub fn sweep_metadata_stub(source_jsonl: &str, session_id: &str) -> anyhow::Result<bool> {
    if !Path::new(source_jsonl).exists() {
        return Ok(false);
    }
    if !is_metadata_only_transcript(Path::new(source_jsonl), Some(session_id)) {
        return Ok(false);
    }
    rm_rf(source_jsonl)?;
    Ok(true)
}

/// Where archived project dirs go: beside `projects/`, deliberately not inside it.
pub const ARCHIVE_DIR_NAME: &str = "cctabs-archived-projects";

/// True when a project dir holds no transcripts at all any more.
pub fn project_dir_has_transcripts(project_dir: &str) -> bool {
    if !Path::new(project_dir).exists() {
        return false;
    }
    read_dir_names(project_dir).map(|n| n.iter().any(|f| f.ends_with(".jsonl"))).unwrap_or(false)
}

/// Move a stale project directory out of `projects/` entirely.
///
/// Renaming it in place is not enough, and the reason is easy to get wrong: resolution matches on the `customTitle`
/// *inside* the transcripts, not on the directory name, so a renamed directory keeps shadowing. It also treats the
/// existence of a worktree-named project dir as evidence that the worktree still exists, which is what sends a
/// restore into a deleted path. Only getting the directory out from under `projects/` fixes both.
///
/// Returns the archive path, or `None` when there was nothing to archive.
pub fn archive_project_dir(project_dir: &str, config_root: &str, stamp: &str) -> anyhow::Result<Option<String>> {
    if !Path::new(project_dir).exists() {
        return Ok(None);
    }
    let archive_root = pjoin(config_root, ARCHIVE_DIR_NAME);
    fs::create_dir_all(&archive_root)?;
    let base = base_name(project_dir);
    let mut dest = pjoin(&archive_root, &format!("{base}-{stamp}"));
    let mut n = 2;
    while Path::new(&dest).exists() {
        dest = pjoin(&archive_root, &format!("{base}-{stamp}-{n}"));
        n += 1;
    }
    fs::rename(project_dir, &dest)?;
    Ok(Some(dest))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::core::session::test_support::tmp;
    use serde_json::json;

    const SESSION: &str = "aaaaaaaa-bbbb-cccc-dddd-eeeeeeeeeeee";

    /// A conversation line carrying a cwd, as Claude Code writes them.
    fn msg(cwd: &str) -> String {
        msg_t(cwd, "user")
    }
    fn msg_t(cwd: &str, ty: &str) -> String {
        json!({ "type": ty, "cwd": cwd, "sessionId": SESSION, "message": { "role": ty, "content": "hi" } }).to_string()
    }
    fn lines(v: &[String]) -> String {
        v.iter().map(|l| format!("{l}\n")).collect()
    }
    fn exists(p: &str) -> bool {
        Path::new(p).exists()
    }

    #[cfg(not(windows))]
    #[test]
    fn sidecar_is_the_transcript_path_minus_jsonl() {
        assert_eq!(sidecar_dir_for("/p/-slug/abc.jsonl"), "/p/-slug/abc");
    }

    // --- isMetadataOnlyTranscript ---

    fn write(dir: &str, name: &str, ls: &[String]) -> String {
        let f = pjoin(dir, name);
        fs::write(&f, lines(ls)).unwrap();
        f
    }
    fn is_meta(f: &str) -> bool {
        is_metadata_only_transcript(Path::new(f), Some(SESSION))
    }

    #[test]
    fn recognises_the_trailer_a_closing_claude_writes_back() {
        let (_g, dir) = tmp("cctabs-stub-");
        let f = write(&dir, "stub.jsonl", &[
            json!({ "type": "custom-title", "customTitle": "audit", "sessionId": SESSION }).to_string(),
            json!({ "type": "agent-name", "agentName": "x", "sessionId": SESSION }).to_string(),
            json!({ "type": "mode", "mode": "x", "sessionId": SESSION }).to_string(),
            json!({ "type": "permission-mode", "permissionMode": "plan", "sessionId": SESSION }).to_string(),
            json!({ "type": "pr-link", "prNumber": 1, "sessionId": SESSION }).to_string(),
        ]);
        assert!(is_meta(&f));
    }

    #[test]
    fn refuses_to_call_a_real_transcript_a_stub() {
        let (_g, dir) = tmp("cctabs-stub-");
        let f = write(&dir, "real.jsonl", &[
            json!({ "type": "custom-title", "customTitle": "audit", "sessionId": SESSION }).to_string(),
            msg("/tmp/repo"),
        ]);
        assert!(!is_meta(&f));
    }

    #[test]
    fn refuses_when_the_lines_belong_to_a_different_session() {
        let (_g, dir) = tmp("cctabs-stub-");
        let f = write(&dir, "other.jsonl", &[json!({ "type": "custom-title", "customTitle": "audit", "sessionId": "someone-else" }).to_string()]);
        assert!(!is_meta(&f));
    }

    #[test]
    fn refuses_on_an_unparseable_line() {
        let (_g, dir) = tmp("cctabs-stub-");
        let f = write(&dir, "broken.jsonl", &["{not json".to_string()]);
        assert!(!is_meta(&f));
    }

    #[test]
    fn is_false_for_an_empty_file() {
        let (_g, dir) = tmp("cctabs-stub-");
        assert!(!is_meta(&write(&dir, "empty.jsonl", &[])));
    }

    // --- resolveCopyTargetCwd ---

    fn wt(root: &str, name: &str) -> String {
        Path::new(root).join(".claude").join("worktrees").join(name).to_string_lossy().to_string()
    }

    #[test]
    fn prefers_the_last_recorded_cwd_that_still_exists_not_the_first() {
        let (_g, root) = tmp("cctabs-cwd-");
        let dead = wt(&root, "audit-source");
        let live = wt(&root, "conductor-jobs-access");
        fs::create_dir_all(&live).unwrap();
        let f = pjoin(&root, "t.jsonl");
        fs::write(&f, lines(&[msg(&dead), msg(&dead), msg(&live)])).unwrap();
        assert_eq!(resolve_copy_target_cwd(&f, None), Some(CopyTargetCwd { dir: live, reason: CopyReason::RecordedCwd }));
    }

    #[test]
    fn falls_back_to_the_repo_root_when_no_recorded_cwd_exists_any_more() {
        let (_g, root) = tmp("cctabs-cwd-");
        let dead = wt(&root, "gone");
        let f = pjoin(&root, "t.jsonl");
        fs::write(&f, msg(&dead) + "\n").unwrap();
        assert_eq!(resolve_copy_target_cwd(&f, None), Some(CopyTargetCwd { dir: root.clone(), reason: CopyReason::RepoRoot }));
    }

    #[test]
    fn uses_the_caller_fallback_when_the_transcript_records_nothing_usable() {
        let (_g, root) = tmp("cctabs-cwd-");
        let f = pjoin(&root, "t.jsonl");
        fs::write(&f, json!({ "type": "custom-title", "customTitle": "x" }).to_string() + "\n").unwrap();
        assert_eq!(
            resolve_copy_target_cwd(&f, Some(&root)),
            Some(CopyTargetCwd { dir: root.clone(), reason: CopyReason::Fallback })
        );
    }

    #[test]
    fn returns_none_when_there_is_nowhere_resumable_to_file_the_copy() {
        let (_g, root) = tmp("cctabs-cwd-");
        let f = pjoin(&root, "t.jsonl");
        fs::write(&f, msg("/nonexistent/path/xyz") + "\n").unwrap();
        assert_eq!(resolve_copy_target_cwd(&f, None), None);
    }

    // --- copyDirRecursive / countFilesRecursive ---

    #[test]
    fn copies_nested_subagents_and_tool_results_trees() {
        let (_g1, src) = tmp("cctabs-src-");
        let (_g2, dst_parent) = tmp("cctabs-dst-");
        let dst = pjoin(&dst_parent, "out");
        fs::create_dir_all(pjoin(&src, "subagents")).unwrap();
        fs::create_dir_all(Path::new(&src).join("tool-results").join("deep")).unwrap();
        fs::write(Path::new(&src).join("subagents").join("a.jsonl"), "a\n").unwrap();
        fs::write(Path::new(&src).join("subagents").join("b.jsonl"), "b\n").unwrap();
        fs::write(Path::new(&src).join("tool-results").join("deep").join("c.json"), "c\n").unwrap();

        assert_eq!(count_files_recursive(&src).unwrap(), 3);
        assert_eq!(copy_dir_recursive(&src, &dst).unwrap(), 3);
        assert!(Path::new(&dst).join("subagents").join("b.jsonl").exists());
        assert!(Path::new(&dst).join("tool-results").join("deep").join("c.json").exists());
    }

    #[test]
    fn counts_nothing_for_a_directory_that_does_not_exist() {
        let (_g, src) = tmp("cctabs-src-");
        assert_eq!(count_files_recursive(&pjoin(&src, "nope")).unwrap(), 0);
    }

    // --- planSessionCopy / executeSessionCopy ---

    struct Fx {
        _g: Vec<tempfile::TempDir>,
        repo: String,
        source_projects: String,
        target_projects: String,
        source_jsonl: String,
    }
    fn fx() -> Fx {
        let (g1, repo) = tmp("cctabs-repo-");
        let (g2, source_projects) = tmp("cctabs-src-projects-");
        let (g3, target_projects) = tmp("cctabs-dst-projects-");
        let slug_dir = pjoin(&source_projects, &path_to_project_slug(&repo));
        fs::create_dir_all(&slug_dir).unwrap();
        let source_jsonl = pjoin(&slug_dir, &format!("{SESSION}.jsonl"));
        fs::write(&source_jsonl, msg(&repo) + "\n").unwrap();
        Fx { _g: vec![g1, g2, g3], repo, source_projects, target_projects, source_jsonl }
    }
    impl Fx {
        fn plan(&self) -> SessionCopyPlan {
            plan_session_copy(SESSION, &self.source_jsonl, &self.target_projects, None).unwrap().unwrap()
        }
    }

    #[test]
    fn files_the_copy_under_the_same_slug_when_the_cwd_still_exists() {
        let f = fx();
        let plan = f.plan();
        assert_eq!(plan.target, CopyTargetCwd { dir: f.repo.clone(), reason: CopyReason::RecordedCwd });
        assert_eq!(plan.target_jsonl, pjoin(&pjoin(&f.target_projects, &path_to_project_slug(&f.repo)), &format!("{SESSION}.jsonl")));
        assert!(!plan.relocated);
    }

    #[test]
    fn carries_the_sidecar_across_not_just_the_transcript() {
        let f = fx();
        let sidecar = sidecar_dir_for(&f.source_jsonl);
        fs::create_dir_all(pjoin(&sidecar, "subagents")).unwrap();
        fs::write(Path::new(&sidecar).join("subagents").join("sub.jsonl"), "x\n").unwrap();

        let plan = f.plan();
        assert_eq!(plan.sidecar_file_count, 1);
        let r = execute_session_copy(&plan, false).unwrap();
        assert_eq!(r.sidecar_files_copied, 1);
        assert!(Path::new(&sidecar_dir_for(&plan.target_jsonl)).join("subagents").join("sub.jsonl").exists());
    }

    #[test]
    fn leaves_the_source_accounts_remote_control_pointer_behind_and_only_that() {
        let f = fx();
        let bridge = json!({
            "type": "bridge-session", "sessionId": SESSION, "bridgeSessionId": "cse_01Old",
            "lastSequenceNum": 0, "ownerAccountUuid": "old-acct", "ownerOrganizationUuid": "old-org",
        })
        .to_string();
        let title = json!({ "type": "custom-title", "customTitle": "mmm-win-sign", "sessionId": SESSION }).to_string();
        let suppression = json!({ "type": "history-suppression", "sessionId": SESSION, "cause": "migration" }).to_string();
        fs::write(
            &f.source_jsonl,
            [msg(&f.repo), title.clone(), bridge.clone(), suppression.clone(), bridge, msg_t(&f.repo, "assistant")].join("\n") + "\n",
        )
        .unwrap();

        let plan = f.plan();
        assert_eq!(execute_session_copy(&plan, false).unwrap().bridge_pointers_stripped, 2);
        let copied = fs::read_to_string(&plan.target_jsonl).unwrap();
        assert_eq!(copied, [msg(&f.repo), title, suppression, msg_t(&f.repo, "assistant")].join("\n") + "\n");
        assert!(fs::read_to_string(&f.source_jsonl).unwrap().contains("cse_01Old"));
    }

    #[test]
    fn refuses_to_clobber_an_existing_target_unless_told_to() {
        let f = fx();
        let plan = f.plan();
        execute_session_copy(&plan, false).unwrap();
        assert!(execute_session_copy(&plan, false).unwrap_err().to_string().contains("already exists"));
        assert!(execute_session_copy(&plan, true).is_ok());
    }

    #[test]
    fn leaves_the_source_in_place_a_copy_is_never_a_rename() {
        let f = fx();
        execute_session_copy(&f.plan(), false).unwrap();
        assert!(exists(&f.source_jsonl));
    }

    #[test]
    fn marks_a_relocation_when_the_recorded_cwd_is_gone() {
        let f = fx();
        let dead = wt(&f.repo, "gone");
        let slug_dir = pjoin(&f.source_projects, &path_to_project_slug(&dead));
        fs::create_dir_all(&slug_dir).unwrap();
        let wt_jsonl = pjoin(&slug_dir, &format!("{SESSION}.jsonl"));
        fs::write(&wt_jsonl, msg(&dead) + "\n").unwrap();

        let plan = plan_session_copy(SESSION, &wt_jsonl, &f.target_projects, None).unwrap().unwrap();
        assert_eq!(plan.target.reason, CopyReason::RepoRoot);
        assert_eq!(plan.target.dir, f.repo);
        assert!(plan.relocated);
    }

    // --- removeSourceSession ---

    #[test]
    fn removes_the_transcript_and_its_sidecar() {
        let (_g, projects) = tmp("cctabs-rm-");
        let jsonl = pjoin(&projects, &format!("{SESSION}.jsonl"));
        fs::write(&jsonl, msg("/tmp") + "\n").unwrap();
        let sidecar = sidecar_dir_for(&jsonl);
        fs::create_dir_all(&sidecar).unwrap();
        fs::write(pjoin(&sidecar, "a"), "a").unwrap();

        let r = remove_source_session(&jsonl, SESSION).unwrap();
        assert_eq!(r, SourceRemoval { removed_jsonl: true, removed_sidecar: true, swept_stub: false });
        assert!(!exists(&jsonl));
        assert!(!exists(&sidecar));
    }

    // --- sweepMetadataStub ---

    #[test]
    fn removes_a_trailer_that_reappeared_after_the_move() {
        let (_g, projects) = tmp("cctabs-sweep-");
        let jsonl = pjoin(&projects, &format!("{SESSION}.jsonl"));
        fs::write(&jsonl, json!({ "type": "custom-title", "customTitle": "x", "sessionId": SESSION }).to_string() + "\n").unwrap();
        assert!(sweep_metadata_stub(&jsonl, SESSION).unwrap());
        assert!(!exists(&jsonl));
    }

    #[test]
    fn sweep_leaves_a_real_transcript_alone() {
        let (_g, projects) = tmp("cctabs-sweep-");
        let jsonl = pjoin(&projects, &format!("{SESSION}.jsonl"));
        fs::write(&jsonl, msg("/tmp") + "\n").unwrap();
        assert!(!sweep_metadata_stub(&jsonl, SESSION).unwrap());
        assert!(exists(&jsonl));
    }

    #[test]
    fn sweep_is_a_no_op_when_nothing_reappeared() {
        let (_g, projects) = tmp("cctabs-sweep-");
        assert!(!sweep_metadata_stub(&pjoin(&projects, &format!("{SESSION}.jsonl")), SESSION).unwrap());
    }

    // --- archiveProjectDir ---

    fn archive_fx() -> (tempfile::TempDir, String, String) {
        let (g, config_root) = tmp("cctabs-cfg-");
        let project_dir = Path::new(&config_root).join("projects").join("-Users-x-repo--claude-worktrees-gone").to_string_lossy().to_string();
        fs::create_dir_all(&project_dir).unwrap();
        (g, config_root, project_dir)
    }

    #[test]
    fn moves_the_dir_out_of_projects_entirely_not_just_renames_it() {
        let (_g, config_root, project_dir) = archive_fx();
        let archived = archive_project_dir(&project_dir, &config_root, "20260820-101500").unwrap().unwrap();
        assert!(!exists(&project_dir));
        assert!(archived.starts_with(&pjoin(&config_root, ARCHIVE_DIR_NAME)));
        assert!(read_dir_names(&pjoin(&config_root, "projects")).unwrap().is_empty());
    }

    #[test]
    fn does_not_collide_when_archiving_twice_in_the_same_second() {
        let (_g, config_root, project_dir) = archive_fx();
        let first = archive_project_dir(&project_dir, &config_root, "stamp").unwrap().unwrap();
        fs::create_dir_all(&project_dir).unwrap();
        let second = archive_project_dir(&project_dir, &config_root, "stamp").unwrap().unwrap();
        assert_ne!(second, first);
        assert!(base_name(&second).ends_with("-stamp-2"));
    }

    #[test]
    fn archive_returns_none_when_there_is_nothing_there() {
        let (_g, config_root, _) = archive_fx();
        let nope = Path::new(&config_root).join("projects").join("nope").to_string_lossy().to_string();
        assert_eq!(archive_project_dir(&nope, &config_root, "stamp").unwrap(), None);
    }

    // --- projectDirHasTranscripts ---

    #[test]
    fn is_false_for_an_emptied_dir_true_once_a_transcript_is_there() {
        let (_g, dir) = tmp("cctabs-pd-");
        assert!(!project_dir_has_transcripts(&dir));
        fs::write(pjoin(&dir, "x.jsonl"), "").unwrap();
        assert!(project_dir_has_transcripts(&dir));
    }

    #[test]
    fn ignores_a_leftover_sidecar_directory() {
        let (_g, dir) = tmp("cctabs-pd-");
        fs::create_dir_all(pjoin(&dir, SESSION)).unwrap();
        assert!(!project_dir_has_transcripts(&dir));
    }

    // --- stripBridgePointers ---

    #[test]
    fn passes_a_transcript_without_pointers_through_untouched() {
        let content = msg("/r") + "\n";
        assert_eq!(strip_bridge_pointers(&content), (content.clone(), 0));
    }

    #[test]
    fn keeps_a_line_that_only_carries_bridge_session_as_a_value() {
        let other = json!({ "type": "system", "subtype": "bridge_status", "kind": "bridge-session" }).to_string();
        assert_eq!(strip_bridge_pointers(&(other.clone() + "\n")), (other + "\n", 0));
    }
}
