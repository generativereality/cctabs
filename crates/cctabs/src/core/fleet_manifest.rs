//! Port of `src/core/fleet-manifest.ts`.
//!
//! `cctabs manifest`: turn the live session list into a restore manifest that is safe to act on.
//!
//! Every rule here is a correction a hand-built fleet manifest needed, each of which cost a measurement to find:
//!
//!   - **The calling session is excluded.** It cannot restart itself, and a restart that kills its own driver stops
//!     halfway. Matched by session id and by pid, never by tab — tab identity is the thing that fails on a stock Tabby
//!     (see the `stable-pid` capability).
//!   - **Keyed on session id, never on name.** One session carried two names — the tab's and a stale spawn-time
//!     `--name` — was listed twice, and restore spawned a second Claude onto a live `.jsonl`. So two entries resolving
//!     to one id are a collision: resolved only when a live process proves which tab owns the session, an error
//!     otherwise.
//!   - **Every dir must exist.** Restoring into a deleted worktree gives a Claude whose `Skill()` answers `Unknown
//!     skill` and whose `git` fails with `Unable to read current working directory`. A deleted *worktree* is not a
//!     lost session, though: `claude --resume <id>` finds a session by id from any directory (measured on Claude Code
//!     2.1.280 — from the repo root, a parent, an unrelated dir and `~`, every turn appended to the original
//!     transcript). So such an entry is pointed at the worktree's own repo root rather than refused.
//!   - **Every session id must have a transcript** in some config dir, or `--resume` quietly opens a fresh
//!     conversation.
//!
//! Pure: the filesystem checks are injected.

use std::collections::{HashMap, HashSet};

use serde::{Deserialize, Serialize};

use crate::core::codex::Engine;
use crate::core::fleet_state::HasSessionId;
use crate::core::session_rows::{SessionRow, SessionSource};
use crate::core::worktree::WORKTREE_SEGMENT;

/// `color` keeps "absent" (`None`) apart from a JSON `null` (`Some(None)`).
mod double_option {
    use serde::{Deserialize, Deserializer, Serialize, Serializer};
    pub fn serialize<S: Serializer>(v: &Option<Option<String>>, s: S) -> Result<S::Ok, S::Error> {
        v.serialize(s)
    }
    pub fn deserialize<'de, D: Deserializer<'de>>(d: D) -> Result<Option<Option<String>>, D::Error> {
        Ok(Some(Option::<String>::deserialize(d)?))
    }
}

/// One manifest entry — exactly the shape `restore --manifest` reads.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ManifestEntry {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub engine: Option<Engine>,
    pub name: String,
    pub dir: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub session_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub backend: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub config_dir: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub permission_mode: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none", with = "double_option")]
    pub color: Option<Option<String>>,
    /// The tab was suspended when captured. Restore brings it back as a placeholder, and restart leaves it alone
    /// rather than waking it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub suspended: Option<bool>,
}

impl HasSessionId for ManifestEntry {
    fn session_id(&self) -> Option<&str> {
        self.session_id.as_deref()
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum ProblemCode {
    /// The entry's directory is gone.
    MissingDir,
    /// The directory was gone and has been pointed at the fallback.
    Repointed,
    /// A deleted `.claude/worktrees/<name>`, pointed at the repo it belonged to.
    WorktreeRepointed,
    /// The id has no transcript in any config dir.
    NoTranscript,
    /// The tab's cwd is not where the session's transcript ran; the transcript's dir is used.
    TabCwdMismatch,
    /// Two or more entries resolve to one session, and nothing says which owns it.
    DuplicateSession,
    /// A collision settled by a live process — the losers are dropped.
    DuplicateSessionDropped,
    /// No session could be resolved; restoring it starts a fresh Claude.
    NoSession,
    /// Two tabs share a name, which restore cannot tell apart. An error, not a warning: restart would stop both
    /// Claudes and restore would then bring back neither, because a manifest entry carries no tab id.
    DuplicateName,
    /// The session was recovered from the running Claude's `--resume`, and its transcript is not under the entry
    /// dir's project slug — typically a session started in a subdirectory, or in a worktree since renamed. A warning,
    /// not an error: Claude Code 2.1.280 resolves `--resume <id>` across every project dir (measured), so this only
    /// bites an older Claude that looked up by slug.
    TranscriptElsewhere,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Severity {
    Error,
    Warning,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ManifestProblem {
    pub name: String,
    pub severity: Severity,
    pub code: ProblemCode,
    pub message: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Excluded {
    pub name: String,
    pub reason: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ManifestResult {
    pub entries: Vec<ManifestEntry>,
    /// Rows left out on purpose (the calling session), with why.
    pub excluded: Vec<Excluded>,
    pub problems: Vec<ManifestProblem>,
}

pub struct ManifestOptions<'a> {
    /// CLAUDE_CODE_SESSION_ID of the caller.
    pub self_session_id: Option<String>,
    /// Pid of the Claude the caller runs under.
    pub self_claude_pid: Option<u32>,
    pub self_codex_pid: Option<u32>,
    /// Keep the calling session in (only for a manifest that won't drive a restart).
    pub include_self: bool,
    /// Point entries whose dir is gone here instead of failing.
    pub repoint_missing_dirs: Option<String>,
    pub dir_exists: &'a dyn Fn(&str) -> bool,
    pub transcript_exists: &'a dyn Fn(&str, Option<Engine>) -> bool,
    /// Whether the transcript sits under `dir`'s own project slug. `None` → not checked.
    pub transcript_in_dir: Option<&'a dyn Fn(&str, &str) -> bool>,
    /// Session id → pids of live Claude processes launched on it.
    pub live_session_pids: HashMap<String, Vec<u32>>,
}

/// JS `s.slice(0, n)` on characters.
fn head(s: &str, n: usize) -> String {
    s.chars().take(n).collect()
}

fn problem(name: &str, severity: Severity, code: ProblemCode, message: String) -> ManifestProblem {
    ManifestProblem { name: name.to_string(), severity, code, message }
}

pub fn build_manifest(rows: &[SessionRow], opts: &ManifestOptions) -> ManifestResult {
    let mut excluded: Vec<Excluded> = Vec::new();
    let mut problems: Vec<ManifestProblem> = Vec::new();

    // -- the caller --
    let mut kept: Vec<&SessionRow> = Vec::new();
    for r in rows {
        let is_self = opts.self_session_id.as_deref().is_some_and(|s| !s.is_empty() && r.session_id.as_deref() == Some(s))
            || (opts.self_claude_pid.is_some() && r.claude_pid == opts.self_claude_pid)
            || (opts.self_codex_pid.is_some() && r.codex_pid == opts.self_codex_pid);
        if is_self && !opts.include_self {
            excluded.push(Excluded { name: r.name.clone(), reason: "the calling session — it cannot restart itself".into() });
            continue;
        }
        kept.push(r);
    }

    // -- one session, one entry --
    // Indices into `kept`, grouped by session id in first-seen order (the TS Map's).
    let mut by_id: Vec<(String, Vec<usize>)> = Vec::new();
    for (i, r) in kept.iter().enumerate() {
        let Some(id) = r.session_id.as_deref().filter(|s| !s.is_empty()) else { continue };
        match by_id.iter_mut().find(|(k, _)| k == id) {
            Some((_, list)) => list.push(i),
            None => by_id.push((id.to_string(), vec![i])),
        }
    }
    let mut dropped: HashSet<usize> = HashSet::new();
    let mut collided: HashSet<usize> = HashSet::new();
    for (id, group) in &by_id {
        if group.len() < 2 {
            continue;
        }
        let names = group.iter().map(|&i| format!("\"{}\"", kept[i].name)).collect::<Vec<_>>().join(", ");
        let live = opts.live_session_pids.get(id).cloned().unwrap_or_default();
        // A tab whose own Claude was launched on this id owns it. Anything else that resolved to it is a stale title
        // match (a leftover tab carrying the session's old name) and must not be restored onto a live session.
        let owners: Vec<usize> =
            group.iter().copied().filter(|&i| kept[i].codex_pid.or(kept[i].claude_pid).is_some_and(|p| live.contains(&p))).collect();
        // `profile-copy` gives another account a copy of a conversation under the same id. Each running on its own
        // account, they are two conversations, not one claimed twice.
        let accounts: HashSet<Option<&str>> = group.iter().map(|&i| kept[i].config_dir.as_deref()).collect();
        if accounts.len() == group.len() && group.iter().all(|&i| kept[i].claude_pid.is_some()) {
            continue;
        }
        if owners.len() == 1 {
            let owner = owners[0];
            for &i in group {
                if i == owner {
                    continue;
                }
                dropped.insert(i);
                problems.push(problem(
                    &kept[i].name,
                    Severity::Warning,
                    ProblemCode::DuplicateSessionDropped,
                    format!(
                        "resolves to session {}…, which \"{}\" is running — left out, so restore cannot spawn a second Claude onto it",
                        head(id, 8),
                        kept[owner].name
                    ),
                ));
            }
            continue;
        }
        for &i in group {
            collided.insert(i);
            problems.push(problem(
                &kept[i].name,
                Severity::Error,
                ProblemCode::DuplicateSession,
                format!(
                    "{names} all resolve to session {}… and no live process says which owns it — restoring more than one puts two Claudes on one transcript",
                    head(id, 8)
                ),
            ));
        }
    }

    // -- names restore can't tell apart --
    let mut name_count: HashMap<&str, usize> = HashMap::new();
    for (i, r) in kept.iter().enumerate() {
        if !dropped.contains(&i) {
            *name_count.entry(r.name.as_str()).or_default() += 1;
        }
    }

    let mut entries: Vec<ManifestEntry> = Vec::new();
    for (i, r) in kept.iter().enumerate() {
        if dropped.contains(&i) {
            continue;
        }

        if name_count.get(r.name.as_str()).copied().unwrap_or(0) > 1 {
            problems.push(problem(
                &r.name,
                Severity::Error,
                ProblemCode::DuplicateName,
                "more than one tab has this name, and restore cannot tell them apart — it would leave both alone, so a restart would stop them and bring back neither. Rename one".into(),
            ));
        }

        let mut dir = r.cwd.clone();
        let worktree_repo = if dir.is_empty() { None } else { repo_root_of_worktree(&dir) };
        if dir.is_empty() || !(opts.dir_exists)(&dir) {
            let shown = if dir.is_empty() { "(no directory)".to_string() } else { dir.clone() };
            match worktree_repo.filter(|repo| (opts.dir_exists)(repo)) {
                Some(repo) => {
                    // Claude Code removes a worktree on exit while the session stays resumable by id; the repo it came
                    // from is the one place that still means the same project.
                    problems.push(problem(
                        &r.name,
                        Severity::Warning,
                        ProblemCode::WorktreeRepointed,
                        format!("worktree {dir} is gone — resuming from its repo {repo}, so this session will work in the main checkout rather than an isolated worktree"),
                    ));
                    dir = repo;
                }
                None => match opts.repoint_missing_dirs.as_deref().filter(|d| !d.is_empty()) {
                    Some(to) => {
                        problems.push(problem(&r.name, Severity::Warning, ProblemCode::Repointed, format!("{shown} is gone — pointed at {to}")));
                        dir = to.to_string();
                    }
                    None => problems.push(problem(
                        &r.name,
                        Severity::Error,
                        ProblemCode::MissingDir,
                        format!("{shown} does not exist — a Claude restored there cannot load skills or run git. Pass --repoint-missing-dirs <dir> or recreate it"),
                    )),
                },
            }
        }

        if let Some(tab_cwd) = r.tab_cwd_mismatch.as_deref().filter(|t| !t.is_empty()) {
            problems.push(problem(
                &r.name,
                Severity::Warning,
                ProblemCode::TabCwdMismatch,
                format!(
                    "the tab sits in {tab_cwd}, but its session's transcript ran in {cwd} — the manifest resumes it in {cwd}. Check before restoring: resumed in the tab's dir, it would load that repo's CLAUDE.md and act on that repo",
                    cwd = r.cwd
                ),
            ));
        }

        let session_id = r.session_id.as_deref().filter(|s| !s.is_empty());
        if let Some(id) = session_id {
            if !(opts.transcript_exists)(id, r.engine) {
                problems.push(problem(
                    &r.name,
                    Severity::Error,
                    ProblemCode::NoTranscript,
                    format!("session {}… has no transcript in its engine’s session store — resuming it would open a fresh conversation", head(id, 8)),
                ));
            }

            if r.engine != Some(Engine::Codex)
                && matches!(r.session_source, Some(SessionSource::Argv) | Some(SessionSource::Registry))
            {
                if let Some(in_dir) = opts.transcript_in_dir {
                    if (opts.transcript_exists)(id, r.engine) && !in_dir(id, &dir) {
                        problems.push(problem(
                            &r.name,
                            Severity::Warning,
                            ProblemCode::TranscriptElsewhere,
                            format!(
                                "session {}… (from the running Claude) is filed under another directory than {} — fine on Claude Code 2.1.280+, which resumes by id from anywhere; an older Claude may not find it",
                                head(id, 8),
                                if dir.is_empty() { "(no directory)" } else { dir.as_str() }
                            ),
                        ));
                    }
                }
            }
        }

        if session_id.is_none() && !collided.contains(&i) {
            problems.push(problem(
                &r.name,
                Severity::Warning,
                ProblemCode::NoSession,
                format!("no session resolved ({}) — restoring it starts a fresh Claude, so its context cannot come back", r.session_lookup),
            ));
        }

        entries.push(ManifestEntry {
            name: r.name.clone(),
            engine: r.engine,
            dir,
            session_id: session_id.map(str::to_string),
            backend: r.backend.clone().filter(|b| !b.is_empty()),
            config_dir: r.config_dir.clone().filter(|c| !c.is_empty()),
            permission_mode: r.permission_mode.clone().filter(|p| !p.is_empty()),
            color: r.color.clone(),
            suspended: (r.status == "suspended").then_some(true),
        });
    }

    ManifestResult { entries, excluded, problems }
}

/// Drop every entry that has an error against it.
pub fn without_invalid(result: &ManifestResult) -> Vec<ManifestEntry> {
    let bad: HashSet<&str> = result.problems.iter().filter(|p| p.severity == Severity::Error).map(|p| p.name.as_str()).collect();
    result.entries.iter().filter(|e| !bad.contains(e.name.as_str())).cloned().collect()
}

/// The repository a `.claude/worktrees/<name>` path belongs to, by text — so it still answers once the worktree has
/// been deleted, which is the only time it is asked. `None` for any other path.
pub fn repo_root_of_worktree(dir: &str) -> Option<String> {
    let sep = std::path::MAIN_SEPARATOR_STR;
    let marker = format!("{sep}{WORKTREE_SEGMENT}{sep}");
    match dir.find(&marker) {
        Some(idx) if idx > 0 => Some(dir[..idx].to_string()),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::core::claude_procs::ProcMatchVia;
    use crate::core::session_lookup::SessionLookup;
    use std::cell::RefCell;

    const S1: &str = "11111111-1111-4111-8111-111111111111";
    const S2: &str = "22222222-2222-4222-8222-222222222222";
    const S3: &str = "33333333-3333-4333-8333-333333333333";
    const SELF: &str = "99999999-9999-4999-8999-999999999999";

    fn row(name: &str) -> SessionRow {
        SessionRow::new(&format!("b-{name}"), &format!("t-{name}"), name, &format!("/work/{name}"), "idle", SessionLookup::NotFound)
    }
    fn found(name: &str, id: &str) -> SessionRow {
        SessionRow { session_id: Some(id.into()), session_lookup: SessionLookup::Found, ..row(name) }
    }

    static YES: fn(&str) -> bool = |_| true;
    static YES2: fn(&str, Option<Engine>) -> bool = |_, _| true;

    fn opts<'a>() -> ManifestOptions<'a> {
        ManifestOptions {
            self_session_id: Some(SELF.into()),
            self_claude_pid: None,
            self_codex_pid: None,
            include_self: false,
            repoint_missing_dirs: None,
            dir_exists: &YES,
            transcript_exists: &YES2,
            transcript_in_dir: None,
            live_session_pids: HashMap::new(),
        }
    }
    fn codes(r: &ManifestResult) -> Vec<(String, ProblemCode, Severity)> {
        r.problems.iter().map(|p| (p.name.clone(), p.code, p.severity)).collect()
    }
    fn names(v: &[ManifestEntry]) -> Vec<&str> {
        v.iter().map(|e| e.name.as_str()).collect()
    }

    #[test]
    fn emits_what_restore_reads_carrying_origin_mode_and_colour() {
        let r = build_manifest(
            &[SessionRow {
                backend: Some("work".into()),
                config_dir: Some("/cfg".into()),
                permission_mode: Some("plan".into()),
                color: Some(Some("#0275d8".into())),
                ..found("alpha", S1)
            }],
            &opts(),
        );
        assert_eq!(
            r.entries,
            vec![ManifestEntry {
                name: "alpha".into(),
                dir: "/work/alpha".into(),
                session_id: Some(S1.into()),
                backend: Some("work".into()),
                config_dir: Some("/cfg".into()),
                permission_mode: Some("plan".into()),
                color: Some(Some("#0275d8".into())),
                ..Default::default()
            }]
        );
        assert_eq!(
            serde_json::to_value(&r.entries[0]).unwrap(),
            serde_json::json!({ "name": "alpha", "dir": "/work/alpha", "session_id": S1, "backend": "work", "config_dir": "/cfg", "permission_mode": "plan", "color": "#0275d8" })
        );
        assert!(r.problems.is_empty());
    }

    #[test]
    fn a_conversation_copied_to_another_account_is_two() {
        let on = |name: &str, pid: Option<u32>, dir: Option<&str>| SessionRow { claude_pid: pid, config_dir: dir.map(String::from), ..found(name, S1) };
        let r = build_manifest(&[on("web", Some(4), None), on("web-client", Some(5), Some("/u/.claude-client"))], &opts());
        assert_eq!(names(&r.entries), ["web", "web-client"]);
        assert!(r.problems.is_empty());
        // Not running, nothing says it isn't a stale title match.
        let r = build_manifest(&[on("web", Some(4), None), on("web-client", None, Some("/u/.claude-client"))], &opts());
        assert_eq!(r.problems.len(), 2);
    }

    #[test]
    fn leaves_the_calling_session_out_by_id_or_by_claude_pid() {
        let r = build_manifest(
            &[found("me", SELF), SessionRow { claude_pid: Some(42), ..found("me-by-pid", S2) }, found("other", S1)],
            &ManifestOptions { self_claude_pid: Some(42), ..opts() },
        );
        assert_eq!(names(&r.entries), ["other"]);
        assert_eq!(r.excluded.iter().map(|e| e.name.as_str()).collect::<Vec<_>>(), ["me", "me-by-pid"]);
    }

    #[test]
    fn keeps_the_caller_in_with_include_self() {
        let r = build_manifest(&[found("me", SELF)], &ManifestOptions { include_self: true, ..opts() });
        assert_eq!(r.entries.len(), 1);
    }

    #[test]
    fn settles_a_collision_in_favour_of_the_tab_whose_live_claude_runs_it() {
        // The measured case: a leftover tab still titled with the session's old name resolves by title to the same
        // id another tab is running.
        let r = build_manifest(
            &[
                found("old-name", S1),
                SessionRow { session_source: Some(SessionSource::Argv), claude_pid: Some(7), claude_pid_via: Some(ProcMatchVia::ShellPid), ..found("new-name", S1) },
            ],
            &ManifestOptions { live_session_pids: HashMap::from([(S1.to_string(), vec![7])]), ..opts() },
        );
        assert_eq!(names(&r.entries), ["new-name"]);
        assert_eq!(codes(&r), [("old-name".to_string(), ProblemCode::DuplicateSessionDropped, Severity::Warning)]);
    }

    #[test]
    fn fails_loudly_on_a_collision_nothing_can_settle() {
        let r = build_manifest(&[found("a", S1), found("b", S1)], &opts());
        let dup: Vec<&str> = r.problems.iter().filter(|p| p.code == ProblemCode::DuplicateSession).map(|p| p.name.as_str()).collect();
        assert_eq!(dup, ["a", "b"]);
        assert!(r.problems.iter().all(|p| p.severity == Severity::Error));
        assert!(without_invalid(&r).is_empty());
    }

    #[test]
    fn two_live_processes_on_one_id_do_not_settle_it() {
        let r = build_manifest(
            &[SessionRow { claude_pid: Some(1), ..found("a", S1) }, SessionRow { claude_pid: Some(2), ..found("b", S1) }],
            &ManifestOptions { live_session_pids: HashMap::from([(S1.to_string(), vec![1, 2])]), ..opts() },
        );
        assert_eq!(r.problems.iter().filter(|p| p.severity == Severity::Error).count(), 2);
    }

    #[test]
    fn refuses_a_missing_dir_unless_told_where_to_repoint_it() {
        let gone = |p: &str| p != "/work/gone";
        let refused = build_manifest(&[found("gone", S1)], &ManifestOptions { dir_exists: &gone, ..opts() });
        assert_eq!(codes(&refused), [("gone".to_string(), ProblemCode::MissingDir, Severity::Error)]);

        let repointed =
            build_manifest(&[found("gone", S1)], &ManifestOptions { dir_exists: &gone, repoint_missing_dirs: Some("/work".into()), ..opts() });
        assert_eq!(repointed.entries[0].dir, "/work");
        assert_eq!(codes(&repointed), [("gone".to_string(), ProblemCode::Repointed, Severity::Warning)]);
    }

    #[test]
    fn refuses_an_id_with_no_transcript_in_any_config_dir() {
        let exists = |id: &str, _: Option<Engine>| id != S3;
        let r = build_manifest(&[found("ghost", S3)], &ManifestOptions { transcript_exists: &exists, ..opts() });
        assert_eq!(codes(&r), [("ghost".to_string(), ProblemCode::NoTranscript, Severity::Error)]);
    }

    #[test]
    fn keeps_a_tab_with_no_session_but_says_its_context_cannot_come_back() {
        let r = build_manifest(&[row("fresh")], &opts());
        assert_eq!(r.entries, vec![ManifestEntry { name: "fresh".into(), dir: "/work/fresh".into(), ..Default::default() }]);
        assert_eq!(codes(&r), [("fresh".to_string(), ProblemCode::NoSession, Severity::Warning)]);
    }

    // Restore resolves a manifest entry by name alone, so two same-named tabs come back 'ambiguous' — neither
    // restored. Restart must not stop them first.
    #[test]
    fn rejects_two_tabs_sharing_a_name() {
        let r = build_manifest(&[found("twin", S1), found("twin", S2)], &opts());
        let dup: Vec<&ManifestProblem> = r.problems.iter().filter(|p| p.code == ProblemCode::DuplicateName).collect();
        assert_eq!(dup.len(), 2);
        assert!(dup.iter().all(|p| p.severity == Severity::Error));
        assert!(without_invalid(&r).is_empty());
    }

    // The argv fallback exists for a renamed worktree, whose transcript sits under the OLD slug; resuming from the
    // new dir would not find it. Measured: Claude Code 2.1.280 resumes by id from any directory, so a session filed
    // under a subdirectory's slug is still restorable from here.
    #[test]
    fn warns_but_keeps_an_argv_recovered_session_filed_under_another_dir() {
        let no = |_: &str, _: &str| false;
        let r = build_manifest(
            &[SessionRow { session_id: Some(S1.into()), session_source: Some(SessionSource::Argv), ..row("moved") }],
            &ManifestOptions { transcript_in_dir: Some(&no), ..opts() },
        );
        assert_eq!(codes(&r), [("moved".to_string(), ProblemCode::TranscriptElsewhere, Severity::Warning)]);
        assert_eq!(names(&without_invalid(&r)), ["moved"]);
    }

    #[test]
    fn points_a_deleted_worktree_at_its_own_repo() {
        if cfg!(windows) {
            return; // Unix paths; `.claude\worktrees` there.
        }
        let wt = "/work/repo/.claude/worktrees/feature";
        let exists = |p: &str| p != wt;
        let r = build_manifest(&[SessionRow { cwd: wt.into(), ..found("feature", S1) }], &ManifestOptions { dir_exists: &exists, ..opts() });
        assert_eq!(r.entries[0].dir, "/work/repo");
        assert_eq!(codes(&r), [("feature".to_string(), ProblemCode::WorktreeRepointed, Severity::Warning)]);
    }

    #[test]
    fn handles_worktrees_of_different_repos_independently() {
        if cfg!(windows) {
            return;
        }
        let (a, b) = ("/work/a/.claude/worktrees/x", "/work/b/.claude/worktrees/y");
        let exists = |p: &str| p != a && p != b;
        let r = build_manifest(
            &[SessionRow { cwd: a.into(), ..found("x", S1) }, SessionRow { cwd: b.into(), ..found("y", S2) }],
            &ManifestOptions { dir_exists: &exists, repoint_missing_dirs: Some("/elsewhere".into()), ..opts() },
        );
        assert_eq!(r.entries.iter().map(|e| e.dir.as_str()).collect::<Vec<_>>(), ["/work/a", "/work/b"]);
    }

    #[test]
    fn still_refuses_a_deleted_worktree_whose_repo_is_gone_too() {
        let wt = "/gone/repo/.claude/worktrees/feature";
        let exists = |p: &str| !p.starts_with("/gone");
        let r = build_manifest(&[SessionRow { cwd: wt.into(), ..found("feature", S1) }], &ManifestOptions { dir_exists: &exists, ..opts() });
        assert_eq!(codes(&r), [("feature".to_string(), ProblemCode::MissingDir, Severity::Error)]);
    }

    #[test]
    fn accepts_an_argv_recovered_session_whose_transcript_is_under_its_dir() {
        let yes = |_: &str, _: &str| true;
        let r = build_manifest(
            &[SessionRow { session_id: Some(S1.into()), session_source: Some(SessionSource::Argv), ..row("here") }],
            &ManifestOptions { transcript_in_dir: Some(&yes), ..opts() },
        );
        assert!(r.problems.iter().all(|p| p.severity != Severity::Error));
    }

    #[test]
    fn does_not_apply_the_slug_check_to_a_session_found_by_its_transcript() {
        let no = |_: &str, _: &str| false;
        let r = build_manifest(
            &[SessionRow { session_source: Some(SessionSource::Transcript), ..found("found", S1) }],
            &ManifestOptions { transcript_in_dir: Some(&no), ..opts() },
        );
        assert!(r.problems.iter().all(|p| p.code != ProblemCode::TranscriptElsewhere));
    }

    // -- suspended tabs --

    #[test]
    fn keeps_a_suspended_tab_flagged_so_restore_brings_it_back_asleep() {
        let r = build_manifest(
            &[SessionRow { status: "suspended".into(), session_source: Some(SessionSource::Suspended), ..found("asleep", S1) }],
            &opts(),
        );
        assert_eq!(
            r.entries,
            vec![ManifestEntry { name: "asleep".into(), dir: "/work/asleep".into(), session_id: Some(S1.into()), suspended: Some(true), ..Default::default() }]
        );
        assert!(r.problems.is_empty());
    }

    #[test]
    fn validates_codex_rollouts_with_the_engine_and_preserves_it_in_a_reboot_save() {
        let seen: RefCell<Vec<(String, Option<Engine>)>> = RefCell::new(Vec::new());
        let exists = |id: &str, engine: Option<Engine>| {
            seen.borrow_mut().push((id.to_string(), engine));
            engine == Some(Engine::Codex)
        };
        let no = |_: &str, _: &str| false;
        let result = build_manifest(
            &[SessionRow {
                engine: Some(Engine::Codex),
                session_id: Some(S1.into()),
                session_source: Some(SessionSource::Argv),
                status: "suspended".into(),
                ..row("codex")
            }],
            &ManifestOptions { transcript_exists: &exists, transcript_in_dir: Some(&no), ..opts() },
        );
        assert_eq!(*seen.borrow(), [(S1.to_string(), Some(Engine::Codex))]);
        assert!(result.problems.is_empty());
        let e = &result.entries[0];
        assert_eq!((e.engine, e.session_id.as_deref(), e.suspended), (Some(Engine::Codex), Some(S1), Some(true)));
    }

    #[test]
    fn excludes_its_own_codex_process_even_before_a_rollout_id_is_known() {
        let result = build_manifest(
            &[SessionRow { engine: Some(Engine::Codex), codex_pid: Some(123), ..row("self-codex") }],
            &ManifestOptions { self_codex_pid: Some(123), ..opts() },
        );
        assert!(result.entries.is_empty());
        assert_eq!(result.excluded.iter().map(|e| e.name.as_str()).collect::<Vec<_>>(), ["self-codex"]);
    }

    // -- tab cwd mismatch --

    #[test]
    fn warns_when_the_tab_sat_elsewhere_than_its_session_ran_and_keeps_the_transcript_dir() {
        let yes = |_: &str, _: &str| true;
        let r = build_manifest(
            &[SessionRow {
                cwd: "/home/vault".into(),
                session_source: Some(SessionSource::Registry),
                tab_cwd_mismatch: Some("/work/other/.claude/worktrees/w37".into()),
                ..found("ts", S1)
            }],
            &ManifestOptions { transcript_in_dir: Some(&yes), ..opts() },
        );
        assert_eq!(codes(&r), [("ts".to_string(), ProblemCode::TabCwdMismatch, Severity::Warning)]);
        assert!(serde_json::to_string(&r).unwrap().contains("/home/vault"));
    }
}
