//! Port of `src/core/session.ts`: finding Claude Code sessions on disk — by directory, by title, by id — across every
//! Claude config dir.
//!
//! The project slug is cctabs-core's `records::project_slug` of the resolved path (rule 7). For paths up to 200
//! characters it is the TS `resolve(dir).replace(/[^A-Za-z0-9-]/g, '-')` exactly (both work on UTF-16 code units);
//! for a longer path it also cuts and hashes, as Claude Code does (measured, `docs/rust-core.md`), where the TS looked
//! in a folder Claude Code never uses.
//!
//! Functions whose TS could throw on an unreadable folder (an unguarded `readdirSync`/`statSync`) return
//! `anyhow::Result`, so callers can still tell "looked and found nothing" from "the lookup failed".

use std::collections::{HashMap, HashSet};
use std::fs;
use std::io::{Read, Seek, SeekFrom, Write};
use std::path::Path;
use std::sync::{LazyLock, Mutex};

use regex::Regex;
use serde::Serialize;
use serde_json::Value;

use crate::core::config_dirs::{origin_of, resolve_path, scope_to_dirs, ConfigDirScope, SessionOrigin};
use crate::core::transcript_kind::{has_conversation_text, is_trailer_file};

// ---------------------------------------------------------------------------------------------------------------
// Small JS-parity helpers shared by the session modules.

/// `path.join(a, b)` as a string.
pub(crate) fn pjoin(a: &str, b: &str) -> String {
    Path::new(a).join(b).to_string_lossy().to_string()
}

/// `extname(f) === '.jsonl'` (a bare `.jsonl` has no extension, as in Node).
pub(crate) fn is_jsonl(name: &str) -> bool {
    Path::new(name).extension().is_some_and(|e| e == "jsonl")
}

/// `basename(f, '.jsonl')`.
pub(crate) fn jsonl_stem(name: &str) -> String {
    name.strip_suffix(".jsonl").unwrap_or(name).to_string()
}

/// `fs.statSync(p).mtimeMs`.
pub(crate) fn mtime_ms(meta: &fs::Metadata) -> f64 {
    meta.modified()
        .ok()
        .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
        .map(|d| d.as_secs_f64() * 1000.0)
        .unwrap_or(0.0)
}

/// JS `String.prototype.trim` (Unicode whitespace plus the BOM).
pub(crate) fn js_trim(s: &str) -> &str {
    s.trim_matches(|c: char| c.is_whitespace() || c == '\u{feff}')
}

/// JS `s.length` (UTF-16 code units).
pub(crate) fn js_len(s: &str) -> usize {
    s.encode_utf16().count()
}

/// JS `s.slice(0, n)` (UTF-16 code units).
pub(crate) fn js_slice(s: &str, n: usize) -> String {
    let units: Vec<u16> = s.encode_utf16().take(n).collect();
    String::from_utf16_lossy(&units)
}

/// The names in a folder (`readdirSync`), in the order the OS gives them.
pub(crate) fn read_dir_names(dir: &str) -> anyhow::Result<Vec<String>> {
    let mut out = Vec::new();
    for e in fs::read_dir(dir)? {
        out.push(e?.file_name().to_string_lossy().to_string());
    }
    Ok(out)
}

fn exists(p: &str) -> bool {
    Path::new(p).exists()
}

fn is_dir(p: &str) -> anyhow::Result<bool> {
    Ok(fs::metadata(p)?.is_dir())
}

// ---------------------------------------------------------------------------------------------------------------

/// Convert an absolute path to Claude Code's project slug. Claude Code replaces any non-alphanumeric character
/// (spaces, /, ., etc.) with '-'. Hyphens are preserved. Example: "/Users/me/My Project" → "-Users-me-My-Project".
pub fn path_to_project_slug(dir: &str) -> String {
    cctabs_core::records::project_slug(&resolve_path(dir))
}

/// Has Claude ever held a session in this directory?
///
/// Answers the only question that makes auto-confirming the folder-trust dialog defensible: a transcript under
/// `<configDir>/projects/<slug>` is evidence that the user has already worked here in a previous session, so the
/// trust decision was made by them, earlier, and we are re-affirming it rather than making it.
///
/// A directory with no transcripts is genuinely new to Claude, and there the dialog is doing its job — we leave it
/// alone for the human. Searches every config dir, because a second-account session lands under its own root.
pub fn has_prior_sessions(dir: &str, scope: &ConfigDirScope) -> bool {
    let slug = path_to_project_slug(dir);
    for cfg in scope_to_dirs(scope) {
        let project_dir = pjoin(&cfg.projects_root, &slug);
        if !exists(&project_dir) {
            continue;
        }
        // Unreadable project dir tells us nothing; keep looking.
        if let Ok(names) = read_dir_names(&project_dir) {
            if names.iter().any(|f| is_jsonl(f)) {
                return true;
            }
        }
    }
    false
}

/// Find the most recent .jsonl session file in a Claude project directory.
fn latest_jsonl_in(project_dir: &str) -> anyhow::Result<Option<String>> {
    if !exists(project_dir) {
        return Ok(None);
    }
    let mut files: Vec<(String, f64)> = Vec::new();
    for f in read_dir_names(project_dir)? {
        if !is_jsonl(&f) {
            continue;
        }
        let m = mtime_ms(&fs::metadata(pjoin(project_dir, &f))?);
        files.push((f, m));
    }
    files.sort_by(|a, b| b.1.partial_cmp(&a.1).unwrap_or(std::cmp::Ordering::Equal));
    Ok(files.first().map(|(f, _)| jsonl_stem(f)))
}

/// Find the most recent Claude Code session ID for a directory. Also checks worktree subdirectories
/// (.claude/worktrees/*) since tabs opened with --worktree run from a worktree path, not the repo root.
pub fn find_latest_session_id(dir: &str, scope: &ConfigDirScope) -> anyhow::Result<Option<String>> {
    for cfg in scope_to_dirs(scope) {
        let projects_root = &cfg.projects_root;

        // 1. Direct match on the given dir
        if let Some(direct) = latest_jsonl_in(&pjoin(projects_root, &path_to_project_slug(dir)))? {
            return Ok(Some(direct));
        }

        // 2. Check worktrees under dir: dir/.claude/worktrees/<name>
        let worktrees_dir = Path::new(dir).join(".claude").join("worktrees").to_string_lossy().to_string();
        if exists(&worktrees_dir) {
            let mut candidates: Vec<(String, f64)> = Vec::new();
            for entry in read_dir_names(&worktrees_dir)? {
                let worktree_path = pjoin(&worktrees_dir, &entry);
                let project_dir = pjoin(projects_root, &path_to_project_slug(&worktree_path));
                if let Some(id) = latest_jsonl_in(&project_dir)? {
                    let m = mtime_ms(&fs::metadata(pjoin(&project_dir, &format!("{id}.jsonl")))?);
                    candidates.push((id, m));
                }
            }
            if !candidates.is_empty() {
                candidates.sort_by(|a, b| b.1.partial_cmp(&a.1).unwrap_or(std::cmp::Ordering::Equal));
                return Ok(Some(candidates.swap_remove(0).0));
            }
        }
    }
    Ok(None)
}

/// A session found by its title, with the context callers display and the cwd it can be resumed from.
///
/// TS had `SessionMatch` (by directory) and `SessionMatch & { dir }` (whole machine), whose `dir` was always the
/// `cwd`; here both are this struct and `cwd` is that directory.
#[derive(Debug, Clone, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct SessionMatch {
    pub id: String,
    pub mtime: f64,
    pub size: u64,
    pub first_prompt: String,
    pub last_activity: String,
    /// The last recorded cwd that belongs to the folder the transcript is filed under ('' when none does).
    pub cwd: String,
    #[serde(flatten)]
    pub origin: SessionOrigin,
}

/// The first `n` UTF-16 units of `text`, newlines as spaces, trimmed, with `…` when it was cut.
fn preview(text: &str) -> String {
    let mut out = js_trim(&js_slice(text, 120).replace('\n', " ")).to_string();
    if js_len(text) > 120 {
        out.push('…');
    }
    out
}

/// JS truthiness of a JSON value.
fn truthy(v: Option<&Value>) -> bool {
    match v {
        None | Some(Value::Null) => false,
        Some(Value::Bool(b)) => *b,
        Some(Value::Number(n)) => n.as_f64().is_some_and(|f| f != 0.0),
        Some(Value::String(s)) => !s.is_empty(),
        Some(_) => true,
    }
}

/// Every transcript in one project directory whose *current* title is `name`, with the context callers display and
/// the cwd it can be resumed from.
///
/// Shared by the by-directory and the whole-machine lookups below, which used to carry two copies of this parsing
/// (including two copies of the cwd-drift rule).
fn scan_project_dir_for_name(project_dir: &str, name: &str, origin: &SessionOrigin) -> anyhow::Result<Vec<SessionMatch>> {
    if !exists(project_dir) {
        return Ok(vec![]);
    }
    let expected_slug = Path::new(project_dir).file_name().map(|s| s.to_string_lossy().to_string()).unwrap_or_default();
    let mut found = Vec::new();

    for f in read_dir_names(project_dir)? {
        if !is_jsonl(&f) {
            continue;
        }
        let full_path = pjoin(project_dir, &f);
        let Ok(bytes) = fs::read(&full_path) else { continue };
        let raw = String::from_utf8_lossy(&bytes);
        // A metadata-only trailer carries a title but can't be resumed.
        if !has_conversation_text(&raw) {
            continue;
        }

        // Find the LAST customTitle entry — sessions can be renamed, and only the most recent title is the current one
        let mut current_title: Option<Value> = None;
        let mut cwd = String::new();
        let mut first_prompt = String::new();
        let mut last_activity = String::new();

        for line in raw.split('\n') {
            if js_trim(line).is_empty() {
                continue;
            }
            let Ok(entry) = serde_json::from_str::<Value>(line) else { continue };
            if let Some(t) = entry.get("customTitle") {
                current_title = Some(t.clone());
            }
            // Last wins, but only among cwd values that actually belong to THIS file's storage location (slug
            // match). A session's cwd can change mid-life because it was genuinely relaunched elsewhere — the
            // transcript moves with it — or because the agent ran `cd <subdir>` via the Bash tool, which drifts the
            // per-message cwd while the transcript stays put. Resuming into a drifted directory fails with "No
            // conversation found", so only a slug-matching cwd is accepted.
            if let Some(c) = entry.get("cwd").and_then(Value::as_str) {
                if path_to_project_slug(c) == expected_slug {
                    cwd = c.to_string();
                }
            }
            let message = entry.get("message");
            let content = message.and_then(|m| m.get("content"));
            // First user message
            if first_prompt.is_empty() && entry.get("type").and_then(Value::as_str) == Some("user") && truthy(content) {
                let text = match content {
                    Some(Value::String(s)) => s.clone(),
                    Some(Value::Array(a)) => a
                        .iter()
                        .find(|c| c.get("type").and_then(Value::as_str) == Some("text"))
                        .and_then(|c| c.get("text"))
                        .and_then(Value::as_str)
                        .unwrap_or("")
                        .to_string(),
                    // `.find` on a non-array throws in the TS; the line is skipped.
                    _ => continue,
                };
                // Skip system/command messages
                if text.starts_with('<') {
                    continue;
                }
                first_prompt = preview(&text);
            }
            // Track last assistant text for context
            if message.and_then(|m| m.get("role")).and_then(Value::as_str) == Some("assistant") && truthy(content) {
                let parts: Vec<Value> = match content {
                    Some(Value::Array(a)) => a.clone(),
                    Some(c) => vec![serde_json::json!({ "type": "text", "text": c })],
                    None => vec![],
                };
                for p in &parts {
                    if p.get("type").and_then(Value::as_str) != Some("text") {
                        continue;
                    }
                    if let Some(t) = p.get("text").and_then(Value::as_str) {
                        if !js_trim(t).is_empty() {
                            last_activity = preview(t);
                        }
                    }
                }
            }
        }

        if current_title.as_ref().and_then(Value::as_str) != Some(name) {
            continue;
        }

        let Ok(meta) = fs::metadata(&full_path) else { continue };
        found.push(SessionMatch {
            id: jsonl_stem(&f),
            mtime: mtime_ms(&meta),
            size: meta.len(),
            first_prompt,
            last_activity,
            cwd,
            origin: origin.clone(),
        });
    }

    Ok(found)
}

fn newest_first(matches: &mut [SessionMatch]) {
    matches.sort_by(|a, b| b.mtime.partial_cmp(&a.mtime).unwrap_or(std::cmp::Ordering::Equal));
}

/// Find all sessions with a given custom title (--name) under `dir`, across every Claude config dir. Newest first,
/// with the first user prompt for context.
pub fn find_sessions_by_name(dir: &str, name: &str, scope: &ConfigDirScope) -> anyhow::Result<Vec<SessionMatch>> {
    let mut matches = Vec::new();
    for cfg in scope_to_dirs(scope) {
        let project_dir = pjoin(&cfg.projects_root, &path_to_project_slug(dir));
        matches.extend(scan_project_dir_for_name(&project_dir, name, &origin_of(&cfg))?);
    }
    // Newest first, across config dirs too — the same rule already used to pick between same-named sessions in
    // different projects.
    newest_first(&mut matches);
    Ok(matches)
}

#[derive(Debug, Clone)]
struct TitleEntry {
    id: String,
    cwd: String,
    mtime: f64,
}

/// Per-project-dir cache of `customTitle → newest session`. Built once per project directory and reused, so callers
/// that resolve many tabs (e.g. `cctabs sessions --json` over 40+ tabs sharing one repo's project dir) scan each
/// directory a single time instead of once per tab.
///
/// Cleared implicitly per process — cctabs commands are one-shot, so a stale cache is never a concern within a
/// single invocation, with one exception: see [`reset_title_index_cache`].
static TITLE_INDEX_CACHE: LazyLock<Mutex<HashMap<String, HashMap<String, TitleEntry>>>> =
    LazyLock::new(|| Mutex::new(HashMap::new()));

/// Drop the title index, so the next lookup reads what is on disk NOW.
///
/// `restore` is the one command that both reads sessions and *causes* new ones to be written inside a single
/// invocation. Verifying a spawn against the cache built while planning would compare the new world against a
/// snapshot of the old one and always agree with itself — which is precisely the "success line that cannot fail"
/// being removed. Also used by tests, which reconfigure the config dirs between cases.
pub fn reset_title_index_cache() {
    TITLE_INDEX_CACHE.lock().unwrap_or_else(|e| e.into_inner()).clear();
}

fn build_title_index(project_dir: &str) -> anyhow::Result<HashMap<String, TitleEntry>> {
    if let Some(cached) = TITLE_INDEX_CACHE.lock().unwrap_or_else(|e| e.into_inner()).get(project_dir) {
        return Ok(cached.clone());
    }

    let mut index: HashMap<String, TitleEntry> = HashMap::new();
    if exists(project_dir) {
        // The slug this directory corresponds to — used below to filter out cwd values that don't actually belong to
        // this file's storage location (see the note near the backward cwd scan).
        let expected_slug =
            Path::new(project_dir).file_name().map(|s| s.to_string_lossy().to_string()).unwrap_or_default();

        for f in read_dir_names(project_dir)? {
            if !is_jsonl(&f) {
                continue;
            }
            let full = pjoin(project_dir, &f);
            let Ok(bytes) = fs::read(&full) else { continue };
            let content = String::from_utf8_lossy(&bytes);
            // A metadata-only trailer — what a closing Claude writes back to a path its transcript was just moved
            // away from — carries a customTitle, so left in it would answer for the title while holding no
            // conversation. Resuming it gives "No conversation found". See transcript_kind.rs.
            if !has_conversation_text(&content) {
                continue;
            }
            let lines: Vec<&str> = content.split('\n').collect();

            // Cheap pre-filter: only the rare line carrying a customTitle is worth parsing here. Most lines are
            // message content — skipping them is what keeps a 40-tab `sessions --json` from taking minutes.
            let mut title: Option<Value> = None;
            for line in &lines {
                if !line.contains("\"customTitle\"") {
                    continue;
                }
                if let Ok(e) = serde_json::from_str::<Value>(line) {
                    if let Some(t) = e.get("customTitle") {
                        title = Some(t.clone()); // last wins (renames)
                    }
                }
            }

            // cwd can change mid-session in two different ways, and only one of them is safe to resume into: (a) the
            // session was actually relaunched from a new directory (e.g. a worktree got deleted and it was later
            // resumed from the repo root) — the transcript itself lives at that new location, so relaunching there
            // is correct; (b) the agent just ran `cd <subdir>` via the Bash tool mid-session — Claude Code's
            // per-message cwd tracks that logical drift, but the transcript file never moves, so relaunching from
            // the drifted directory 404s with "No conversation found". The two are indistinguishable by cwd value
            // alone, so only accept a recorded cwd whose own project slug matches the directory this file
            // physically lives in — that's guaranteed resumable; anything else is Bash-drift and gets skipped in
            // favor of an earlier, matching entry. Scan from the end so the common case (no drift) still costs one
            // parse, not a full-file scan.
            let mut cwd = String::new();
            for line in lines.iter().rev() {
                if line.is_empty() || !line.contains("\"cwd\"") {
                    continue;
                }
                if let Ok(e) = serde_json::from_str::<Value>(line) {
                    if let Some(c) = e.get("cwd").and_then(Value::as_str) {
                        if path_to_project_slug(c) == expected_slug {
                            cwd = c.to_string();
                            break;
                        }
                    }
                }
            }

            // `if (!title) continue`: a title that is not a non-empty string never matches a name.
            let Some(title) = title.as_ref().and_then(Value::as_str).filter(|t| !t.is_empty()).map(String::from)
            else {
                continue;
            };
            let mtime = fs::metadata(&full).map(|m| mtime_ms(&m)).unwrap_or(0.0);
            let id = jsonl_stem(&f);
            let newer = index.get(&title).is_none_or(|prev| mtime > prev.mtime);
            if newer {
                index.insert(title, TitleEntry { id, cwd, mtime });
            }
        }
    }

    TITLE_INDEX_CACHE.lock().unwrap_or_else(|e| e.into_inner()).insert(project_dir.to_string(), index.clone());
    Ok(index)
}

/// The session a tab is running: its id, the directory Claude must be launched from, and which config dir it is in.
#[derive(Debug, Clone, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct TabSession {
    pub id: String,
    pub dir: String,
    #[serde(flatten)]
    pub origin: SessionOrigin,
}

/// Resolve the Claude session a *tab* is running, given the tab's shell cwd and its name. Crucially worktree-aware: a
/// tab opened with `--worktree <name>` keeps its shell cwd at the repo root, but Claude runs inside
/// `<repo>/.claude/worktrees/<name>` — so its session lives under that worktree's project slug, NOT the repo-root
/// slug. Resolving by the repo-root cwd alone (as a naive name lookup does) finds an older same-named session in the
/// repo root, or nothing — the exact bug that made restore resume the wrong conversation for worktree tabs.
///
/// Returns the matched session id AND the directory Claude must be launched from to resume it (the worktree path
/// for worktree tabs), or `None` if none matches.
pub fn resolve_tab_session(cwd: &str, name: &str, scope: &ConfigDirScope) -> anyhow::Result<Option<TabSession>> {
    // The worktree paths to consider, alongside the tab's own cwd. Same list for every config dir — worktrees are a
    // property of the repo, not the account.
    let worktrees_dir = Path::new(cwd).join(".claude").join("worktrees").to_string_lossy().to_string();
    let mut worktree_paths: Vec<String> = Vec::new();
    if exists(&worktrees_dir) {
        for entry in read_dir_names(&worktrees_dir)? {
            worktree_paths.push(pjoin(&worktrees_dir, &entry));
        }
    }

    let mut best: Option<(TabSession, f64)> = None;

    for cfg in scope_to_dirs(scope) {
        let projects_root = &cfg.projects_root;
        let origin = origin_of(&cfg);

        // 1. Strongest signal: a worktree named exactly after the tab. A `--worktree <name>` launch lands at
        //    .claude/worktrees/<name>, so a name-matched session there is definitively this tab's — prefer it even
        //    if a stale repo-root session of the same name has a newer mtime.
        let named_wt_path = pjoin(&worktrees_dir, name);
        if let Some(hit) = build_title_index(&pjoin(projects_root, &path_to_project_slug(&named_wt_path)))?.get(name) {
            let dir = if hit.cwd.is_empty() { named_wt_path } else { hit.cwd.clone() };
            return Ok(Some(TabSession { id: hit.id.clone(), dir, origin }));
        }

        // 2. Otherwise: newest name-match across the cwd's own project dir and any worktree project dirs under it —
        //    and, now, across config dirs, which is the same newest-wins rule applied one level up.
        let mut candidates = vec![pjoin(projects_root, &path_to_project_slug(cwd))];
        for wt in &worktree_paths {
            candidates.push(pjoin(projects_root, &path_to_project_slug(wt)));
        }

        for project_dir in candidates {
            if let Some(hit) = build_title_index(&project_dir)?.get(name) {
                if best.as_ref().is_none_or(|(_, m)| hit.mtime > *m) {
                    let dir = if hit.cwd.is_empty() { cwd.to_string() } else { hit.cwd.clone() };
                    best = Some((TabSession { id: hit.id.clone(), dir, origin: origin.clone() }, hit.mtime));
                }
            }
        }
    }

    Ok(best.map(|(s, _)| s))
}

/// How much of a transcript is read at a time, from its end. Claude Code writes the title again as a session goes on,
/// so the last one is almost always in the first read (measured over 3,900 transcripts, 114 of them named: never more
/// than 37 KB from the end).
const TAIL_READ_BYTES: usize = 256 * 1024;
const TAIL_READ_MAX_BYTES: usize = 8 * 1024 * 1024;

/// The last line of `file` that contains `needle` and that `accept` takes, reading backwards from the end and no
/// further than needed. `accept` sees the lines newest first.
pub(crate) fn rfind_line<T>(file: &mut fs::File, needle: &[u8], mut accept: impl FnMut(&str) -> Option<T>) -> std::io::Result<Option<T>> {
    use memchr::{memchr, memmem, memrchr};
    let finder = memmem::FinderRev::new(needle);
    let mut start = file.seek(SeekFrom::End(0))?;
    let mut chunk = TAIL_READ_BYTES;
    // The beginning-less line at the front of what was read, completed by the next read.
    let mut partial: Vec<u8> = Vec::new();
    while start > 0 {
        let n = (chunk as u64).min(start) as usize;
        start -= n as u64;
        file.seek(SeekFrom::Start(start))?;
        let mut buf = vec![0u8; n];
        file.read_exact(&mut buf)?;
        buf.append(&mut partial);
        let lines_from = if start == 0 {
            0
        } else {
            match memchr(b'\n', &buf) {
                Some(i) => i + 1,
                None => buf.len(),
            }
        };
        let lines = &buf[lines_from..];
        let mut end = lines.len();
        while let Some(hit) = finder.rfind(&lines[..end]) {
            let from = memrchr(b'\n', &lines[..hit]).map_or(0, |i| i + 1);
            let to = memchr(b'\n', &lines[hit..]).map_or(lines.len(), |i| hit + i);
            if let Some(found) = accept(&String::from_utf8_lossy(&lines[from..to])) {
                return Ok(Some(found));
            }
            end = from;
        }
        buf.truncate(lines_from);
        partial = buf;
        chunk = (chunk * 2).min(TAIL_READ_MAX_BYTES);
    }
    Ok(None)
}

/// A transcript's *current* title: the last `customTitle` in it (a session can be renamed). `None` when it has none.
fn last_title(path: &str) -> Option<String> {
    let mut file = fs::File::open(path).ok()?;
    let title = rfind_line(&mut file, b"\"customTitle\"", |line| {
        serde_json::from_str::<Value>(line).ok()?.get("customTitle").cloned()
    });
    title.ok()??.as_str().map(String::from)
}

/// [`has_conversation_text`], stopping at the first message instead of reading the whole file.
fn has_conversation(path: &str) -> bool {
    use std::io::BufRead;
    let Ok(file) = fs::File::open(path) else { return false };
    let mut lines = std::io::BufReader::new(file);
    let mut line = Vec::new();
    loop {
        line.clear();
        match lines.read_until(b'\n', &mut line) {
            Ok(0) | Err(_) => return false,
            Ok(_) if has_conversation_text(&String::from_utf8_lossy(&line)) => return true,
            Ok(_) => {}
        }
    }
}

struct TranscriptFile {
    path: String,
    /// The project folder it is filed under: only a recorded cwd with this slug can be resumed from.
    slug: String,
    id: String,
    mtime: f64,
    origin: SessionOrigin,
}

/// Finds sessions by name across every project directory in every Claude config dir, for `cctabs restore`, whose
/// callers cannot say which directory (or which Claude account) a tab belonged to.
///
/// Transcripts are looked at newest first and only until the name turns up, and what was read is kept for the next
/// name. The history is therefore read at most once per restore, and usually only its recent end. It used to be read
/// and parsed in full for every single tab: minutes, on a 10 GB history.
pub struct NamedSessionSearch {
    /// Every transcript, newest first.
    files: Vec<TranscriptFile>,
    /// The titles of the first `titles.len()` files.
    titles: Vec<Option<String>>,
    last_note: std::time::Instant,
}

impl NamedSessionSearch {
    /// Transcripts read together before looking whether the name has turned up.
    const BATCH: usize = 128;
    const MAX_THREADS: usize = 8;
    const NOTE_EVERY: std::time::Duration = std::time::Duration::from_secs(5);

    pub fn new(scope: &ConfigDirScope) -> anyhow::Result<Self> {
        let mut files = Vec::new();
        for cfg in scope_to_dirs(scope) {
            if !exists(&cfg.projects_root) {
                continue;
            }
            let origin = origin_of(&cfg);
            for slug in read_dir_names(&cfg.projects_root)? {
                let project_dir = pjoin(&cfg.projects_root, &slug);
                if !matches!(is_dir(&project_dir), Ok(true)) {
                    continue;
                }
                for f in read_dir_names(&project_dir)? {
                    if !is_jsonl(&f) {
                        continue;
                    }
                    let path = pjoin(&project_dir, &f);
                    let Ok(meta) = fs::metadata(&path) else { continue };
                    files.push(TranscriptFile { path, slug: slug.clone(), id: jsonl_stem(&f), mtime: mtime_ms(&meta), origin: origin.clone() });
                }
            }
        }
        // Newest first, across config dirs too.
        files.sort_by(|a, b| b.mtime.partial_cmp(&a.mtime).unwrap_or(std::cmp::Ordering::Equal));
        Ok(Self { files, titles: Vec::new(), last_note: std::time::Instant::now() })
    }

    /// The newest session whose current title is `name`, that holds a conversation and records a directory it can be
    /// resumed from.
    pub fn find(&mut self, name: &str) -> Option<TabSession> {
        for i in 0..self.files.len() {
            if i == self.titles.len() {
                self.read_more();
            }
            if self.titles[i].as_deref() != Some(name) {
                continue;
            }
            let f = &self.files[i];
            // A metadata-only trailer carries a title but can't be resumed.
            if !has_conversation(&f.path) {
                continue;
            }
            if let Some(dir) = self.resumable_cwd(f) {
                return Some(TabSession { id: f.id.clone(), dir, origin: f.origin.clone() });
            }
        }
        None
    }

    /// The last recorded cwd that belongs to the folder the transcript is filed under. A cwd can also change because
    /// the agent ran `cd <subdir>`, while the transcript stays put; resuming there fails with "No conversation found".
    fn resumable_cwd(&self, f: &TranscriptFile) -> Option<String> {
        let mut file = fs::File::open(&f.path).ok()?;
        rfind_line(&mut file, b"\"cwd\"", |line| {
            let entry = serde_json::from_str::<Value>(line).ok()?;
            let cwd = entry.get("cwd")?.as_str()?;
            (path_to_project_slug(cwd) == f.slug).then(|| cwd.to_string())
        })
        .ok()?
    }

    /// Read the titles of the next batch of files, several at a time.
    fn read_more(&mut self) {
        if self.last_note.elapsed() >= Self::NOTE_EVERY {
            crate::log::info(format!("Still looking: {} of {} transcripts read…", self.titles.len(), self.files.len()));
            self.last_note = std::time::Instant::now();
        }
        let from = self.titles.len();
        let batch = &self.files[from..(from + Self::BATCH).min(self.files.len())];
        let threads = std::thread::available_parallelism().map_or(1, |n| n.get()).min(Self::MAX_THREADS);
        let next = std::sync::atomic::AtomicUsize::new(0);
        let titles = Mutex::new(vec![None; batch.len()]);
        std::thread::scope(|s| {
            for _ in 0..threads {
                s.spawn(|| loop {
                    let i = next.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                    let Some(f) = batch.get(i) else { return };
                    let title = last_title(&f.path);
                    titles.lock().unwrap_or_else(|e| e.into_inner())[i] = title;
                });
            }
        });
        self.titles.extend(titles.into_inner().unwrap_or_else(|e| e.into_inner()));
    }
}

/// Locate the on-disk .jsonl for a session id. `dirs` are the directories whose project slugs to check, in priority
/// order — typically the launch dir that [`resolve_tab_session`] returned (the worktree path for a worktree tab, so
/// this finds the session under the worktree slug rather than the repo-root slug) plus the tab's shell cwd as a
/// fallback. Deriving the slug from the dir means this works even when the physical worktree has since been
/// deleted. Returns the absolute file path, or `None` if no candidate exists.
pub fn find_session_file_by_id<S: AsRef<str>>(session_id: &str, dirs: &[S], scope: &ConfigDirScope) -> Option<String> {
    for cfg in scope_to_dirs(scope) {
        for d in dirs {
            let d = d.as_ref();
            if d.is_empty() {
                continue;
            }
            let file = pjoin(&pjoin(&cfg.projects_root, &path_to_project_slug(d)), &format!("{session_id}.jsonl"));
            if exists(&file) {
                return Some(file);
            }
        }
    }
    None
}

/// True if `file` is empty or ends with a newline — i.e. appending a fresh line won't glue onto a partial last line
/// (a jsonl always ends with \n, but a crash mid-write could leave one dangling).
fn ends_with_newline(file: &str) -> anyhow::Result<bool> {
    let size = fs::metadata(file)?.len();
    if size == 0 {
        return Ok(true);
    }
    let mut f = fs::File::open(file)?;
    f.seek(SeekFrom::Start(size - 1))?;
    let mut buf = [0u8; 1];
    f.read_exact(&mut buf)?;
    Ok(buf[0] == b'\n')
}

/// Persist a new title for a session by appending a `custom-title` entry to its .jsonl — the SAME line shape Claude
/// Code writes when launched with `--name`. cctabs' name resolution reads the LAST customTitle, so after this
/// `cctabs resume <newTitle>` finds the session.
///
/// Only safe when NO Claude is running the session: a running Claude re-writes its in-memory title after every turn,
/// so this line would last one turn. For a live session `cctabs rename` sends `/rename` instead (see
/// rename_plan.rs). Append-only; never rewrites existing lines.
pub fn persist_session_title(file: &str, session_id: &str, new_title: &str) -> anyhow::Result<()> {
    let line = serde_json::json!({ "type": "custom-title", "customTitle": new_title, "sessionId": session_id });
    let prefix = if ends_with_newline(file)? { "" } else { "\n" };
    let mut f = fs::OpenOptions::new().append(true).open(file)?;
    f.write_all(format!("{prefix}{line}\n").as_bytes())?;
    Ok(())
}

/// Single-pass scan of every ~/.claude/projects/*/*.jsonl: for each session, its current customTitle (the LAST one
/// in the file — sessions can be renamed) and its mtime. Used by `cctabs sort` to score tab activity.
///
/// Returns customTitle → latest mtime (ms): when a title appears in multiple sessions (forks, restarts), the most
/// recent mtime is kept.
pub fn build_title_activity_map(scope: &ConfigDirScope) -> anyhow::Result<HashMap<String, f64>> {
    let mut result = HashMap::new();
    for cfg in scope_to_dirs(scope) {
        collect_title_activity(&cfg.projects_root, &mut result)?;
    }
    Ok(result)
}

fn collect_title_activity(projects_root: &str, result: &mut HashMap<String, f64>) -> anyhow::Result<()> {
    if !exists(projects_root) {
        return Ok(());
    }
    for slug in read_dir_names(projects_root)? {
        let project_dir = pjoin(projects_root, &slug);
        match is_dir(&project_dir) {
            Ok(true) => {}
            _ => continue,
        }
        for f in read_dir_names(&project_dir)? {
            if !is_jsonl(&f) {
                continue;
            }
            let full_path = pjoin(&project_dir, &f);
            let Ok(meta) = fs::metadata(&full_path) else { continue };
            let mtime = mtime_ms(&meta);
            // Find the last customTitle by reading the file line-by-line. We can't shortcut by reading only the
            // first line — sessions can be renamed mid-flight and the later entry wins.
            let Ok(bytes) = fs::read(&full_path) else { continue };
            let content = String::from_utf8_lossy(&bytes);
            let mut current: Option<Value> = None;
            for line in content.split('\n') {
                if js_trim(line).is_empty() {
                    continue;
                }
                if let Ok(entry) = serde_json::from_str::<Value>(line) {
                    if let Some(t) = entry.get("customTitle") {
                        current = Some(t.clone());
                    }
                }
            }
            let Some(title) = current.as_ref().and_then(Value::as_str).filter(|t| !t.is_empty()) else { continue };
            let prev = result.get(title).copied().unwrap_or(0.0);
            if mtime > prev {
                result.insert(title.to_string(), mtime);
            }
        }
    }
    Ok(())
}

/// One session name, for the hint shown when a resume lookup fails.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct SessionName {
    pub name: String,
    pub id: String,
    pub mtime: f64,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub backend: Option<String>,
}

/// List all unique session names (customTitle) in a project directory, across every Claude config dir. Used to show
/// available names when a resume lookup fails — a hint that omitted another account's sessions would send the user
/// looking for a name that is right there.
pub fn list_session_names(dir: &str, scope: &ConfigDirScope) -> anyhow::Result<Vec<SessionName>> {
    let mut results: Vec<SessionName> = Vec::new();
    let mut seen: HashSet<String> = HashSet::new();

    for cfg in scope_to_dirs(scope) {
        let project_dir = pjoin(&cfg.projects_root, &path_to_project_slug(dir));
        if !exists(&project_dir) {
            continue;
        }
        let backend = origin_of(&cfg).backend;
        for f in read_dir_names(&project_dir)?.into_iter().filter(|f| is_jsonl(f)) {
            let full_path = pjoin(&project_dir, &f);
            // Read only the first line — customTitle is always the first entry
            let Ok(bytes) = fs::read(&full_path) else { continue };
            let content = String::from_utf8_lossy(&bytes);
            let first_line = content.split('\n').next().unwrap_or("");
            if first_line.is_empty() {
                continue;
            }
            let Ok(entry) = serde_json::from_str::<Value>(first_line) else { continue };
            let title = match entry.get("customTitle") {
                Some(Value::String(s)) if !s.is_empty() => s.clone(),
                _ => continue,
            };
            if seen.contains(&title) {
                continue;
            }
            seen.insert(title.clone());
            let Ok(meta) = fs::metadata(&full_path) else { continue };
            results.push(SessionName { name: title, id: jsonl_stem(&f), mtime: mtime_ms(&meta), backend: backend.clone() });
        }
    }

    results.sort_by(|a, b| b.mtime.partial_cmp(&a.mtime).unwrap_or(std::cmp::Ordering::Equal));
    Ok(results)
}

/// Resolve a session ID prefix (e.g. "19aae7b4") to the full UUID by scanning `~/.claude/projects/`. Returns the
/// input unchanged if it already looks like a full UUID, or `None` if no unique match exists. Pass `dir` to scope the
/// search to one project; otherwise every project is checked.
///
/// `claude --resume <prefix>` does NOT accept truncated IDs — it treats them as a search query and shows the picker.
/// So callers must expand prefixes before forwarding to claude.
pub fn expand_session_id(input: &str, dir: Option<&str>, scope: &ConfigDirScope) -> anyhow::Result<Option<String>> {
    if input.is_empty() {
        return Ok(None);
    }
    // Already a full UUID — pass through unchanged, without paying for a scan.
    if is_full_session_id(input) {
        return Ok(Some(input.to_string()));
    }
    Ok(locate_session_by_id(input, dir, scope)?.map(|l| l.id))
}

static FULL_ID: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"(?i)^[a-f0-9]{8}-[a-f0-9]{4}-[a-f0-9]{4}-[a-f0-9]{4}-[a-f0-9]{12}$").unwrap()
});

fn is_full_session_id(input: &str) -> bool {
    FULL_ID.is_match(input)
}

/// A session id and the config dir it was found in.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct LocatedSession {
    pub id: String,
    #[serde(flatten)]
    pub origin: SessionOrigin,
}

/// Locate a session by id (full or prefix) and report WHERE it lives.
///
/// The location is the point: a manifest can carry a session id without saying which Claude account it belongs to,
/// and resuming that id under the wrong config dir doesn't fail — Claude just can't find the conversation and starts
/// a fresh one. Finding the transcript tells us the config dir, which tells us the backend, so an id alone is enough
/// to relaunch correctly.
///
/// Returns `None` when the id matches nothing, or matches more than one session (an ambiguous prefix). Scans
/// filenames only — no transcript parsing.
pub fn locate_session_by_id(input: &str, dir: Option<&str>, scope: &ConfigDirScope) -> anyhow::Result<Option<LocatedSession>> {
    if input.is_empty() {
        return Ok(None);
    }

    let mut matches: Vec<LocatedSession> = Vec::new();

    for cfg in scope_to_dirs(scope) {
        let projects_root = &cfg.projects_root;
        if !exists(projects_root) {
            continue;
        }
        let origin = origin_of(&cfg);

        let project_dirs: Vec<String> = match dir {
            Some(d) => vec![pjoin(projects_root, &path_to_project_slug(d))],
            None => read_dir_names(projects_root)?
                .into_iter()
                .map(|d| pjoin(projects_root, &d))
                .filter(|p| is_dir(p).unwrap_or(false))
                .collect(),
        };

        for pd in project_dirs {
            if !exists(&pd) {
                continue;
            }
            for f in read_dir_names(&pd)? {
                if !is_jsonl(&f) {
                    continue;
                }
                let id = jsonl_stem(&f);
                if !id.starts_with(input) {
                    continue;
                }
                if matches.iter().any(|m| m.id == id && m.origin.config_dir == origin.config_dir) {
                    continue;
                }
                // A trailer left behind when the session moved to another config dir is not the session —
                // preferring it resumes an empty conversation.
                if is_trailer_file(Path::new(&pjoin(&pd, &f)), Some(&id)) {
                    continue;
                }
                matches.push(LocatedSession { id, origin: origin.clone() });
            }
        }
    }

    if matches.len() == 1 {
        return Ok(matches.pop());
    }
    // The same id in two config dirs is a copied transcript, not an ambiguous prefix — the id is unambiguous, only
    // its home isn't. Prefer the default config dir, which is where an unqualified id would have been looked up all
    // along.
    let same_id = matches.iter().all(|m| m.id == matches[0].id);
    if matches.len() > 1 && same_id {
        let pick = matches.iter().position(|m| m.origin.config_dir.is_none()).unwrap_or(0);
        return Ok(Some(matches.swap_remove(pick)));
    }
    Ok(None)
}

/// Find the most recently created session ID after a given timestamp (epoch ms). Used by `cctabs fork` to detect the
/// session Claude created in response to /branch.
pub fn find_newest_session_id_since(dir: &str, since_ms: f64, scope: &ConfigDirScope) -> anyhow::Result<Option<String>> {
    let mut candidates: Vec<(String, f64)> = Vec::new();

    let mut scan_project_dir = |project_dir: &str| -> anyhow::Result<()> {
        if !exists(project_dir) {
            return Ok(());
        }
        for f in read_dir_names(project_dir)? {
            if !is_jsonl(&f) {
                continue;
            }
            let m = mtime_ms(&fs::metadata(pjoin(project_dir, &f))?);
            if m > since_ms {
                candidates.push((jsonl_stem(&f), m));
            }
        }
        Ok(())
    };

    for cfg in scope_to_dirs(scope) {
        // Scan direct project dir
        scan_project_dir(&pjoin(&cfg.projects_root, &path_to_project_slug(dir)))?;

        // Scan worktrees under dir
        let worktrees_dir = Path::new(dir).join(".claude").join("worktrees").to_string_lossy().to_string();
        if exists(&worktrees_dir) {
            for entry in read_dir_names(&worktrees_dir)? {
                scan_project_dir(&pjoin(&cfg.projects_root, &path_to_project_slug(&pjoin(&worktrees_dir, &entry))))?;
            }
        }
    }

    candidates.sort_by(|a, b| b.1.partial_cmp(&a.1).unwrap_or(std::cmp::Ordering::Equal));
    Ok(candidates.into_iter().next().map(|(id, _)| id))
}

#[cfg(test)]
pub(crate) mod test_support {
    use std::time::{Duration, UNIX_EPOCH};

    /// `utimesSync(file, s, s)`.
    pub fn set_mtime(file: &str, secs: u64) {
        let f = std::fs::File::options().write(true).open(file).unwrap();
        f.set_modified(UNIX_EPOCH + Duration::from_secs(secs)).unwrap();
    }

    /// `mkdtempSync(join(tmpdir(), prefix))`, kept until the guard drops.
    pub fn tmp(prefix: &str) -> (tempfile::TempDir, String) {
        let d = tempfile::Builder::new().prefix(prefix).tempdir().unwrap();
        let p = d.path().to_string_lossy().to_string();
        (d, p)
    }
}

#[cfg(test)]
mod tests {
    use super::test_support::{set_mtime, tmp};
    use super::*;
    use crate::core::config_dirs::{default_config_root, ClaudeConfigDir};
    use serde_json::json;

    /// Write a fake Claude session .jsonl under the project slug for `dir_for_slug`, carrying a customTitle + cwd, and
    /// stamp its mtime so recency is controllable.
    fn write_session(projects_root: &str, dir_for_slug: &str, id: &str, title: &str, cwd: &str, mtime_sec: u64) {
        let project_dir = pjoin(projects_root, &path_to_project_slug(dir_for_slug));
        fs::create_dir_all(&project_dir).unwrap();
        let file = pjoin(&project_dir, &format!("{id}.jsonl"));
        let content = [
            json!({ "type": "summary", "customTitle": title }).to_string(),
            json!({ "type": "user", "cwd": cwd, "message": { "role": "user", "content": "hello" } }).to_string(),
        ]
        .join("\n")
            + "\n";
        fs::write(&file, content).unwrap();
        set_mtime(&file, mtime_sec);
    }

    /// Like write_session, but the recorded cwd changes partway through — simulating a session that started in one
    /// directory (e.g. a worktree) and was later resumed from another (e.g. the repo root, after the worktree was
    /// deleted).
    fn write_session_with_cwd_change(
        projects_root: &str,
        dir_for_slug: &str,
        id: &str,
        title: &str,
        first_cwd: &str,
        later_cwd: &str,
        mtime_sec: u64,
    ) {
        let project_dir = pjoin(projects_root, &path_to_project_slug(dir_for_slug));
        fs::create_dir_all(&project_dir).unwrap();
        let file = pjoin(&project_dir, &format!("{id}.jsonl"));
        let content = [
            json!({ "type": "summary", "customTitle": title }).to_string(),
            json!({ "type": "user", "cwd": first_cwd, "message": { "role": "user", "content": "hello" } }).to_string(),
            json!({ "type": "assistant", "cwd": first_cwd, "message": { "role": "assistant", "content": "hi" } })
                .to_string(),
            json!({ "type": "user", "cwd": later_cwd, "message": { "role": "user", "content": "still here" } })
                .to_string(),
        ]
        .join("\n")
            + "\n";
        fs::write(&file, content).unwrap();
        set_mtime(&file, mtime_sec);
    }

    fn p(root: &str) -> ConfigDirScope {
        ConfigDirScope::Projects(root.to_string())
    }

    struct Fx {
        _g: (tempfile::TempDir, tempfile::TempDir),
        projects_root: String,
        repo: String,
    }
    fn fx() -> Fx {
        let (g1, projects_root) = tmp("cctabs-projects-");
        let (g2, repo) = tmp("cctabs-repo-");
        Fx { _g: (g1, g2), projects_root, repo }
    }

    // --- resolveTabSession ---

    #[test]
    fn prefers_the_worktree_session_over_an_older_same_named_repo_root_session() {
        let f = fx();
        let wt = wt_of(&f.repo, "gh-actions-proxy");
        write_session(&f.projects_root, &f.repo, "11111111-1111-1111-1111-111111111111", "gh-actions-proxy", &f.repo, 1000);
        write_session(&f.projects_root, &wt, "22222222-2222-2222-2222-222222222222", "gh-actions-proxy", &wt, 5000);
        let r = resolve_tab_session(&f.repo, "gh-actions-proxy", &p(&f.projects_root)).unwrap().unwrap();
        assert_eq!(r.id, "22222222-2222-2222-2222-222222222222");
        assert_eq!(r.dir, wt);
    }

    fn wt_of(repo: &str, name: &str) -> String {
        Path::new(repo).join(".claude").join("worktrees").join(name).to_string_lossy().to_string()
    }

    #[test]
    fn prefers_the_named_worktree_even_when_a_repo_root_session_is_newer() {
        let f = fx();
        let wt = wt_of(&f.repo, "gh-actions-proxy");
        write_session(&f.projects_root, &wt, "22222222-2222-2222-2222-222222222222", "gh-actions-proxy", &wt, 1000);
        write_session(&f.projects_root, &f.repo, "11111111-1111-1111-1111-111111111111", "gh-actions-proxy", &f.repo, 9000);
        let r = resolve_tab_session(&f.repo, "gh-actions-proxy", &p(&f.projects_root)).unwrap().unwrap();
        assert_eq!(r.id, "22222222-2222-2222-2222-222222222222");
        assert_eq!(r.dir, wt);
    }

    #[test]
    fn resolves_a_plain_repo_root_session_when_there_is_no_worktree() {
        let f = fx();
        write_session(&f.projects_root, &f.repo, "aaaaaaaa-aaaa-aaaa-aaaa-aaaaaaaaaaaa", "migration-rollout", &f.repo, 1000);
        let r = resolve_tab_session(&f.repo, "migration-rollout", &p(&f.projects_root)).unwrap().unwrap();
        assert_eq!(r.id, "aaaaaaaa-aaaa-aaaa-aaaa-aaaaaaaaaaaa");
        assert_eq!(r.dir, f.repo);
    }

    #[test]
    fn returns_none_when_no_session_matches_the_name() {
        let f = fx();
        write_session(&f.projects_root, &f.repo, "bbbbbbbb-bbbb-bbbb-bbbb-bbbbbbbbbbbb", "something-else", &f.repo, 1000);
        assert!(resolve_tab_session(&f.repo, "nonexistent", &p(&f.projects_root)).unwrap().is_none());
    }

    #[test]
    fn resolves_to_the_last_recorded_cwd_when_a_session_moved_directories_mid_life() {
        let f = fx();
        let wt = wt_of(&f.repo, "synced-docs");
        write_session_with_cwd_change(&f.projects_root, &f.repo, "33333333-3333-3333-3333-333333333333", "synced-docs", &wt, &f.repo, 1000);
        let r = resolve_tab_session(&f.repo, "synced-docs", &p(&f.projects_root)).unwrap().unwrap();
        assert_eq!(r.id, "33333333-3333-3333-3333-333333333333");
        assert_eq!(r.dir, f.repo);
    }

    #[test]
    fn ignores_a_cwd_that_drifted_via_cd_subdir_mid_session() {
        let f = fx();
        let subdir = pjoin(&f.repo, "website-clerkai");
        write_session_with_cwd_change(&f.projects_root, &f.repo, "55555555-5555-5555-5555-555555555555", "rt", &f.repo, &subdir, 1000);
        let r = resolve_tab_session(&f.repo, "rt", &p(&f.projects_root)).unwrap().unwrap();
        assert_eq!(r.id, "55555555-5555-5555-5555-555555555555");
        assert_eq!(r.dir, f.repo);
    }

    // --- NamedSessionSearch: by name, across every project ---

    fn find_globally(name: &str, scope: &ConfigDirScope) -> Option<TabSession> {
        NamedSessionSearch::new(scope).unwrap().find(name)
    }

    #[test]
    fn reads_the_history_newest_first_once_and_no_further_than_needed() {
        let f = fx();
        let n = NamedSessionSearch::BATCH * 2 + 10;
        for i in 0..n {
            write_session(&f.projects_root, &f.repo, &format!("s{i}"), &format!("tab{i}"), &f.repo, 1000 + i as u64);
        }
        let mut search = NamedSessionSearch::new(&p(&f.projects_root)).unwrap();
        assert_eq!(search.find(&format!("tab{}", n - 1)).unwrap().id, format!("s{}", n - 1));
        assert_eq!(search.titles.len(), NamedSessionSearch::BATCH);
        // A name nobody has reads the rest, and the oldest one is then found in what was read.
        assert_eq!(search.find("nobody"), None);
        assert_eq!(search.titles.len(), n);
        // Proof that nothing is read twice: the transcripts are changed under it.
        for i in 0..n {
            write_session(&f.projects_root, &f.repo, &format!("s{i}"), "renamed", &f.repo, 1000);
        }
        assert_eq!(search.find("tab0").unwrap().id, "s0");
    }

    #[test]
    fn a_newer_trailer_or_an_old_name_does_not_answer_for_a_session() {
        let f = fx();
        write_session(&f.projects_root, &f.repo, "real", "api", &f.repo, 1000);
        write_session(&f.projects_root, &f.repo, "renamed", "api", &f.repo, 2000);
        let dir = pjoin(&f.projects_root, &path_to_project_slug(&f.repo));
        let file = pjoin(&dir, "renamed.jsonl");
        persist_session_title(&file, "renamed", "docs").unwrap();
        set_mtime(&file, 2000);
        let trailer = pjoin(&dir, "trailer.jsonl");
        fs::write(&trailer, "{\"type\":\"custom-title\",\"customTitle\":\"api\",\"sessionId\":\"trailer\"}\n").unwrap();
        set_mtime(&trailer, 3000);
        assert_eq!(find_globally("api", &p(&f.projects_root)).unwrap().id, "real");
        assert_eq!(find_globally("docs", &p(&f.projects_root)).unwrap().id, "renamed");
    }

    #[test]
    fn finds_a_title_and_a_cwd_far_from_the_end_across_read_boundaries() {
        let f = fx();
        let dir = pjoin(&f.projects_root, &path_to_project_slug(&f.repo));
        fs::create_dir_all(&dir).unwrap();
        let head = [
            json!({ "type": "custom-title", "customTitle": "old" }).to_string(),
            json!({ "type": "custom-title", "customTitle": "far é" }).to_string(),
            json!({ "type": "user", "cwd": f.repo, "message": { "role": "user", "content": "hello" } }).to_string(),
        ]
        .join("\n");
        // One line longer than a read, then the marker quoted inside a message and nested below the top level: neither
        // is a title.
        let long = json!({ "type": "assistant", "text": "x".repeat(TAIL_READ_BYTES * 3) }).to_string();
        let quoted = json!({ "type": "assistant", "text": "{\"customTitle\":\"quoted\"}", "r": { "customTitle": "nested", "cwd": "/n" } }).to_string();
        for pad in [0, 1, 7, TAIL_READ_BYTES - 40, TAIL_READ_BYTES] {
            let file = pjoin(&dir, "far.jsonl");
            fs::write(&file, format!("{head}\n{long}\n{quoted}\n{}", " ".repeat(pad))).unwrap();
            let hit = find_globally("far é", &p(&f.projects_root)).unwrap_or_else(|| panic!("pad {pad}"));
            assert_eq!((hit.id.as_str(), &hit.dir), ("far", &f.repo));
            assert_eq!(find_globally("nested", &p(&f.projects_root)), None);
        }
    }

    #[test]
    fn globally_resolves_to_the_last_recorded_cwd() {
        let f = fx();
        let wt = wt_of(&f.repo, "synced-docs");
        write_session_with_cwd_change(&f.projects_root, &f.repo, "44444444-4444-4444-4444-444444444444", "synced-docs", &wt, &f.repo, 1000);
        assert_eq!(find_globally("synced-docs", &p(&f.projects_root)).unwrap().dir, f.repo);
    }

    #[test]
    fn globally_ignores_a_cwd_that_drifted() {
        let f = fx();
        let subdir = pjoin(&f.repo, "website-clerkai");
        write_session_with_cwd_change(&f.projects_root, &f.repo, "66666666-6666-6666-6666-666666666666", "rt", &f.repo, &subdir, 1000);
        assert_eq!(find_globally("rt", &p(&f.projects_root)).unwrap().dir, f.repo);
    }

    // --- rename persistence ---

    #[test]
    fn locates_a_session_file_in_the_cwd_project_dir() {
        let f = fx();
        write_session(&f.projects_root, &f.repo, "aaaaaaaa-aaaa-aaaa-aaaa-aaaaaaaaaaaa", "old-name", &f.repo, 1000);
        let file = find_session_file_by_id("aaaaaaaa-aaaa-aaaa-aaaa-aaaaaaaaaaaa", &[&f.repo], &p(&f.projects_root));
        assert_eq!(
            file.unwrap(),
            pjoin(&pjoin(&f.projects_root, &path_to_project_slug(&f.repo)), "aaaaaaaa-aaaa-aaaa-aaaa-aaaaaaaaaaaa.jsonl")
        );
    }

    #[test]
    fn locates_a_worktree_session_by_its_launch_dir_even_if_the_worktree_is_gone() {
        let f = fx();
        let wt = wt_of(&f.repo, "feature-x");
        write_session(&f.projects_root, &wt, "bbbbbbbb-bbbb-bbbb-bbbb-bbbbbbbbbbbb", "feature-x", &wt, 1000);
        let file = find_session_file_by_id("bbbbbbbb-bbbb-bbbb-bbbb-bbbbbbbbbbbb", &[&f.repo, &wt], &p(&f.projects_root));
        assert_eq!(
            file.unwrap(),
            pjoin(&pjoin(&f.projects_root, &path_to_project_slug(&wt)), "bbbbbbbb-bbbb-bbbb-bbbb-bbbbbbbbbbbb.jsonl")
        );
    }

    #[test]
    fn returns_none_when_no_file_matches_the_id() {
        let f = fx();
        assert!(find_session_file_by_id("no-such-id", &[&f.repo], &p(&f.projects_root)).is_none());
    }

    #[test]
    fn appends_a_custom_title_line_so_the_new_name_resolves() {
        let f = fx();
        let id = "cccccccc-cccc-cccc-cccc-cccccccccccc";
        write_session(&f.projects_root, &f.repo, id, "old-name", &f.repo, 1000);
        let scope = p(&f.projects_root);

        assert_eq!(resolve_tab_session(&f.repo, "old-name", &scope).unwrap().unwrap().id, id);
        assert!(resolve_tab_session(&f.repo, "new-name", &scope).unwrap().is_none());

        let file = find_session_file_by_id(id, &[&f.repo], &scope).unwrap();
        persist_session_title(&file, id, "new-name").unwrap();

        let text = fs::read_to_string(&file).unwrap();
        let last: Value = serde_json::from_str(text.trim_end().split('\n').last().unwrap()).unwrap();
        assert_eq!(last, json!({ "type": "custom-title", "customTitle": "new-name", "sessionId": id }));

        assert_eq!(find_globally("new-name", &scope).unwrap().id, id);
        assert!(find_globally("old-name", &scope).is_none());
    }

    // --- discovery across Claude config dirs ---

    struct Multi {
        _g: Vec<tempfile::TempDir>,
        default_root: String,
        alt_root: String,
        repo: String,
        dirs: Vec<ClaudeConfigDir>,
    }
    fn multi() -> Multi {
        let (g1, default_root) = tmp("cctabs-default-");
        let (g2, alt_root) = tmp("cctabs-alt-");
        let (g3, repo) = tmp("cctabs-repo-");
        let dirs = vec![
            ClaudeConfigDir { root: default_root.clone(), projects_root: pjoin(&default_root, "projects"), backend: None },
            ClaudeConfigDir {
                root: alt_root.clone(),
                projects_root: pjoin(&alt_root, "projects"),
                backend: Some("work".into()),
            },
        ];
        Multi { _g: vec![g1, g2, g3], default_root, alt_root, repo, dirs }
    }
    impl Multi {
        fn in_default(&self) -> String {
            pjoin(&self.default_root, "projects")
        }
        fn in_alt(&self) -> String {
            pjoin(&self.alt_root, "projects")
        }
        fn scope(&self) -> ConfigDirScope {
            ConfigDirScope::Dirs(self.dirs.clone())
        }
        fn as_default(&self) -> ConfigDirScope {
            ConfigDirScope::Dirs(vec![
                ClaudeConfigDir { root: default_config_root(), projects_root: self.in_default(), backend: None },
                self.dirs[1].clone(),
            ])
        }
    }

    #[test]
    fn finds_a_session_that_exists_only_in_a_non_default_config_dir() {
        let m = multi();
        write_session(&m.in_alt(), &m.repo, "c1ae54cf-728b-40e5-a4a1-c34ac017968b", "work-login", &m.repo, 1000);
        assert_eq!(find_globally("work-login", &p(&m.in_default())), None);
        assert_eq!(find_globally("work-login", &m.scope()).unwrap().id, "c1ae54cf-728b-40e5-a4a1-c34ac017968b");
        assert_eq!(find_sessions_by_name(&m.repo, "work-login", &m.scope()).unwrap().len(), 1);
        assert_eq!(
            resolve_tab_session(&m.repo, "work-login", &m.scope()).unwrap().unwrap().id,
            "c1ae54cf-728b-40e5-a4a1-c34ac017968b"
        );
    }

    #[test]
    fn infers_the_backend_from_the_config_dir_the_session_was_found_in() {
        let m = multi();
        write_session(&m.in_alt(), &m.repo, "aaaaaaaa-0000-0000-0000-000000000001", "work", &m.repo, 1000);
        let origins = [
            find_globally("work", &m.scope()).unwrap().origin,
            find_sessions_by_name(&m.repo, "work", &m.scope()).unwrap()[0].origin.clone(),
            resolve_tab_session(&m.repo, "work", &m.scope()).unwrap().unwrap().origin,
        ];
        for o in origins {
            assert_eq!(o.backend.as_deref(), Some("work"));
            assert_eq!(o.config_dir.as_deref(), Some(m.alt_root.as_str()));
        }
    }

    #[test]
    fn gives_default_config_dir_sessions_no_backend_and_no_config_dir() {
        let m = multi();
        write_session(&m.in_default(), &m.repo, "bbbbbbbb-0000-0000-0000-000000000002", "plain", &m.repo, 1000);
        let hit = find_globally("plain", &m.as_default()).unwrap();
        assert!(hit.origin.backend.is_none());
        assert!(hit.origin.config_dir.is_none());
    }

    #[test]
    fn picks_the_newest_when_the_same_name_exists_in_two_config_dirs() {
        let m = multi();
        write_session(&m.in_default(), &m.repo, "dddddddd-0000-0000-0000-000000000003", "shared", &m.repo, 1000);
        write_session(&m.in_alt(), &m.repo, "eeeeeeee-0000-0000-0000-000000000004", "shared", &m.repo, 9000);
        let hit = find_globally("shared", &m.scope()).unwrap();
        assert_eq!(hit.id, "eeeeeeee-0000-0000-0000-000000000004");
        assert_eq!(hit.origin.backend.as_deref(), Some("work"));
        assert_eq!(
            resolve_tab_session(&m.repo, "shared", &m.scope()).unwrap().unwrap().id,
            "eeeeeeee-0000-0000-0000-000000000004"
        );
    }

    #[test]
    fn reports_where_a_session_id_lives() {
        let m = multi();
        let id = "c1ae54cf-728b-40e5-a4a1-c34ac017968b";
        write_session(&m.in_alt(), &m.repo, id, "work-login", &m.repo, 1000);
        for input in [id, "c1ae54cf"] {
            assert_eq!(
                locate_session_by_id(input, None, &m.scope()).unwrap(),
                Some(LocatedSession {
                    id: id.into(),
                    origin: SessionOrigin { backend: Some("work".into()), config_dir: Some(m.alt_root.clone()) },
                })
            );
        }
        assert_eq!(expand_session_id("c1ae54cf", None, &m.scope()).unwrap().as_deref(), Some(id));
    }

    #[test]
    fn prefers_the_default_config_dir_when_the_same_id_exists_in_both() {
        let m = multi();
        let id = "ffffffff-0000-0000-0000-000000000005";
        write_session(&m.in_default(), &m.repo, id, "copied", &m.repo, 1000);
        write_session(&m.in_alt(), &m.repo, id, "copied", &m.repo, 2000);
        assert_eq!(
            locate_session_by_id(id, None, &m.as_default()).unwrap(),
            Some(LocatedSession { id: id.into(), origin: SessionOrigin::default() })
        );
    }

    #[test]
    fn still_refuses_a_prefix_that_matches_two_different_sessions() {
        let m = multi();
        write_session(&m.in_default(), &m.repo, "99999999-0000-0000-0000-000000000006", "a", &m.repo, 1000);
        write_session(&m.in_alt(), &m.repo, "99999999-0000-0000-0000-000000000007", "b", &m.repo, 2000);
        assert!(locate_session_by_id("99999999", None, &m.scope()).unwrap().is_none());
    }

    #[test]
    fn lists_names_from_every_config_dir_when_a_lookup_fails() {
        let m = multi();
        write_session(&m.in_default(), &m.repo, "aaaaaaaa-0000-0000-0000-00000000000a", "local-one", &m.repo, 1000);
        write_session(&m.in_alt(), &m.repo, "bbbbbbbb-0000-0000-0000-00000000000b", "work-one", &m.repo, 2000);
        let names = list_session_names(&m.repo, &m.scope()).unwrap();
        let mut sorted: Vec<&str> = names.iter().map(|n| n.name.as_str()).collect();
        sorted.sort();
        assert_eq!(sorted, vec!["local-one", "work-one"]);
        assert_eq!(names.iter().find(|n| n.name == "work-one").unwrap().backend.as_deref(), Some("work"));
        assert!(names.iter().find(|n| n.name == "local-one").unwrap().backend.is_none());
    }

    // --- hasPriorSessions ---

    fn prior_scope(projects_root: &str) -> ConfigDirScope {
        ConfigDirScope::Dirs(vec![ClaudeConfigDir {
            root: pjoin(projects_root, ".."),
            projects_root: projects_root.to_string(),
            backend: None,
        }])
    }

    #[test]
    fn has_prior_sessions_when_the_directory_already_holds_a_transcript() {
        let f = fx();
        let dir = pjoin(&f.projects_root, &path_to_project_slug(&f.repo));
        fs::create_dir_all(&dir).unwrap();
        fs::write(pjoin(&dir, "aaaaaaaa-1111-2222-3333-444444444444.jsonl"), "{}\n").unwrap();
        assert!(has_prior_sessions(&f.repo, &prior_scope(&f.projects_root)));
    }

    #[test]
    fn no_prior_sessions_for_a_directory_claude_has_never_opened() {
        let f = fx();
        assert!(!has_prior_sessions(&f.repo, &prior_scope(&f.projects_root)));
    }

    #[test]
    fn no_prior_sessions_when_the_project_dir_holds_no_transcript() {
        let f = fx();
        fs::create_dir_all(pjoin(&f.projects_root, &path_to_project_slug(&f.repo))).unwrap();
        assert!(!has_prior_sessions(&f.repo, &prior_scope(&f.projects_root)));
    }

    // --- a metadata-only trailer never stands in for its session ---

    #[cfg(not(windows))]
    struct Trailer {
        _g: Vec<tempfile::TempDir>,
        dirs: Vec<ClaudeConfigDir>,
    }
    #[cfg(not(windows))]
    const TRAILER_ID: &str = "aaaa1111-2222-4333-8444-555566667777";
    #[cfg(not(windows))]
    fn trailer_fx() -> Trailer {
        let (g1, root_a) = tmp("cctabs-trailer-a-");
        let (g2, root_b) = tmp("cctabs-trailer-b-");
        let repo = "/work/repo";
        let wt = "/work/repo/.claude/worktrees/feature";
        let dirs = vec![
            ClaudeConfigDir { root: root_b.clone(), projects_root: pjoin(&root_b, "projects"), backend: None },
            ClaudeConfigDir {
                root: root_a.clone(),
                projects_root: pjoin(&root_a, "projects"),
                backend: Some("other-account".into()),
            },
        ];
        // The real conversation, in B, under the repo root's slug.
        write_session(&dirs[0].projects_root, repo, TRAILER_ID, "feature", repo, 1_000);
        // The trailer, in A, under the worktree's slug — and NEWER, as trailers are.
        let trailer_dir = pjoin(&dirs[1].projects_root, &path_to_project_slug(wt));
        fs::create_dir_all(&trailer_dir).unwrap();
        let trailer = pjoin(&trailer_dir, &format!("{TRAILER_ID}.jsonl"));
        let lines = [
            json!({ "type": "custom-title", "customTitle": "feature", "sessionId": TRAILER_ID }),
            json!({ "type": "agent-name", "agentName": "feature", "sessionId": TRAILER_ID }),
            json!({ "type": "permission-mode", "permissionMode": "auto", "sessionId": TRAILER_ID }),
        ];
        fs::write(&trailer, lines.iter().map(|l| l.to_string()).collect::<Vec<_>>().join("\n") + "\n").unwrap();
        set_mtime(&trailer, 2_000);
        Trailer { _g: vec![g1, g2], dirs }
    }

    #[cfg(not(windows))]
    #[test]
    fn a_trailer_is_not_what_the_by_title_lookup_resolves_a_worktree_tab_to() {
        let t = trailer_fx();
        let r = resolve_tab_session("/work/repo", "feature", &ConfigDirScope::Dirs(t.dirs.clone())).unwrap().unwrap();
        assert_eq!(r.id, TRAILER_ID);
        assert!(r.origin.backend.is_none());
    }

    #[cfg(not(windows))]
    #[test]
    fn a_trailer_is_not_what_an_id_lookup_returns() {
        let t = trailer_fx();
        let r = locate_session_by_id(TRAILER_ID, None, &ConfigDirScope::Dirs(t.dirs.clone())).unwrap().unwrap();
        assert!(r.origin.backend.is_none());
    }

    #[test]
    fn slug_matches_the_ts_rule_for_ordinary_paths() {
        #[cfg(not(windows))]
        assert_eq!(path_to_project_slug("/Users/me/My Project"), "-Users-me-My-Project");
    }
}
