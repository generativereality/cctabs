//! Port of `src/core/codex-sessions.ts`: Codex rollouts on disk, and which one each tab's Codex process is on.
//!
//! The `codex-sessions.test.ts` cases for `codexLaunchBody` (open-codex), `parseManifest` (manifest) and
//! `placeholderClaudeLine` (suspend) live with those modules' ports.

use std::collections::HashMap;
use std::fs;
use std::io::Read;
use std::sync::LazyLock;

use regex::Regex;
use serde::Serialize;
use serde_json::Value;

use crate::core::claude_procs::{ancestors_of, descendants_of, is_claude_command, ProcRow, ProcTab};
use crate::core::codex::{command_words, is_codex_command};
use crate::core::config::home_dir;
use crate::core::restore_age::js_date_parse;
use crate::core::session::pjoin;

/// One Codex rollout, from its metadata line.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct CodexSession {
    pub id: String,
    pub cwd: String,
    /// Epoch ms.
    pub started_at: i64,
    pub file: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub forked_from_id: Option<String>,
}

static NODE_ARGV0: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"(?i)(?:^|[\\/])node(?:\.exe)?$").unwrap());
static UUID: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"(?i)^[0-9a-f]{8}(?:-[0-9a-f]{4}){3}-[0-9a-f]{12}$").unwrap()
});

fn is_wrapper(command: &str) -> bool {
    NODE_ARGV0.is_match(command_words(command).first().map(|s| s.as_str()).unwrap_or(""))
}

/// `join(CODEX_HOME || ~/.codex, 'sessions')`.
pub fn codex_sessions_root() -> String {
    let home = std::env::var("CODEX_HOME")
        .ok()
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| home_dir().join(".codex").to_string_lossy().to_string());
    pjoin(&home, "sessions")
}

/// `p?.session_id ?? p?.id` as a string.
fn meta_id(p: Option<&Value>) -> Option<&str> {
    let p = p?;
    match p.get("session_id") {
        Some(v) if !v.is_null() => v.as_str(),
        _ => p.get("id").and_then(Value::as_str),
    }
}

/// `Date.parse(p?.timestamp ?? row.timestamp)`.
fn meta_time(row: &Value) -> Option<i64> {
    let p = row.get("payload");
    let ts = match p.and_then(|p| p.get("timestamp")) {
        Some(v) if !v.is_null() => v,
        _ => row.get("timestamp")?,
    };
    js_date_parse(ts.as_str()?)
}

/// Read only the metadata line, never the potentially huge conversation. `root` defaults to [`codex_sessions_root`].
pub fn read_codex_sessions(root: Option<&str>) -> Vec<CodexSession> {
    let root = root.map(str::to_string).unwrap_or_else(codex_sessions_root);
    let mut out = Vec::new();
    walk(&root, &mut out);
    out
}

fn walk(dir: &str, out: &mut Vec<CodexSession>) {
    let Ok(entries) = fs::read_dir(dir) else { return };
    for ent in entries.flatten() {
        let name = ent.file_name().to_string_lossy().to_string();
        let file = pjoin(dir, &name);
        if ent.file_type().is_ok_and(|t| t.is_dir()) {
            walk(&file, out);
            continue;
        }
        if !name.starts_with("rollout-") || !name.ends_with(".jsonl") {
            continue;
        }
        // Partially written or inaccessible rollouts are skipped.
        if let Some(s) = read_meta(&file) {
            out.push(s);
        }
    }
}

fn read_meta(file: &str) -> Option<CodexSession> {
    let mut f = fs::File::open(file).ok()?;
    let mut buf = Vec::with_capacity(65536);
    f.by_ref().take(65536).read_to_end(&mut buf).ok()?;
    let text = String::from_utf8_lossy(&buf);
    let row: Value = serde_json::from_str(text.split('\n').next().unwrap_or("")).ok()?;
    let p = row.get("payload");
    let id = meta_id(p)?;
    let started_at = meta_time(&row)?;
    let cwd = p?.get("cwd").and_then(Value::as_str)?;
    if row.get("type").and_then(Value::as_str) != Some("session_meta") || !UUID.is_match(id) {
        return None;
    }
    Some(CodexSession {
        id: id.to_string(),
        cwd: cwd.to_string(),
        started_at,
        file: file.to_string(),
        forked_from_id: p?.get("forked_from_id").and_then(Value::as_str).map(str::to_string),
    })
}

/// Only a UUID immediately following the resume subcommand is accepted.
pub fn codex_resume_id(command: &str) -> Option<String> {
    codex_subcommand_id(command, "resume")
}

pub fn codex_fork_id(command: &str) -> Option<String> {
    codex_subcommand_id(command, "fork")
}

fn codex_subcommand_id(command: &str, subcommand: &str) -> Option<String> {
    if !is_codex_command(command) {
        return None;
    }
    let words = command_words(command);
    let at = if NODE_ARGV0.is_match(words.first().map(|s| s.as_str()).unwrap_or("")) { 2 } else { 1 };
    if words.get(at).map(|s| s.as_str()) != Some(subcommand) {
        return None;
    }
    // Flags may precede the id; UUID-shaped prompts aren't resume ids on fresh launches.
    words.iter().skip(at + 1).find(|w| UUID.is_match(w)).map(|w| w.to_lowercase())
}

/// A tab's Codex process, and the rollout it is on when that is known for certain.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CodexTabMatch {
    pub proc: ProcRow,
    pub session: Option<CodexSession>,
    pub id: Option<String>,
}

/// Pair each tab with the Codex running under its shell, and that Codex's rollout. Pure.
pub fn match_codex_tabs(tabs: &[ProcTab], rows: &[ProcRow], sessions: &[CodexSession]) -> HashMap<String, CodexTabMatch> {
    let mut out: HashMap<String, CodexTabMatch> = HashMap::new();
    // Tab ids in insertion order, as the TS Map iterates.
    let mut order: Vec<String> = Vec::new();
    let mut possibilities: HashMap<String, Vec<String>> = HashMap::new();
    for tab in tabs {
        let Some(shell_pid) = tab.shell_pid.filter(|p| *p != 0) else { continue };
        let root = rows.iter().find(|r| r.pid == shell_pid);
        // Prefer the native child to the npm wrapper: it owns the TUI and its cwd.
        let under: Vec<ProcRow> = root
            .cloned()
            .into_iter()
            .chain(descendants_of(shell_pid, rows))
            .filter(|r| is_codex_command(&r.command))
            .collect();
        let Some(proc) = under.iter().find(|r| !is_wrapper(&r.command)).or(under.first()).cloned() else { continue };
        // A Codex tool started by Claude does not own Claude's terminal tab.
        let chain = ancestors_of(proc.pid, rows, 64);
        let end = chain.iter().position(|p| *p == shell_pid).unwrap_or(chain.len());
        let between = if end > 1 { &chain[1..end] } else { &[][..] };
        if between.iter().any(|pid| rows.iter().any(|r| r.pid == *pid && is_claude_command(&r.command))) {
            continue;
        }
        if !out.contains_key(&tab.tab_id) {
            order.push(tab.tab_id.clone());
        }
        if let Some(id) = codex_resume_id(&proc.command) {
            let session = sessions.iter().find(|s| s.id == id).cloned();
            out.insert(tab.tab_id.clone(), CodexTabMatch { proc, id: Some(id), session });
            continue;
        }
        let forked_from_id = codex_fork_id(&proc.command);
        let cwd = proc.cwd.clone().or_else(|| tab.cwd.clone());
        // A fresh rollout is created after its process starts and, when tabs are opened one after another, before the
        // NEXT fresh Codex in the same folder starts. Without that upper bound, four tabs opened 3s apart in one repo
        // each fitted all later rollouts, the never-guess rule below cleared every id, and restart-tabby saved none
        // of them (demo rehearsal 2026-10-26). Start times are whole seconds, so two launches in the same second still
        // overlap and still refuse; so does a window holding no rollout or two.
        let candidates: Vec<&CodexSession> = match proc.started_at {
            None => Vec::new(),
            Some(start) => {
                let next_start = rows
                    .iter()
                    .filter(|r| {
                        r.pid != proc.pid
                            && is_codex_command(&r.command)
                            && !is_wrapper(&r.command)
                            && codex_resume_id(&r.command).is_none()
                            && codex_fork_id(&r.command) == forked_from_id
                            && r.started_at.is_some_and(|t| t > start)
                            && same_codex_cwd(r.cwd.as_deref(), cwd.as_deref().unwrap_or(""))
                    })
                    .filter_map(|r| r.started_at)
                    .min()
                    .unwrap_or(i64::MAX);
                sessions
                    .iter()
                    .filter(|s| {
                        s.forked_from_id == forked_from_id
                            && same_codex_cwd(cwd.as_deref(), &s.cwd)
                            && s.started_at >= start
                            && s.started_at - start < 120_000
                            && s.started_at < next_start
                    })
                    .collect()
            }
        };
        possibilities.insert(tab.tab_id.clone(), candidates.iter().map(|s| s.id.clone()).collect());
        let m = if candidates.len() == 1 {
            CodexTabMatch { proc, id: Some(candidates[0].id.clone()), session: Some(candidates[0].clone()) }
        } else {
            CodexTabMatch { proc, id: None, session: None }
        };
        out.insert(tab.tab_id.clone(), m);
    }
    // Two fresh processes in one directory can both fit one rollout. Never guess.
    let mut counts: HashMap<String, usize> = HashMap::new();
    for tab in &order {
        let m = &out[tab];
        let ids: Vec<String> = match possibilities.get(tab) {
            Some(p) => p.clone(),
            None => m.id.iter().cloned().collect(),
        };
        for id in ids {
            *counts.entry(id).or_default() += 1;
        }
    }
    for tab in &order {
        let m = out.get_mut(tab).unwrap();
        let Some(id) = &m.id else { continue };
        if codex_resume_id(&m.proc.command).is_some() {
            continue;
        }
        if counts.get(id).copied().unwrap_or(0) > 1 {
            m.id = None;
            m.session = None;
        }
    }
    out
}

/// Session id → the native Codex pids running it, reading the rollouts under [`codex_sessions_root`].
pub fn codex_live_session_pids(rows: &[ProcRow]) -> HashMap<String, Vec<u32>> {
    codex_live_session_pids_with(rows, &read_codex_sessions(None))
}

/// [`codex_live_session_pids`] against a given set of rollouts. Pure.
pub fn codex_live_session_pids_with(rows: &[ProcRow], sessions: &[CodexSession]) -> HashMap<String, Vec<u32>> {
    let mut out: HashMap<String, Vec<u32>> = HashMap::new();
    let native: Vec<&ProcRow> = rows.iter().filter(|r| is_codex_command(&r.command) && !is_wrapper(&r.command)).collect();
    let tabs: Vec<ProcTab> = native
        .iter()
        .map(|r| ProcTab { tab_id: r.pid.to_string(), name: String::new(), shell_pid: Some(r.pid), cwd: None })
        .collect();
    let matches = match_codex_tabs(&tabs, rows, sessions);
    for t in &tabs {
        let Some(m) = matches.get(&t.tab_id) else { continue };
        if let Some(id) = &m.id {
            out.entry(id.clone()).or_default().push(m.proc.pid);
        }
    }
    out
}

static UNC_PREFIX: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"(?i)^//\?/UNC/").unwrap());
static DRIVE: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"(?i)^[a-z]:/").unwrap());

/// Do two folders name the same place? Windows paths compare case-insensitively with `\\?\` prefixes dropped; POSIX
/// paths through their real path, so a symlinked alias matches.
pub fn same_codex_cwd(a: Option<&str>, b: &str) -> bool {
    fn normalize(p: &str) -> String {
        let raw = p.replace('\\', "/");
        let slash = if UNC_PREFIX.is_match(&raw) {
            format!("//{}", &raw[8..])
        } else {
            raw.strip_prefix("//?/").map(str::to_string).unwrap_or(raw)
        };
        if DRIVE.is_match(&slash) || slash.starts_with("//") {
            return slash.to_lowercase();
        }
        match fs::canonicalize(p) {
            Ok(r) => r.to_string_lossy().to_string(),
            Err(_) => p.to_string(),
        }
    }
    match a {
        Some(a) => normalize(a) == normalize(b),
        None => false,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::core::claude_procs::parse_windows_processes;
    use crate::core::session::test_support::tmp;

    const ID: &str = "12345678-1234-1234-1234-123456789abc";

    fn session() -> CodexSession {
        CodexSession { id: ID.into(), cwd: "/scratch".into(), started_at: 1100, file: "/rollout.jsonl".into(), forked_from_id: None }
    }
    fn tab(id: &str, shell: u32) -> ProcTab {
        ProcTab { tab_id: id.into(), name: id.into(), shell_pid: Some(shell), cwd: None }
    }
    fn tabs() -> Vec<ProcTab> {
        vec![ProcTab { tab_id: "a".into(), name: "renamed".into(), shell_pid: Some(10), cwd: None }]
    }
    fn row(pid: u32, ppid: u32, command: &str) -> ProcRow {
        ProcRow { pid, ppid, command: command.into(), ..Default::default() }
    }
    fn rows() -> Vec<ProcRow> {
        vec![
            row(10, 1, "zsh"),
            ProcRow { pid: 11, ppid: 10, command: "/bin/codex hello".into(), cwd: Some("/scratch".into()), started_at: Some(1000) },
        ]
    }
    fn id_of(m: &HashMap<String, CodexTabMatch>, tab: &str) -> Option<String> {
        m.get(tab).and_then(|m| m.id.clone())
    }

    #[test]
    fn reads_id_and_session_id_metadata_ignoring_malformed_files() {
        let (_g, root) = tmp("cctabs-codex-");
        fs::create_dir(pjoin(&root, "2026")).unwrap();
        let meta = serde_json::json!({ "type": "session_meta", "timestamp": "2026-10-16T10:00:00Z", "payload": { "id": ID, "cwd": "/scratch", "forked_from_id": "parent-id" } });
        fs::write(pjoin(&pjoin(&root, "2026"), "rollout-one.jsonl"), format!("{meta}\nlarge conversation")).unwrap();
        fs::write(pjoin(&root, "rollout-bad.jsonl"), "{").unwrap();
        let got = read_codex_sessions(Some(&root));
        assert_eq!(got.iter().map(|s| s.id.as_str()).collect::<Vec<_>>(), vec![ID]);
        assert_eq!(got[0].forked_from_id.as_deref(), Some("parent-id"));
    }

    #[test]
    fn matches_shell_descendants_independently_of_tab_name() {
        assert_eq!(id_of(&match_codex_tabs(&tabs(), &rows(), &[session()]), "a").as_deref(), Some(ID));
        let mut t = tabs();
        t[0].shell_pid = Some(99);
        assert_eq!(match_codex_tabs(&t, &rows(), &[session()]).len(), 0);
    }

    #[test]
    fn resume_argv_is_exact_even_without_rollout_or_cwd() {
        assert_eq!(codex_resume_id(&format!("codex resume -m gpt {ID}")).as_deref(), Some(ID));
        assert_eq!(codex_resume_id(&format!("codex {ID}")), None);
        assert_eq!(codex_resume_id(&format!("zsh -c codex resume {ID}")), None);
        let mut r = rows();
        r[1].command = format!("codex resume {ID}");
        assert_eq!(id_of(&match_codex_tabs(&tabs(), &r, &[]), "a").as_deref(), Some(ID));
    }

    #[test]
    fn refuses_old_multiple_wrong_directory_and_shared_candidates() {
        let old = CodexSession { started_at: 999, ..session() };
        assert_eq!(id_of(&match_codex_tabs(&tabs(), &rows(), &[old]), "a"), None);
        let other = CodexSession { id: "other".into(), ..session() };
        assert_eq!(id_of(&match_codex_tabs(&tabs(), &rows(), &[session(), other]), "a"), None);
        let elsewhere = CodexSession { cwd: "/other".into(), ..session() };
        assert_eq!(id_of(&match_codex_tabs(&tabs(), &rows(), &[elsewhere]), "a"), None);
        let mut two = tabs();
        two.push(ProcTab { tab_id: "b".into(), name: "b".into(), shell_pid: Some(20), cwd: None });
        let mut procs = rows();
        procs.push(ProcRow { pid: 21, ppid: 20, ..rows()[1].clone() });
        assert!(match_codex_tabs(&two, &procs, &[session()]).values().all(|m| m.id.is_none()));
    }

    #[test]
    fn tabs_opened_one_after_another_in_one_folder_each_get_their_own_rollout() {
        // The demo rehearsal's timings, 2026-10-26: four fresh Codex tabs in one repo, started 3s apart (ps reports
        // whole seconds), each rollout created ~0.7s in.
        let starts = [22_000, 25_000, 28_000, 31_000];
        let created = [22_750, 25_572, 28_709, 32_109];
        let ids: Vec<String> = (0..4).map(|i| format!("0000000{i}-1234-1234-1234-123456789abc")).collect();
        let four: Vec<ProcTab> = (0..4).map(|i| tab(&format!("t{i}"), 100 + i * 10)).collect();
        let procs: Vec<ProcRow> = starts
            .iter()
            .enumerate()
            .flat_map(|(i, s)| {
                let i = i as u32;
                vec![
                    row(100 + i * 10, 1, "zsh"),
                    ProcRow { pid: 101 + i * 10, ppid: 100 + i * 10, command: "/bin/codex -C /repo hi".into(), cwd: Some("/repo".into()), started_at: Some(*s) },
                ]
            })
            .collect();
        let rollouts: Vec<CodexSession> = created
            .iter()
            .enumerate()
            .map(|(i, s)| CodexSession { id: ids[i].clone(), cwd: "/repo".into(), started_at: *s, file: format!("/r{i}.jsonl"), forked_from_id: None })
            .collect();
        let got = match_codex_tabs(&four, &procs, &rollouts);
        assert_eq!(four.iter().map(|t| id_of(&got, &t.tab_id)).collect::<Vec<_>>(), ids.iter().cloned().map(Some).collect::<Vec<_>>());
        // Two launches in the same second cannot be told apart: still no guess.
        let same_second: Vec<ProcRow> =
            procs.iter().map(|r| if r.pid == 111 { ProcRow { started_at: Some(22_000), ..r.clone() } } else { r.clone() }).collect();
        let unsure = match_codex_tabs(&four, &same_second, &rollouts);
        assert_eq!(id_of(&unsure, "t0"), None);
        assert_eq!(id_of(&unsure, "t1"), None);
        // A rollout late enough to land in the next tab's window: that window holds two and the first holds none, so
        // neither tab is guessed.
        let late: Vec<CodexSession> =
            rollouts.iter().enumerate().map(|(i, r)| if i == 0 { CodexSession { started_at: 25_100, ..r.clone() } } else { r.clone() }).collect();
        let late_got = match_codex_tabs(&four, &procs, &late);
        assert_eq!(id_of(&late_got, "t0"), None);
        assert_eq!(id_of(&late_got, "t1"), None);
        assert_eq!(id_of(&late_got, "t2"), Some(ids[2].clone()));
    }

    #[test]
    fn a_codex_child_tool_under_claude_does_not_become_the_terminal_engine() {
        let r = rows();
        let nested = vec![r[0].clone(), row(12, 10, "claude"), ProcRow { ppid: 12, ..r[1].clone() }];
        assert_eq!(match_codex_tabs(&tabs(), &nested, &[session()]).len(), 0);
    }

    #[test]
    fn a_fork_is_matched_to_its_new_rollout_without_making_its_fresh_source_ambiguous() {
        let source = CodexSession { id: "11111111-1111-1111-1111-111111111111".into(), cwd: "/tmp".into(), started_at: 1100, file: "source".into(), forked_from_id: None };
        let fork = CodexSession { id: "22222222-2222-2222-2222-222222222222".into(), cwd: "/tmp".into(), started_at: 2100, file: "fork".into(), forked_from_id: Some(source.id.clone()) };
        let rows = vec![
            ProcRow { pid: 10, ppid: 1, command: "codex hello".into(), cwd: Some("/tmp".into()), started_at: Some(1000) },
            ProcRow { pid: 20, ppid: 1, command: format!("codex fork -m test {}", source.id), cwd: Some("/tmp".into()), started_at: Some(2000) },
        ];
        let tabs = vec![
            ProcTab { tab_id: "source".into(), name: String::new(), shell_pid: Some(10), cwd: None },
            ProcTab { tab_id: "fork".into(), name: String::new(), shell_pid: Some(20), cwd: None },
        ];
        let m = match_codex_tabs(&tabs, &rows, &[source.clone(), fork.clone()]);
        assert_eq!(id_of(&m, "source"), Some(source.id.clone()));
        assert_eq!(id_of(&m, "fork"), Some(fork.id.clone()));
        assert_ne!(id_of(&m, "fork"), Some(source.id));
    }

    // codex-parity.test.ts

    const A: &str = "11111111-1111-1111-1111-111111111111";

    #[test]
    fn windows_cim_command_lines_preserve_quoted_executable_paths_and_exact_resume_ids() {
        let json = serde_json::json!([
            { "pid": 10, "ppid": 1, "command": "cmd.exe" },
            { "pid": 11, "ppid": 10, "command": format!("\"C:\\Program Files\\Codex\\codex.exe\" resume {A}"), "startedAt": "2026-10-17T10:00:00Z" },
        ]);
        let rows = parse_windows_processes(&json.to_string()).unwrap();
        assert!(is_codex_command(&rows[1].command));
        assert!(!is_codex_command("\"C:\\Program Files\\Codex\\codex.exe\" app-server"));
        assert!(is_claude_command("\"C:\\Program Files\\Claude\\claude.exe\""));
        assert_eq!(id_of(&match_codex_tabs(&[tab("t", 10)], &rows, &[]), "t").as_deref(), Some(A));
        assert!(same_codex_cwd(Some("C:\\Users\\DEV"), "c:/users/dev"));
        assert!(same_codex_cwd(Some(r"\\?\C:\Users\dev"), "c:/users/dev"));
        assert!(same_codex_cwd(Some(r"\\?\UNC\server\share"), r"\\server\share"));
        let fresh = vec![rows[0].clone(), ProcRow { command: "codex.exe".into(), started_at: Some(1000), ..rows[1].clone() }];
        let t = ProcTab { cwd: Some("C:\\work".into()), ..tab("t", 10) };
        let s = CodexSession { id: A.into(), cwd: "c:/WORK".into(), started_at: 1100, file: "x".into(), forked_from_id: None };
        assert_eq!(id_of(&match_codex_tabs(&[t], &fresh, &[s]), "t").as_deref(), Some(A));
    }

    #[test]
    fn quoted_windows_npm_wrappers_are_not_counted_as_a_second_native_session() {
        let rows = vec![
            row(10, 1, &format!("\"C:\\Program Files\\nodejs\\node.exe\" \"C:\\npm\\node_modules\\@openai\\codex\\bin\\codex.js\" resume {A}")),
            row(11, 10, &format!("\"C:\\Program Files\\Codex\\codex.exe\" resume {A}")),
        ];
        assert_eq!(codex_live_session_pids_with(&rows, &[]).get(A), Some(&vec![11]));
    }

    #[cfg(unix)]
    #[test]
    fn posix_symlink_cwd_aliases_resolve_the_same_fresh_codex_session() {
        let (_g, d) = tmp("cx-parity-");
        let actual = pjoin(&d, "actual");
        let alias = pjoin(&d, "alias");
        fs::create_dir(&actual).unwrap();
        std::os::unix::fs::symlink(&actual, &alias).unwrap();
        assert!(same_codex_cwd(Some(&actual), &alias));
        let rows = vec![ProcRow { pid: 10, ppid: 1, command: "codex hello".into(), cwd: Some(actual.clone()), started_at: Some(1000) }];
        let s = CodexSession { id: A.into(), cwd: alias, started_at: 1100, file: "x".into(), forked_from_id: None };
        assert_eq!(id_of(&match_codex_tabs(&[tab("t", 10)], &rows, &[s]), "t").as_deref(), Some(A));
    }
}
