//! Port of `src/commands/manifest.ts`: snapshot the fleet as a validated restore manifest.
//!
//! `gather_manifest`, `report_manifest` and `manifest_json` are shared with `restart` and `restart-tabby`.
//! The TS had no `manifest.test.ts`; the tests at the end cover the pure output helpers.

use std::collections::{HashMap, HashSet};
use std::io::Write;
use std::path::Path;

use crate::cli::{Arg, Command, Ctx};
use crate::core::adapter::{require_adapter, TerminalAdapter};
use crate::core::claude_procs::{ancestors_of, live_session_pids, own_claude_proc, read_process_table, ProcRow};
use crate::core::codex::Engine;
use crate::core::codex_sessions::{codex_live_session_pids, read_codex_sessions};
use crate::core::config::home_dir;
use crate::core::config_dirs::{resolve_path, ConfigDirScope};
use crate::core::dead_tabs::{adopt_dead_tabs, DeadFate, DeadTab};
use crate::core::fleet_manifest::{build_manifest, repo_root_of_worktree, without_invalid, ManifestEntry, ManifestOptions, ManifestResult, Severity};
use crate::core::session::{path_to_project_slug, NamedSessionSearch};
use crate::core::session_rows::{collect_session_rows, SessionRow};
use crate::core::tab_gone::gone_tabs;
use crate::core::transcript::locate_transcript_file;
use crate::log;

pub struct GatheredManifest {
    pub result: ManifestResult,
    /// The process table it was built against, or `None` where there is no `ps`.
    pub proc_rows: Option<Vec<ProcRow>>,
    /// Every tab row the manifest was built from, caller included.
    pub rows: Vec<SessionRow>,
    /// The dead tabs among them and what becomes of each. Empty without `adopt_dead`.
    pub dead: Vec<DeadTab>,
}

#[derive(Debug, Clone, Default)]
pub struct GatherOpts {
    pub include_self: bool,
    pub repoint_missing_dirs: Option<String>,
    /// Give a dead tab the newest conversation of its name, or leave it out, instead of an error (see `dead_tabs`).
    /// For a restart, which closes or rebuilds the tab anyway.
    pub adopt_dead: bool,
}

fn located_file(id: &str) -> Option<String> {
    locate_transcript_file(id, &ConfigDirScope::All).ok().flatten().map(|l| l.file)
}

/// Read the live fleet and build a validated manifest from it.
pub fn gather_manifest(adapter: &dyn TerminalAdapter, opts: &GatherOpts) -> anyhow::Result<GatheredManifest> {
    let proc_rows = read_process_table();
    let workspaces = collect_session_rows(adapter, proc_rows.as_deref())?;
    let rows: Vec<SessionRow> = workspaces.into_iter().flat_map(|w| w.sessions).collect();
    let codex_ids: HashSet<String> = read_codex_sessions(None).into_iter().map(|s| s.id).collect();
    let ancestors = ancestors_of(std::process::id(), proc_rows.as_deref().unwrap_or(&[]), 64);
    let own_codex = rows.iter().find(|r| r.codex_pid.is_some_and(|p| p != 0 && ancestors.contains(&p)));

    let self_session_id = std::env::var("CLAUDE_CODE_SESSION_ID")
        .ok()
        .filter(|s| !s.is_empty())
        .or_else(|| own_codex.and_then(|r| r.session_id.clone()).filter(|s| !s.is_empty()));
    let live: HashMap<String, Vec<u32>> = match &proc_rows {
        Some(p) => {
            let mut m = live_session_pids(p);
            m.extend(codex_live_session_pids(p));
            m
        }
        None => HashMap::new(),
    };

    let dir_exists = |p: &str| Path::new(p).exists();
    let transcript_exists = |id: &str, engine: Option<Engine>| {
        if engine == Some(Engine::Codex) {
            codex_ids.contains(id)
        } else {
            located_file(id).is_some()
        }
    };
    let transcript_in_dir = |id: &str, dir: &str| match located_file(id) {
        Some(file) => {
            let parent = Path::new(&file).parent().and_then(|p| p.file_name()).map(|s| s.to_string_lossy().to_string());
            parent.as_deref() == Some(path_to_project_slug(dir).as_str())
        }
        None => false,
    };

    let mut dead = Vec::new();
    let mut to_save = rows.clone();
    if opts.adopt_dead && rows.iter().any(|r| r.session_id.is_none()) {
        let gone = gone_tabs(adapter, &adapter.get_all_data()?, proc_rows.as_deref()).gone;
        if !gone.is_empty() {
            // Made on the first dead tab that needs it: it lists every transcript on the computer.
            let mut search: Option<NamedSessionSearch> = None;
            let mut find = |name: &str| {
                if search.is_none() {
                    search = NamedSessionSearch::new(&ConfigDirScope::All).ok();
                }
                search.as_mut()?.find(name)
            };
            let dir_ok = |d: &str| dir_exists(d) || repo_root_of_worktree(d).is_some_and(|repo| dir_exists(&repo));
            (to_save, dead) = adopt_dead_tabs(to_save, &gone, &live, &mut find, &dir_ok);
        }
    }

    let result = build_manifest(
        &to_save,
        &ManifestOptions {
            self_session_id,
            self_codex_pid: own_codex.and_then(|r| r.codex_pid),
            self_claude_pid: proc_rows.as_deref().and_then(|p| own_claude_proc(p, std::process::id())).map(|c| c.pid),
            include_self: opts.include_self,
            repoint_missing_dirs: opts.repoint_missing_dirs.clone(),
            dir_exists: &dir_exists,
            transcript_exists: &transcript_exists,
            transcript_in_dir: Some(&transcript_in_dir),
            live_session_pids: live,
        },
    );
    Ok(GatheredManifest { result, proc_rows, rows, dead })
}

/// Say what becomes of each dead tab.
pub fn report_dead(dead: &[DeadTab]) {
    for d in dead {
        match d.fate {
            DeadFate::Rebuilt { .. } => log::info(d.describe()),
            _ => log::warn(d.describe()),
        }
    }
}

/// Print excluded rows and every problem, errors last so they're what stays on screen. `log::info` writes to stdout,
/// which would corrupt a manifest being piped from stdout — so the informational lines can be sent to stderr.
pub fn report_manifest(result: &ManifestResult, stdout_is_data: bool) {
    let info = |m: String| {
        if stdout_is_data {
            eprintln!("ℹ {m}");
        } else {
            log::info(m);
        }
    };
    for x in &result.excluded {
        info(format!("Excluded {}: {}", x.name, x.reason));
    }
    for p in result.problems.iter().filter(|q| q.severity == Severity::Warning) {
        log::warn(format!("{}: {}", p.name, p.message));
    }
    for p in result.problems.iter().filter(|q| q.severity == Severity::Error) {
        log::error(format!("{}: {}", p.name, p.message));
    }
}

/// JS `new Date().toISOString()`.
pub fn iso_now() -> String {
    chrono::Utc::now().format("%Y-%m-%dT%H:%M:%S%.3fZ").to_string()
}

/// The manifest file: `{ generated_at, sessions }`, two-space indented, newline-terminated.
pub fn manifest_json(entries: &[ManifestEntry]) -> String {
    manifest_json_at(entries, &iso_now())
}

fn manifest_json_at(entries: &[ManifestEntry], generated_at: &str) -> String {
    let v = serde_json::json!({ "generated_at": generated_at, "sessions": entries });
    serde_json::to_string_pretty(&v).unwrap_or_default() + "\n"
}

pub const COMMAND: Command = Command {
    name: "manifest",
    description: "Snapshot the fleet as a validated restore manifest: keyed on session id, the calling session excluded, every dir and transcript checked.",
    args: &[
        Arg::string("output", "Write the manifest here instead of stdout").short('o'),
        Arg::string(
            "repoint-missing-dirs",
            "Point entries whose directory no longer exists at this directory, instead of failing",
        ),
        Arg::boolean(
            "include-self",
            "Keep the calling session in. Only for a manifest that will not drive a restart of this session.",
        ),
        Arg::boolean("drop-invalid", "Leave out entries with errors and emit the rest, instead of failing"),
    ],
    run,
};

/// `rawRepoint.replace(/^~/, homedir())`, then `path.resolve`.
fn repoint_path(raw: &str) -> String {
    let expanded = match raw.strip_prefix('~') {
        Some(rest) => format!("{}{rest}", home_dir().to_string_lossy()),
        None => raw.to_string(),
    };
    resolve_path(&expanded)
}

fn run(ctx: &Ctx) -> anyhow::Result<()> {
    let output = ctx.str("output").filter(|s| !s.is_empty()).map(str::to_string);
    let repoint = ctx.str("repoint-missing-dirs").filter(|s| !s.is_empty()).map(repoint_path);
    if let Some(r) = &repoint {
        if !Path::new(r).exists() {
            log::fail(format!("--repoint-missing-dirs {r} does not exist either"));
        }
    }

    let adapter = require_adapter();
    let gathered = gather_manifest(
        adapter.as_ref(),
        &GatherOpts { include_self: ctx.flag("include-self"), repoint_missing_dirs: repoint, adopt_dead: false },
    );
    adapter.close_socket();
    let GatheredManifest { result, proc_rows, .. } = gathered?;

    if proc_rows.is_none() {
        log::warn("No process table — ids come from transcripts only, and the calling session is excluded by session id alone.");
    }
    let has_session_env = std::env::var("CLAUDE_CODE_SESSION_ID").is_ok_and(|s| !s.is_empty());
    if !has_session_env && result.excluded.is_empty() && !ctx.flag("include-self") {
        log::warn("CLAUDE_CODE_SESSION_ID is not set — not running inside Claude Code, so there is no calling session to exclude.");
    }

    report_manifest(&result, output.is_none());
    let errors = result.problems.iter().filter(|p| p.severity == Severity::Error).count();
    if errors > 0 && !ctx.flag("drop-invalid") {
        log::fail(format!(
            "{errors} problem(s) — no manifest written. Fix them, or pass --drop-invalid to leave those entries out."
        ));
    }

    let entries = if ctx.flag("drop-invalid") { without_invalid(&result) } else { result.entries.clone() };
    // An empty fleet is a legitimate answer, but it is also what a bad read used to look like (0 entries, ✔). Say it
    // in words, on stderr, so nobody mistakes it for a capture and closes their tabs on the strength of it.
    if entries.is_empty() {
        log::warn("No sessions to capture: no other terminal tab is running a Claude session. The manifest will be empty.");
    }
    let json = manifest_json(&entries);
    match output {
        Some(path) => {
            std::fs::write(&path, &json)?;
            let n = entries.len();
            log::success(format!("{n} entr{} → {path}", if n == 1 { "y" } else { "ies" }));
        }
        None => {
            let mut o = std::io::stdout().lock();
            o.write_all(json.as_bytes())?;
            o.flush()?;
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn manifest_json_is_two_space_indented_and_newline_terminated() {
        let entries = vec![ManifestEntry {
            name: "api".into(),
            dir: "/w/api".into(),
            session_id: Some("s-1".into()),
            ..Default::default()
        }];
        let out = manifest_json_at(&entries, "2026-12-14T10:00:00.000Z");
        assert_eq!(
            out,
            "{\n  \"generated_at\": \"2026-12-14T10:00:00.000Z\",\n  \"sessions\": [\n    {\n      \"name\": \"api\",\n      \"dir\": \"/w/api\",\n      \"session_id\": \"s-1\"\n    }\n  ]\n}\n"
        );
        assert_eq!(manifest_json_at(&[], "t"), "{\n  \"generated_at\": \"t\",\n  \"sessions\": []\n}\n");
    }

    #[test]
    fn iso_now_looks_like_js_to_iso_string() {
        let s = iso_now();
        assert_eq!(s.len(), 24);
        assert!(s.ends_with('Z') && &s[10..11] == "T" && &s[19..20] == ".");
    }

    #[test]
    fn repoint_expands_a_leading_tilde_and_resolves() {
        let home = home_dir().to_string_lossy().to_string();
        assert_eq!(repoint_path("~/x/../y"), resolve_path(&format!("{home}/y")));
        assert_eq!(repoint_path("/a/./b"), resolve_path("/a/b"));
    }

    #[test]
    fn args_match_the_gunshi_define() {
        let names: Vec<&str> = COMMAND.args.iter().map(|a| a.name).collect();
        assert_eq!(names, ["output", "repoint-missing-dirs", "include-self", "drop-invalid"]);
        assert_eq!(COMMAND.args[0].short, Some('o'));
    }
}
