//! **Session records**: where Claude Code files a session (`<config>/projects/<slug>/<id>.jsonl`, with a sidecar folder
//! `<id>/` beside it), how to find one by id across every account, the folder it worked in, and copying it into
//! another account.
//!
//! Ported from the monorepo's `core-lib/src/services/account_move.rs` (`record_cwd`, `without_bridge`, `copy_record`,
//! `projects_root`) and `core-lib/src/integrations/claude/transcript.rs` (`claude_config_dirs`, `locate`), checked
//! against cctabs' `src/core/session.ts`, `session-copy.ts`, `transcript.ts`, `transcript-kind.ts` and
//! `config-dirs.ts`. Where the two disagreed, the behaviour here is the one Claude Code's own files support; each case
//! is written down in `docs/rust-core.md`.

use std::path::{Path, PathBuf};
use std::time::SystemTime;

/// Above this many UTF-16 code units Claude Code cuts a slug and appends a hash ([`project_slug`]).
pub const SLUG_MAX: usize = 200;

/// **Claude Code's project folder name for a working folder.**
///
/// Every UTF-16 code unit that is not an ASCII letter, digit or `-` becomes `-` (Claude Code is JavaScript, so a
/// character outside the Basic Multilingual Plane, an emoji, is two code units and becomes `--`). A result longer
/// than [`SLUG_MAX`] is cut to its first 200 and gets `-<hash>`, the base-36 of the absolute value of the 32-bit
/// `h = h*31 + unit` hash of the *original* path.
///
/// Measured on Claude Code 2.1.346, 13 Dec 2026, by running `claude -p` in made-up folders: `…/emoji-😀-dir` was
/// filed as `…-emoji----dir`, and a 301-character path as its first 200 characters plus `-86qfkj`, which this
/// reproduces. Claude Code slugs the folder's *real* path (a session started in `/tmp/x` on macOS is filed as
/// `-private-tmp-x`): pass the recorded `cwd`, or [`real_dir`] of a folder.
pub fn project_slug(dir: &str) -> String {
    let units: Vec<u16> = dir.encode_utf16().collect();
    let slug: String = units
        .iter()
        .map(|&u| {
            if u < 128 && ((u as u8).is_ascii_alphanumeric() || u == b'-' as u16) {
                u as u8 as char
            } else {
                '-'
            }
        })
        .collect();
    if units.len() <= SLUG_MAX {
        return slug;
    }
    let mut h: i32 = 0;
    for &u in &units {
        h = h.wrapping_shl(5).wrapping_sub(h).wrapping_add(u as i32);
    }
    format!(
        "{}-{}",
        &slug[..SLUG_MAX],
        base36((h as i64).unsigned_abs())
    )
}

fn base36(mut n: u64) -> String {
    if n == 0 {
        return "0".into();
    }
    let digits = b"0123456789abcdefghijklmnopqrstuvwxyz";
    let mut out = Vec::new();
    while n > 0 {
        out.push(digits[(n % 36) as usize]);
        n /= 36;
    }
    out.reverse();
    String::from_utf8(out).unwrap_or_default()
}

/// **A folder's real path, as Claude Code records it**: symlinks resolved (`/tmp` → `/private/tmp` on macOS), and on
/// Windows without the `\\?\` prefix `canonicalize` adds. The path as given when it cannot be resolved.
pub fn real_dir(dir: &Path) -> String {
    match std::fs::canonicalize(dir) {
        Ok(p) => {
            let s = p.to_string_lossy().into_owned();
            match s.strip_prefix(r"\\?\UNC\") {
                Some(rest) => format!(r"\\{rest}"),
                None => s.strip_prefix(r"\\?\").map(str::to_string).unwrap_or(s),
            }
        }
        Err(_) => dir.to_string_lossy().into_owned(),
    }
}

/// **The `projects` folder of a config folder**: `<dir>/projects`, and `<home>/.claude/projects` for the person's own
/// (`None`).
pub fn projects_root(home: &Path, config_dir: Option<&Path>) -> PathBuf {
    match config_dir {
        Some(d) => d.join("projects"),
        None => home.join(".claude").join("projects"),
    }
}

/// **Every Claude config folder on this computer**, each once: `env_config_dir` (the process's `CLAUDE_CONFIG_DIR`)
/// when set, the person's own `<home>/.claude`, every account folder `<home>/.claude-<name>`, then `extra` (folders
/// cctabs' backend presets name, which may be anywhere).
///
/// The monorepo listed the first three; cctabs listed the default, its presets' folders and the environment's. A
/// session filed under an account folder that no preset names, or under a preset folder outside `~/.claude-*`, was
/// invisible to one or the other, so this is the union.
pub fn claude_config_dirs(
    home: &Path,
    env_config_dir: Option<&str>,
    extra: &[PathBuf],
) -> Vec<PathBuf> {
    let mut dirs: Vec<PathBuf> = Vec::new();
    if let Some(e) = env_config_dir.map(str::trim).filter(|e| !e.is_empty()) {
        dirs.push(PathBuf::from(e));
    }
    dirs.push(home.join(".claude"));
    dirs.extend(
        crate::accounts::accounts_in(home)
            .iter()
            .map(|a| home.join(format!(".claude-{}", a.name))),
    );
    dirs.extend(extra.iter().cloned());
    let mut seen = std::collections::HashSet::new();
    dirs.retain(|d| seen.insert(d.components().collect::<PathBuf>()));
    dirs
}

/// Entry types that make a record a conversation rather than a metadata trailer.
const CONVERSATION_TYPES: [&str; 2] = ["user", "assistant"];

/// **True when a record holds only metadata and no conversation**: the short trailer (`custom-title`, `agent-name`,
/// `permission-mode`, …) a closing Claude Code writes back to a record's path after the record was moved away. It
/// can never be resumed, yet it matches by id and by title. Strict: any line that does not parse, or names another
/// session, answers `false`, because this is also the gate for deleting a stub (cctabs `isMetadataOnlyTranscript`).
pub fn is_metadata_only(text: &str, session_id: Option<&str>) -> bool {
    let mut saw_any = false;
    for line in text.split('\n') {
        if line.trim().is_empty() {
            continue;
        }
        let Ok(v) = serde_json::from_str::<serde_json::Value>(line) else {
            return false;
        };
        saw_any = true;
        if v.get("type")
            .and_then(|t| t.as_str())
            .is_some_and(|t| CONVERSATION_TYPES.contains(&t))
        {
            return false;
        }
        if let (Some(want), Some(got)) = (session_id, v.get("sessionId")) {
            if got.as_str() != Some(want) {
                return false;
            }
        }
    }
    saw_any
}

/// Records above this size are taken to be conversations without reading them (measured trailers are 1.0–1.3 KB).
const TRAILER_MAX_BYTES: u64 = 64 * 1024;

/// [`is_metadata_only`] for a file, read only when it is small enough to be a trailer.
pub fn is_trailer_file(path: &Path, session_id: Option<&str>) -> bool {
    match std::fs::metadata(path) {
        Ok(m) if m.len() <= TRAILER_MAX_BYTES => std::fs::read_to_string(path)
            .map(|t| is_metadata_only(&t, session_id))
            .unwrap_or(false),
        _ => false,
    }
}

/// A session's record, and the config folder it was found under.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Located {
    pub path: PathBuf,
    pub config_dir: PathBuf,
    pub modified: Option<SystemTime>,
}

/// **A Claude Code session's record by its id**, across `config_dirs` and every project folder in each: the newest
/// `<id>.jsonl` that is not a metadata trailer. `None` for an id that is not a plain name (`/`, `\`, `..`) and when
/// nothing is found: never the newest file in some folder.
pub fn locate_claude(config_dirs: &[PathBuf], id: &str) -> Option<Located> {
    let id = id.trim();
    if id.is_empty() || id.contains(['/', '\\']) || id.contains("..") {
        return None;
    }
    let name = format!("{id}.jsonl");
    let mut best: Option<Located> = None;
    for config in config_dirs {
        let Ok(entries) = std::fs::read_dir(config.join("projects")) else {
            continue;
        };
        for e in entries.flatten() {
            let path = e.path().join(&name);
            let Ok(meta) = std::fs::metadata(&path) else {
                continue;
            };
            if !meta.is_file() || is_trailer_file(&path, Some(id)) {
                continue;
            }
            let modified = meta.modified().ok();
            if best.as_ref().is_none_or(|b| modified > b.modified) {
                best = Some(Located {
                    path,
                    config_dir: config.clone(),
                    modified,
                });
            }
        }
    }
    best
}

/// The distinct `cwd` values of a record, oldest first: Claude Code's top-level `cwd` on its entries, and Codex's
/// `payload.cwd` (a rollout's `session_meta` and `turn_context`).
fn cwds_in_order(text: &str) -> Vec<String> {
    let mut seen = std::collections::HashSet::new();
    text.lines()
        .filter(|l| l.contains("\"cwd\""))
        .filter_map(|l| {
            let v = serde_json::from_str::<serde_json::Value>(l).ok()?;
            v.get("cwd")
                .or_else(|| v.get("payload")?.get("cwd"))?
                .as_str()
                .map(str::to_string)
        })
        .filter(|c| !c.is_empty() && seen.insert(c.clone()))
        .collect()
}

/// **The folder a record was made in**: its *first* recorded `cwd` that still exists as a folder (Claude Code's
/// `cwd`, or a Codex rollout's `payload.cwd`). A record filed under a folder that is gone cannot be resumed from it.
///
/// The first, not the newest: Claude Code files a conversation under the folder it *started* in, so that is the one a
/// resume matches, and a session that `cd`'d into a subfolder is moved or handed over from where it started. Measured
/// on the monorepo's machine, 13 Dec 2026: a vault session that had gone into `Notes/life/home-maintenance` was handed
/// to Codex *there*, outside the vault's instructions, when the newest folder was taken (monorepo `1e84d23a1`).
pub fn record_cwd(text: &str) -> Option<String> {
    cwds_in_order(text)
        .into_iter()
        .find(|c| Path::new(c).is_dir())
}

/// `<repo>/.claude/worktrees/<name>/…` → `<repo>`; anything else unchanged. Textual, so it works after the worktree
/// is deleted (cctabs `repoRootOf`). Either separator.
pub fn repo_root_of(dir: &str) -> String {
    for marker in ["/.claude/worktrees/", "\\.claude\\worktrees\\"] {
        if let Some(i) = dir.find(marker) {
            return dir[..i].to_string();
        }
    }
    dir.to_string()
}

/// Why a copy is filed under the folder [`copy_target_cwd`] chose.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TargetReason {
    /// The record's first `cwd` that still exists ([`record_cwd`]).
    RecordedCwd,
    /// No recorded folder exists; the repo root of the newest one does (a deleted worktree).
    RepoRoot,
    /// Nothing recorded exists; the caller's folder does.
    Fallback,
}

/// **The folder a copied record is filed under** (cctabs `resolveCopyTargetCwd`, which took the newest folder): [`record_cwd`], else the repo root
/// of the newest recorded folder when only that exists, else `fallback` when it exists.
pub fn copy_target_cwd(text: &str, fallback: Option<&str>) -> Option<(String, TargetReason)> {
    if let Some(c) = record_cwd(text) {
        return Some((c, TargetReason::RecordedCwd));
    }
    if let Some(newest) = cwds_in_order(text).last() {
        let root = repo_root_of(newest);
        if &root != newest && Path::new(&root).is_dir() {
            return Some((root, TargetReason::RepoRoot));
        }
    }
    fallback
        .filter(|f| Path::new(f).is_dir())
        .map(|f| (f.to_string(), TargetReason::Fallback))
}

/// **The record without its remote-control bridge lines**, and how many were left out. A `bridge-session` entry
/// points at the source account's Remote Control session; Claude Code (2.1.296) refuses one owned by another account
/// as `restored_owner_mismatch` and suppresses the conversation's history from then on. Only lines whose `type` is
/// `bridge-session` go; a line that merely mentions the word stays.
pub fn without_bridge(text: &str) -> (String, usize) {
    if !text.contains("\"bridge-session\"") {
        return (text.to_string(), 0);
    }
    let mut removed = 0;
    let kept: Vec<&str> = text
        .split('\n')
        .filter(|l| {
            let bridge = l.contains("\"bridge-session\"")
                && serde_json::from_str::<serde_json::Value>(l)
                    .ok()
                    .is_some_and(|v| {
                        v.get("type").and_then(|t| t.as_str()) == Some("bridge-session")
                    });
            removed += bridge as usize;
            !bridge
        })
        .collect();
    (kept.join("\n"), removed)
}

/// The sidecar folder beside a record: `<id>.jsonl` → `<id>/` (helpers' records under `subagents/`, large tool
/// results under `tool-results/`).
pub fn sidecar_of(record: &Path) -> PathBuf {
    let s = record.to_string_lossy();
    PathBuf::from(s.strip_suffix(".jsonl").unwrap_or(&s).to_string())
}

fn copy_dir(from: &Path, to: &Path) -> std::io::Result<usize> {
    std::fs::create_dir_all(to)?;
    let mut n = 0;
    for e in std::fs::read_dir(from)?.flatten() {
        let (src, dst) = (e.path(), to.join(e.file_name()));
        let ty = e.file_type()?;
        if ty.is_dir() {
            n += copy_dir(&src, &dst)?;
        } else if ty.is_file() {
            std::fs::copy(&src, &dst)?;
            n += 1;
        }
        // Links are skipped: following one out of the sidecar would copy who knows what into another account.
    }
    Ok(n)
}

/// What [`copy_record`] did.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Copied {
    pub path: PathBuf,
    pub sidecar_files: usize,
    pub bridge_lines_removed: usize,
}

/// **Copy a record and its sidecar into another account's `projects` folder**, filed under `cwd`'s slug, without its
/// bridge lines. The record is written beside and renamed over, so a reader never sees half of it. Refuses a record
/// already there unless `overwrite` (cctabs refuses without `--force`; the monorepo overwrote, which a move back to an
/// account the session already ran under needs). Always a copy: the original stays.
pub fn copy_record(
    record: &Path,
    cwd: &str,
    target_projects: &Path,
    overwrite: bool,
) -> std::io::Result<Copied> {
    let dir = target_projects.join(project_slug(cwd));
    let name = record
        .file_name()
        .ok_or_else(|| std::io::Error::other("no file name"))?;
    let to = dir.join(name);
    if to.exists() && !overwrite {
        return Err(std::io::Error::new(
            std::io::ErrorKind::AlreadyExists,
            format!("{} already exists", to.display()),
        ));
    }
    std::fs::create_dir_all(&dir)?;
    let text = std::fs::read_to_string(record)?;
    let (kept, removed) = without_bridge(&text);
    let tmp = dir.join(format!(".{}.tmp", name.to_string_lossy()));
    std::fs::write(&tmp, kept)?;
    std::fs::rename(&tmp, &to)?;
    let sidecar = sidecar_of(record);
    let sidecar_files = if sidecar.is_dir() {
        copy_dir(&sidecar, &sidecar_of(&to))?
    } else {
        0
    };
    Ok(Copied {
        path: to,
        sidecar_files,
        bridge_lines_removed: removed,
    })
}

/// **The Codex rollout whose opening contains `needle`**, written since `since` (unix seconds): searched in
/// `<sessions_root>/YYYY/MM/DD/rollout-*.jsonl` for the days around `since` and `now`, in UTC and local time. Only the
/// first 2 MB of each file is read. `None` when none does, or when more than one does (refused, never chosen between).
/// A caller that asks again and again keeps a [`find_codex_rollouts`] set instead.
pub fn find_codex_rollout(
    sessions_root: &Path,
    needle: &str,
    since: i64,
    now: i64,
) -> Option<PathBuf> {
    let mut found = find_codex_rollouts(
        sessions_root,
        needle,
        since,
        now,
        &mut std::collections::HashSet::new(),
    );
    (found.len() == 1).then(|| found.pop()).flatten()
}

/// How much of a rollout's opening is read for the needle: its first lines carry Codex's own instructions, then the
/// prompt.
const CODEX_HEAD: u64 = 2 * 1024 * 1024;

/// **Every Codex rollout whose opening contains `needle`** ([`find_codex_rollout`]'s search), so the caller can tell
/// one from several (and log the second case). `not_ours` carries rollouts already found to be another session's
/// between calls: one that does not name the needle and is older than two minutes (by `now`), or already longer than
/// the head that is read, has had its prompt written and never becomes a match, so it is added and skipped next time.
/// The monorepo's daemon is asked every few seconds; keep one set per sessions root.
pub fn find_codex_rollouts(
    sessions_root: &Path,
    needle: &str,
    since: i64,
    now: i64,
    not_ours: &mut std::collections::HashSet<PathBuf>,
) -> Vec<PathBuf> {
    use chrono::{Datelike, TimeZone};
    use std::io::Read;
    let mut days: Vec<PathBuf> = Vec::new();
    for t in [since - 86_400, since, now] {
        let utc = chrono::Utc
            .timestamp_opt(t, 0)
            .single()
            .map(|d| (d.year(), d.month(), d.day()));
        let local = chrono::Local
            .timestamp_opt(t, 0)
            .single()
            .map(|d| (d.year(), d.month(), d.day()));
        for (y, m, d) in [utc, local].into_iter().flatten() {
            let dir = sessions_root
                .join(format!("{y:04}"))
                .join(format!("{m:02}"))
                .join(format!("{d:02}"));
            if !days.contains(&dir) {
                days.push(dir);
            }
        }
    }
    let at =
        |secs: i64| SystemTime::UNIX_EPOCH + std::time::Duration::from_secs(secs.max(0) as u64);
    let (since_time, settled_before) = (at(since - 120), at(now - 120));
    let mut found = Vec::new();
    for dir in days {
        let Ok(entries) = std::fs::read_dir(&dir) else {
            continue;
        };
        for e in entries.flatten() {
            let path = e.path();
            let name = e.file_name().to_string_lossy().to_string();
            if !name.starts_with("rollout-")
                || !name.ends_with(".jsonl")
                || not_ours.contains(&path)
            {
                continue;
            }
            let Ok(meta) = e.metadata() else { continue };
            if meta.modified().map(|m| m < since_time).unwrap_or(true) {
                continue;
            }
            let mut head = Vec::new();
            if std::fs::File::open(&path)
                .and_then(|f| f.take(CODEX_HEAD).read_to_end(&mut head))
                .is_err()
            {
                continue;
            }
            if String::from_utf8_lossy(&head).contains(needle) {
                found.push(path);
            } else {
                let born = meta.created().or_else(|_| meta.modified()).ok();
                if born.is_some_and(|b| b < settled_before) || meta.len() > CODEX_HEAD {
                    not_ours.insert(path);
                }
            }
        }
    }
    found
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_slug_is_every_non_alphanumeric_utf16_unit_as_a_dash() {
        assert_eq!(
            project_slug("/Users/motin/Dev/Projects/Gapminder"),
            "-Users-motin-Dev-Projects-Gapminder"
        );
        assert_eq!(
            project_slug("/Users/motin/Agent Herder"),
            "-Users-motin-Agent-Herder"
        );
        assert_eq!(
            project_slug("/Users/me/Remember This"),
            "-Users-me-Remember-This"
        );
        // Read off this Mac's ~/.claude-gapminder/projects, 13 Dec 2026.
        assert_eq!(
            project_slug("/Users/motin/Revenue Magnet · Builders"),
            "-Users-motin-Revenue-Magnet---Builders"
        );
        assert_eq!(
            project_slug("/Users/motin/Dev/Projects/the-resistance/rememberthis.ai/.claude/worktrees/mmm-dev"),
            "-Users-motin-Dev-Projects-the-resistance-rememberthis-ai--claude-worktrees-mmm-dev"
        );
        // Measured: Claude Code 2.1.346 filed a session started in `…/emoji-😀-dir` as `…-emoji----dir`.
        assert_eq!(project_slug("/x/emoji-😀-dir"), "-x-emoji----dir");
        assert_eq!(project_slug("C:\\Users\\a\\work"), "C--Users-a-work");
    }

    #[test]
    fn a_long_slug_is_cut_at_200_and_gets_claude_codes_hash() {
        // Measured: Claude Code 2.1.346 filed this 301-character path under its first 200 slug characters + `-86qfkj`.
        let p = format!(
            "/private/tmp/claude-501/s/028533602603/scratchpad/slugprobe/{}/{}",
            "a".repeat(120),
            "b".repeat(120)
        );
        let s = project_slug(&p);
        assert_eq!(s.len(), 207);
        assert!(s.ends_with("-bbbbbbbbbbbbbbbbbbb-86qfkj"), "{s}");
        assert_eq!(
            project_slug(&"a".repeat(200)),
            "a".repeat(200),
            "200 exactly is not cut"
        );
    }

    #[test]
    fn the_persons_own_projects_are_under_dot_claude() {
        let h = Path::new("/Users/a");
        assert_eq!(
            projects_root(h, None),
            PathBuf::from("/Users/a/.claude/projects")
        );
        assert_eq!(
            projects_root(h, Some(Path::new("/Users/a/.claude-x"))),
            PathBuf::from("/Users/a/.claude-x/projects")
        );
    }

    #[test]
    fn the_config_folders_are_the_environments_the_own_the_accounts_and_the_presets_each_once() {
        let home = tempfile::tempdir().unwrap();
        let h = home.path();
        std::fs::create_dir_all(h.join(".claude-dal")).unwrap();
        std::fs::create_dir_all(h.join(".claude-Not ok")).unwrap();
        let env = h.join(".claude-dal").to_string_lossy().into_owned();
        let got = claude_config_dirs(
            h,
            Some(&env),
            &[PathBuf::from("/work/claude-x"), h.join(".claude")],
        );
        assert_eq!(
            got,
            vec![
                h.join(".claude-dal"),
                h.join(".claude"),
                PathBuf::from("/work/claude-x")
            ]
        );
    }

    #[test]
    fn a_record_is_found_by_its_id_newest_first_and_a_trailer_never() {
        let home = tempfile::tempdir().unwrap();
        let (a, b) = (home.path().join(".claude"), home.path().join(".claude-x"));
        let id = "6bfb9369-dc0c-4bb3-a77b-8437e42655bd";
        std::fs::create_dir_all(a.join("projects/-w-other")).unwrap();
        std::fs::write(a.join("projects/-w-other/newer.jsonl"), "{}").unwrap();
        assert_eq!(
            locate_claude(&[a.clone(), b.clone()], id),
            None,
            "no file named by the id: unknown, never the newest"
        );
        assert_eq!(locate_claude(std::slice::from_ref(&a), "../x"), None);

        let conv = format!(
            "{{\"type\":\"user\",\"sessionId\":\"{id}\",\"message\":{{\"content\":\"hi\"}}}}\n"
        );
        let trailer =
            format!("{{\"type\":\"custom-title\",\"customTitle\":\"t\",\"sessionId\":\"{id}\"}}\n");
        std::fs::create_dir_all(a.join("projects/-w-site")).unwrap();
        std::fs::create_dir_all(b.join("projects/-w-site")).unwrap();
        let old = a.join(format!("projects/-w-site/{id}.jsonl"));
        let new = b.join(format!("projects/-w-site/{id}.jsonl"));
        std::fs::write(&old, &conv).unwrap();
        std::fs::write(&new, &conv).unwrap();
        let set = |p: &Path, s: u64| {
            std::fs::OpenOptions::new()
                .write(true)
                .open(p)
                .unwrap()
                .set_modified(SystemTime::UNIX_EPOCH + std::time::Duration::from_secs(s))
                .unwrap()
        };
        set(&old, 1_000);
        set(&new, 2_000);
        let got = locate_claude(&[a.clone(), b.clone()], id).unwrap();
        assert_eq!(
            (got.path.clone(), got.config_dir.clone()),
            (new.clone(), b.clone()),
            "the newest copy"
        );
        // The account it moved out of gets a trailer, newer than everything: still not the session.
        std::fs::write(&new, &trailer).unwrap();
        set(&new, 3_000);
        assert_eq!(locate_claude(&[a.clone(), b], id).unwrap().path, old);
    }

    #[test]
    fn a_trailer_is_metadata_naming_only_its_session() {
        let id = "s1";
        assert!(is_metadata_only(
            "{\"type\":\"custom-title\",\"sessionId\":\"s1\"}\n{\"type\":\"agent-name\"}\n",
            Some(id)
        ));
        assert!(!is_metadata_only("{\"type\":\"user\"}\n", Some(id)));
        assert!(
            !is_metadata_only(
                "{\"type\":\"custom-title\",\"sessionId\":\"s2\"}\n",
                Some(id)
            ),
            "another session's"
        );
        assert!(
            !is_metadata_only("{\"type\":\"custom-title\"}\nnot json\n", Some(id)),
            "damaged: never a stub"
        );
        assert!(!is_metadata_only("\n", Some(id)), "empty is not a trailer");
    }

    #[test]
    fn the_folder_is_a_recorded_one_that_exists_then_the_newest_ones_repo_root() {
        let work = tempfile::tempdir().unwrap();
        let repo = work.path().to_string_lossy().into_owned();
        let gone_wt = format!("{repo}/.claude/worktrees/gone");
        let line = |cwd: &str| serde_json::json!({"type": "user", "cwd": cwd}).to_string();
        let text = [line(&repo), line("/no/such/folder")].join("\n");
        assert_eq!(
            record_cwd(&text).as_deref(),
            Some(repo.as_str()),
            "the one that exists"
        );
        assert_eq!(
            copy_target_cwd(&text, None),
            Some((repo.clone(), TargetReason::RecordedCwd))
        );
        let only_gone = line(&gone_wt);
        assert_eq!(record_cwd(&only_gone), None);
        assert_eq!(
            copy_target_cwd(&only_gone, None),
            Some((repo.clone(), TargetReason::RepoRoot))
        );
        assert_eq!(
            copy_target_cwd(&line("/no/such"), Some(&repo)),
            Some((repo.clone(), TargetReason::Fallback))
        );
        assert_eq!(copy_target_cwd(&line("/no/such"), Some("/also/not")), None);
        assert_eq!(repo_root_of("C:\\r\\.claude\\worktrees\\x\\sub"), "C:\\r");
    }

    #[test]
    fn a_session_that_went_into_a_subfolder_is_moved_from_where_it_started() {
        // At Your Service, 13 Dec 2026: a vault session `cd`'d into Notes/life/home-maintenance and was handed to
        // Codex there, outside the vault, when the newest folder was taken.
        let vault = tempfile::tempdir().unwrap();
        let root = vault.path().to_string_lossy().into_owned();
        let sub = vault.path().join("Notes/life/home-maintenance");
        std::fs::create_dir_all(&sub).unwrap();
        let sub = sub.to_string_lossy().into_owned();
        let line = |cwd: &str| serde_json::json!({"type": "user", "cwd": cwd}).to_string();
        let text = [line(&root), line(&sub), line(&sub)].join("\n");
        assert_eq!(record_cwd(&text).as_deref(), Some(root.as_str()));
        assert_eq!(
            copy_target_cwd(&text, None),
            Some((root.clone(), TargetReason::RecordedCwd))
        );
        // Where it started is gone: the first that still exists.
        let gone_first = [line("/no/such/start"), line(&sub), line(&root)].join("\n");
        assert_eq!(record_cwd(&gone_first).as_deref(), Some(sub.as_str()));
        // A Codex rollout records it as `payload.cwd`.
        let codex = [
            serde_json::json!({"type": "session_meta", "payload": {"cwd": root}}).to_string(),
            serde_json::json!({"type": "turn_context", "payload": {"cwd": sub}}).to_string(),
        ]
        .join("\n");
        assert_eq!(record_cwd(&codex).as_deref(), Some(root.as_str()));
    }

    #[test]
    fn the_copy_files_the_record_under_its_folder_without_the_bridge_and_keeps_its_sidecar() {
        let src = tempfile::tempdir().unwrap();
        let work = tempfile::tempdir().unwrap();
        let cwd = work.path().to_string_lossy().into_owned();
        let rec = src.path().join("abc.jsonl");
        let lines = [
            serde_json::json!({"type": "user", "cwd": cwd, "message": {"content": "hi"}}).to_string(),
            serde_json::json!({"type": "bridge-session", "url": "https://claude.ai/code/x"}).to_string(),
            serde_json::json!({"type": "assistant", "cwd": cwd, "message": {"content": [{"type": "text", "text": "bridge-session is a word"}]}}).to_string(),
        ];
        std::fs::write(&rec, lines.join("\n")).unwrap();
        std::fs::create_dir_all(src.path().join("abc/subagents")).unwrap();
        std::fs::write(src.path().join("abc/subagents/agent-1.jsonl"), "{}").unwrap();
        assert_eq!(
            record_cwd(&std::fs::read_to_string(&rec).unwrap()).as_deref(),
            Some(cwd.as_str())
        );

        let target = tempfile::tempdir().unwrap();
        let c = copy_record(&rec, &cwd, target.path(), false).unwrap();
        assert_eq!(
            c.path,
            target.path().join(project_slug(&cwd)).join("abc.jsonl")
        );
        assert_eq!((c.sidecar_files, c.bridge_lines_removed), (1, 1));
        let copied = std::fs::read_to_string(&c.path).unwrap();
        assert_eq!(
            copied.lines().count(),
            2,
            "the bridge line is left behind: {copied}"
        );
        assert!(
            copied.contains("bridge-session is a word"),
            "only the bridge record, not a line that mentions it"
        );
        assert!(sidecar_of(&c.path)
            .join("subagents/agent-1.jsonl")
            .is_file());
        assert!(rec.is_file(), "the original stays");
        assert_eq!(
            copy_record(&rec, &cwd, target.path(), false)
                .unwrap_err()
                .kind(),
            std::io::ErrorKind::AlreadyExists
        );
        assert!(copy_record(&rec, &cwd, target.path(), true).is_ok());
    }

    #[test]
    fn a_codex_rollout_is_the_one_naming_the_session_and_two_are_refused() {
        use chrono::Datelike;
        let root = tempfile::tempdir().unwrap();
        let today = chrono::Local::now();
        let dir = root.path().join(format!(
            "{:04}/{:02}/{:02}",
            today.year(),
            today.month(),
            today.day()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        let session = "rm-dreamer-growth-round--kiln-v1-42";
        std::fs::write(
            dir.join("rollout-a.jsonl"),
            "{\"type\":\"session_meta\"}\n{\"text\":\"someone else\"}\n",
        )
        .unwrap();
        let now = chrono::Utc::now().timestamp();
        assert_eq!(find_codex_rollout(root.path(), session, now, now), None);
        let ours = dir.join("rollout-b.jsonl");
        std::fs::write(
            &ours,
            format!("{{\"text\":\"touch /tmp/rememberthis-sessions/{session}.done\"}}\n"),
        )
        .unwrap();
        assert_eq!(
            find_codex_rollout(root.path(), session, now, now),
            Some(ours)
        );
        std::fs::write(
            dir.join("rollout-c.jsonl"),
            format!("{{\"text\":\"{session}\"}}\n"),
        )
        .unwrap();
        assert_eq!(
            find_codex_rollout(root.path(), session, now, now),
            None,
            "two rollouts name it: unknown"
        );
        assert_eq!(
            find_codex_rollouts(root.path(), session, now, now, &mut Default::default()).len(),
            2,
            "both, for the caller to log"
        );
        // Asked again later: the rollout that names someone else is settled and skipped from then on.
        let mut not_ours = std::collections::HashSet::new();
        let later = now + 600;
        find_codex_rollouts(root.path(), session, now, later, &mut not_ours);
        assert_eq!(
            not_ours,
            [dir.join("rollout-a.jsonl")].into_iter().collect()
        );
        std::fs::write(
            dir.join("rollout-a.jsonl"),
            format!("{{\"text\":\"{session}\"}}\n"),
        )
        .unwrap();
        assert_eq!(
            find_codex_rollouts(root.path(), session, now, later, &mut not_ours).len(),
            2,
            "a skipped rollout is not read again"
        );
        assert!(
            find_codex_rollouts(root.path(), session, now, now, &mut Default::default()).len() == 3,
            "a fresh set reads it"
        );
    }
}
