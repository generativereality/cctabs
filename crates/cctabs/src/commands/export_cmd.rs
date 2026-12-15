//! Port of `src/commands/export-cmd.ts`: `cctabs export` — tabs and their Claude or Codex sessions into a tarball
//! that `cctabs import` reads on another machine.
//!
//! The TS shelled out to `tar -czf <out> -C <stage> .`; this writes the same archive with the `tar` and `flate2`
//! crates, so it needs no `tar` on PATH (Windows included). The layout is the one bsdtar/GNU tar write for that
//! command: every entry named from `./` (`./`, `./meta.json`, `./tabs/`, `./tabs/<name>/session.jsonl`, …), directories
//! with a trailing `/`, ustar headers, and a pax `path` record for a name too long for ustar. An archive from the old
//! cctabs imports in this one and one from this imports in the old one (`tar -xzf`). macOS's tar also wrote `._*`
//! AppleDouble entries for files with extended attributes; those are not written (they only carried xattrs), and
//! import ignores them as the TS import did.
//!
//! No `export-cmd.test.ts` existed; the tests here cover the pure parts and the archive.

use std::fs;
use std::io::{self, Write};
use std::path::Path;

use serde::Serialize;

use crate::cli::{Arg, Command, Ctx, VERSION};
use crate::core::adapter::require_adapter;
use crate::core::claude_procs::read_process_table;
use crate::core::codex::Engine;
use crate::core::codex_history::export_codex_history;
use crate::core::codex_sessions::read_codex_sessions;
use crate::core::config_dirs::{default_config_root, ClaudeConfigDir, ConfigDirScope};
use crate::core::orca::make_temp_dir;
use crate::core::session::{find_session_file_by_id, find_sessions_by_name, path_to_project_slug};
use crate::core::session_copy::{copy_dir_recursive, sidecar_dir_for};
use crate::core::tab_agent::tab_agent_with;
use crate::log;

/// The sidecar's staged name inside a tab dir. Read back by `cctabs import`.
pub const STAGED_SIDECAR: &str = "sidecar";

/// One tab in `meta.json` and in its `manifest.json`. Field order and names are the TS object's.
#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ExportedTab {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub engine: Option<String>,
    pub name: String,
    pub cwd: String,
    pub session_id: String,
    pub claude_project_slug: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub workspace: Option<String>,
    /// Backend preset owning the Claude config dir this session was found in. Absent for the default profile.
    /// `cctabs import` uses it to put the session back under the same account when a preset of that name exists
    /// locally — without it, a second-account session imports into the default profile and `--resume` silently opens
    /// a fresh conversation instead.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub backend: Option<String>,
    /// Number of sidecar files bundled (subagent transcripts, tool results).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub sidecar_files: Option<usize>,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
struct ExportMeta {
    cctabs_export_version: u32,
    cctabs_version: String,
    exported_at: String,
    source_machine: String,
    tabs: Vec<ExportedTab>,
}

pub const COMMAND: Command = Command {
    name: "export",
    description: "Export tabs + their Claude or Codex sessions to a tarball you can move to another machine (then `cctabs import`).",
    args: &[
        Arg::boolean("all", "Export every tab in the workspace (use --workspace to pick one; default is the current workspace).").short('a'),
        Arg::string("workspace", "Workspace to export from when using --all (defaults to current).").short('w'),
        Arg::string("out", "Output path for the tarball. Default: ./cctabs-export-<name>-<timestamp>.tar.gz").short('o'),
    ],
    run,
};

/// Replace anything that isn't safe in a filesystem dir name.
pub fn safe_dir_name(name: &str) -> String {
    static RE: std::sync::OnceLock<regex::Regex> = std::sync::OnceLock::new();
    let re = RE.get_or_init(|| regex::Regex::new(r"[^A-Za-z0-9._-]+").unwrap());
    let replaced = re.replace_all(name, "_");
    // `.slice(0, 80)`: everything left is ASCII but `_`, so chars are UTF-16 units.
    let s: String = replaced.chars().take(80).collect();
    if s.is_empty() {
        "tab".to_string()
    } else {
        s
    }
}

/// `YYYYMMDD-HHMMSS` in local time.
fn timestamp_slug() -> String {
    chrono::Local::now().format("%Y%m%d-%H%M%S").to_string()
}

/// `os.hostname()`.
pub fn hostname() -> String {
    #[cfg(unix)]
    {
        let mut buf = [0u8; 256];
        // SAFETY: buf is writable for its length; gethostname NUL-terminates within it on success.
        let rc = unsafe { libc::gethostname(buf.as_mut_ptr() as *mut libc::c_char, buf.len()) };
        if rc == 0 {
            let end = buf.iter().position(|b| *b == 0).unwrap_or(buf.len());
            return String::from_utf8_lossy(&buf[..end]).into_owned();
        }
        String::new()
    }
    #[cfg(not(unix))]
    {
        std::env::var("COMPUTERNAME").unwrap_or_default()
    }
}

/// `JSON.stringify(v, null, 2)`.
fn json_pretty<T: Serialize>(v: &T) -> String {
    serde_json::to_string_pretty(v).unwrap_or_default()
}

fn is_dir(p: &Path) -> bool {
    fs::metadata(p).map(|m| m.is_dir()).unwrap_or(false)
}

fn pjoin(a: &str, b: &str) -> String {
    Path::new(a).join(b).to_string_lossy().to_string()
}

/// One pax extended-header record: `"<len> <key>=<value>\n"`, where `<len>` counts the whole record.
fn pax_record(key: &str, value: &[u8]) -> Vec<u8> {
    let body_len = 1 + key.len() + 1 + value.len() + 1;
    let mut n = body_len + 1;
    while n.to_string().len() + body_len != n {
        n = n.to_string().len() + body_len;
    }
    let mut out = format!("{n} {key}=").into_bytes();
    out.extend_from_slice(value);
    out.push(b'\n');
    out
}

/// Put `name` into a ustar header's name (and prefix) fields as-is — `./` kept, which `Header::set_path` would strip.
/// False when it does not fit ustar, so the caller adds a pax `path` record.
fn set_ustar_name(h: &mut tar::Header, name: &[u8]) -> bool {
    let u = h.as_ustar_mut().expect("ustar header");
    let put = |slot: &mut [u8], b: &[u8]| {
        slot.iter_mut().for_each(|x| *x = 0);
        slot[..b.len()].copy_from_slice(b);
    };
    if name.len() <= 100 {
        put(&mut u.name, name);
        put(&mut u.prefix, b"");
        return true;
    }
    // Split at a `/` so the prefix fits 155 bytes and the rest 100.
    for (i, b) in name.iter().enumerate() {
        if *b == b'/' && i <= 155 && name.len() - i - 1 <= 100 && name.len() - i - 1 > 0 {
            put(&mut u.prefix, &name[..i]);
            put(&mut u.name, &name[i + 1..]);
            return true;
        }
    }
    // Doesn't fit: the pax record carries the name; leave the tail here for readers that ignore pax.
    let tail = &name[name.len() - 100..];
    put(&mut u.name, tail);
    put(&mut u.prefix, b"");
    false
}

fn append_entry<W: Write>(b: &mut tar::Builder<W>, name: &str, path: &Path) -> io::Result<()> {
    let meta = fs::metadata(path)?;
    let mut h = tar::Header::new_ustar();
    h.set_metadata(&meta);
    if !set_ustar_name(&mut h, name.as_bytes()) {
        let record = pax_record("path", name.as_bytes());
        let mut x = tar::Header::new_ustar();
        let base = name.trim_end_matches('/').rsplit('/').next().unwrap_or("x");
        let pax_name = format!("./PaxHeaders/{base}");
        set_ustar_name(&mut x, &pax_name.as_bytes()[..pax_name.len().min(100)]);
        x.set_entry_type(tar::EntryType::XHeader);
        x.set_mode(0o644);
        x.set_mtime(h.mtime().unwrap_or(0));
        x.set_size(record.len() as u64);
        x.set_cksum();
        b.append(&x, record.as_slice())?;
    }
    h.set_cksum();
    if meta.is_dir() {
        b.append(&h, io::empty())
    } else {
        b.append(&h, fs::File::open(path)?)
    }
}

fn append_tree<W: Write>(b: &mut tar::Builder<W>, prefix: &str, dir: &Path) -> io::Result<()> {
    let mut names: Vec<String> =
        fs::read_dir(dir)?.filter_map(|e| e.ok()).map(|e| e.file_name().to_string_lossy().to_string()).collect();
    names.sort();
    for n in names {
        let p = dir.join(&n);
        if is_dir(&p) {
            let name = format!("{prefix}{n}/");
            append_entry(b, &name, &p)?;
            append_tree(b, &name, &p)?;
        } else {
            append_entry(b, &format!("{prefix}{n}"), &p)?;
        }
    }
    Ok(())
}

/// `tar -czf <out> -C <stage> .`: the whole staged tree, every entry named from `./`.
pub fn write_tarball(stage: &Path, out: &Path) -> io::Result<()> {
    let file = fs::File::create(out)?;
    let gz = flate2::write::GzEncoder::new(file, flate2::Compression::default());
    let mut b = tar::Builder::new(gz);
    append_entry(&mut b, "./", stage)?;
    append_tree(&mut b, "./", stage)?;
    let gz = b.into_inner()?;
    gz.finish()?.flush()
}

fn run(ctx: &Ctx) -> anyhow::Result<()> {
    let tab_query = ctx.pos(1).map(str::to_string);
    let export_all = ctx.flag("all");
    let workspace_query = ctx.str("workspace");
    let out_path = ctx.str("out");

    if tab_query.as_deref().unwrap_or("").is_empty() && !export_all {
        log::fail("Provide a tab name, or pass --all to export every tab in the workspace.");
    }
    let tab_query = tab_query.filter(|q| !q.is_empty());
    if tab_query.is_some() && export_all {
        log::fail("Pass either a tab name OR --all, not both.");
    }

    let adapter = require_adapter();
    let data = adapter.get_all_data()?;
    let current_ws = adapter.current_workspace_id()?;

    // Pick the workspace
    let ws_data = if let Some(q) = workspace_query {
        let matches = adapter.resolve_workspace(&data.workspaces, q);
        if matches.is_empty() {
            log::fail(format!("Workspace not found: {q}"));
        }
        if matches.len() > 1 {
            log::fail(format!("Workspace query is ambiguous: {q}"));
        }
        Some(matches[0].data.clone())
    } else {
        data.workspaces.iter().find(|w| w.workspacedata.oid == current_ws).map(|w| w.workspacedata.clone())
    };
    let Some(ws_data) = ws_data else { log::fail("Could not determine workspace.") };
    let ws_name = ws_data.name.clone();
    let ws_tab_ids: Vec<String> = ws_data.tabids.iter().filter(|t| data.tabs_by_id.contains_key(*t)).cloned().collect();

    // Build the list of tabs to export
    let target_tab_ids: Vec<String> = if export_all {
        ws_tab_ids.clone()
    } else {
        let q = tab_query.as_deref().unwrap_or("");
        let matched: Vec<String> = adapter
            .resolve_tab(q, &data.tab_order, &data.tab_names, false)?
            .into_iter()
            .filter(|tid| ws_tab_ids.contains(tid))
            .collect();
        if matched.is_empty() {
            log::fail(format!("No tab in workspace \"{ws_name}\" matches: {q}"));
        }
        if matched.len() > 1 {
            log::fail(format!("Tab query is ambiguous: {q} (matches {} tabs)", matched.len()));
        }
        matched
    };

    // Stage in a temp dir, then tar it up.
    let stage_root = make_temp_dir("cctabs-export-")?;
    let stage = stage_root.to_string_lossy().to_string();
    let tabs_root = pjoin(&stage, "tabs");
    fs::create_dir_all(&tabs_root)?;

    let mut exported: Vec<ExportedTab> = Vec::new();
    let mut skipped: Vec<(String, String)> = Vec::new();

    let proc_rows = read_process_table();
    let codex_sessions = read_codex_sessions(None);
    for tab_id in &target_tab_ids {
        let tab_name = data.tab_names.get(tab_id).cloned().unwrap_or_else(|| tab_id.chars().take(8).collect());
        let Some(term_block) = data.tabs_by_id.get(tab_id).and_then(|bs| bs.iter().find(|b| b.view == "term")) else {
            skipped.push((tab_name, "no terminal block".into()));
            continue;
        };
        let Some(cwd) = term_block.meta_get("cmd:cwd").filter(|c| !c.is_empty()).map(str::to_string) else {
            skipped.push((tab_name, "no cwd recorded".into()));
            continue;
        };

        let agent = tab_agent_with(adapter.as_ref(), &data, tab_id, proc_rows.as_deref(), &codex_sessions)?;
        let Some(engine) = agent.engine else {
            skipped.push((tab_name, "engine unresolved; no transcript selected by name".into()));
            continue;
        };
        if engine == Engine::Codex {
            let Some(id) = agent.id.clone().filter(|i| !i.is_empty()) else {
                skipped.push((tab_name, "Codex identity unresolved; no Claude fallback".into()));
                continue;
            };
            if exported.iter().any(|e| e.engine.as_deref() == Some("codex") && e.session_id == id) {
                skipped.push((tab_name, "duplicate Codex session already bundled".into()));
                continue;
            }
            let result = (|| -> anyhow::Result<ExportedTab> {
                let tab_dir = pjoin(&tabs_root, &id);
                let history_dir = pjoin(&tab_dir, "codex");
                fs::create_dir_all(&history_dir)?;
                export_codex_history(&id, &history_dir, &codex_sessions)?;
                let manifest = ExportedTab {
                    engine: Some("codex".into()),
                    name: tab_name.clone(),
                    cwd: agent.cwd.clone(),
                    session_id: id.clone(),
                    claude_project_slug: String::new(),
                    workspace: Some(ws_name.clone()),
                    backend: None,
                    sidecar_files: None,
                };
                fs::write(pjoin(&tab_dir, "manifest.json"), json_pretty(&manifest))?;
                Ok(manifest)
            })();
            match result {
                Ok(m) => exported.push(m),
                Err(e) => skipped.push((tab_name, e.to_string())),
            }
            continue;
        }

        // Resolve session id by tab name. First try the tab's recorded cwd; if the session lives in a worktree
        // (`<cwd>/.claude/worktrees/<name>/`) the Claude project slug is different, so fall back to scanning
        // worktrees.
        let mut session_id: Option<String> = None;
        let mut effective_cwd = cwd.clone();
        // Which Claude config dir the session lives in. A session belonging to a second account is NOT under
        // ~/.claude, and assuming it was is how export came to skip those tabs entirely.
        let mut source_config_root = default_config_root();
        let mut source_backend: Option<String> = None;
        if let Ok(matches) = find_sessions_by_name(&cwd, &tab_name, &ConfigDirScope::All) {
            if let Some(m) = matches.first() {
                session_id = Some(m.id.clone());
                source_config_root = m.origin.config_dir.clone().unwrap_or_else(default_config_root);
                source_backend = m.origin.backend.clone();
            }
        }
        if session_id.is_none() {
            let worktrees_dir = Path::new(&cwd).join(".claude").join("worktrees");
            if worktrees_dir.exists() {
                if let Ok(entries) = fs::read_dir(&worktrees_dir) {
                    struct Candidate {
                        id: String,
                        mtime: f64,
                        path: String,
                        config_dir: Option<String>,
                        backend: Option<String>,
                    }
                    let mut candidates: Vec<Candidate> = Vec::new();
                    for entry in entries.filter_map(|e| e.ok()) {
                        let wt_path = entry.path();
                        if !is_dir(&wt_path) {
                            continue;
                        }
                        let wt = wt_path.to_string_lossy().to_string();
                        if let Ok(matches) = find_sessions_by_name(&wt, &tab_name, &ConfigDirScope::All) {
                            if let Some(m) = matches.first() {
                                candidates.push(Candidate {
                                    id: m.id.clone(),
                                    mtime: m.mtime,
                                    path: wt,
                                    config_dir: m.origin.config_dir.clone(),
                                    backend: m.origin.backend.clone(),
                                });
                            }
                        }
                    }
                    candidates.sort_by(|a, b| b.mtime.partial_cmp(&a.mtime).unwrap_or(std::cmp::Ordering::Equal));
                    if let Some(c) = candidates.into_iter().next() {
                        session_id = Some(c.id);
                        effective_cwd = c.path;
                        source_config_root = c.config_dir.unwrap_or_else(default_config_root);
                        source_backend = c.backend;
                    }
                }
            }
        }
        let Some(session_id) = session_id else {
            skipped.push((tab_name, "no Claude session found for this tab name + cwd".into()));
            continue;
        };

        let slug = path_to_project_slug(&effective_cwd);
        let projects_root = pjoin(&source_config_root, "projects");
        let scope = ConfigDirScope::Dirs(vec![ClaudeConfigDir {
            root: source_config_root.clone(),
            projects_root: projects_root.clone(),
            backend: None,
        }]);
        let Some(jsonl_path) = find_session_file_by_id(&session_id, &[effective_cwd.as_str(), cwd.as_str()], &scope) else {
            skipped.push((tab_name, format!("session file missing under {projects_root}/{slug}/")));
            continue;
        };

        let tab_dir = pjoin(&tabs_root, &safe_dir_name(&tab_name));
        fs::create_dir_all(&tab_dir)?;
        fs::copy(&jsonl_path, pjoin(&tab_dir, "session.jsonl"))?;

        // The sidecar holds this session's subagent transcripts and tool results — one real session had 357 files in
        // it. Bundling only the .jsonl produces an import that resumes and has forgotten every subagent.
        let mut sidecar_files = 0;
        let sidecar = sidecar_dir_for(&jsonl_path);
        if is_dir(Path::new(&sidecar)) {
            sidecar_files = copy_dir_recursive(&sidecar, &pjoin(&tab_dir, STAGED_SIDECAR))?;
        }

        let manifest = ExportedTab {
            engine: None,
            name: tab_name,
            cwd: effective_cwd,
            session_id,
            claude_project_slug: slug,
            workspace: Some(ws_name.clone()),
            backend: source_backend.filter(|b| !b.is_empty()),
            sidecar_files: Some(sidecar_files).filter(|n| *n > 0),
        };
        fs::write(pjoin(&tab_dir, "manifest.json"), json_pretty(&manifest) + "\n")?;
        exported.push(manifest);
    }

    if exported.is_empty() {
        let _ = fs::remove_dir_all(&stage_root);
        log::error("Nothing to export. Skipped tabs:");
        for (name, reason) in &skipped {
            log::log(format!("  {name}: {reason}"));
        }
        std::process::exit(1);
    }

    let meta = ExportMeta {
        cctabs_export_version: if exported.iter().any(|e| e.engine.as_deref() == Some("codex")) { 2 } else { 1 },
        cctabs_version: VERSION.to_string(),
        exported_at: chrono::Utc::now().format("%Y-%m-%dT%H:%M:%S%.3fZ").to_string(),
        source_machine: hostname(),
        tabs: exported,
    };
    fs::write(pjoin(&stage, "meta.json"), json_pretty(&meta) + "\n")?;
    let exported = meta.tabs;

    let default_name = if export_all {
        format!("cctabs-export-{}-{}.tar.gz", safe_dir_name(&ws_name), timestamp_slug())
    } else {
        format!("cctabs-export-{}-{}.tar.gz", safe_dir_name(&exported[0].name), timestamp_slug())
    };
    let resolved_out = match out_path {
        Some(o) => o.to_string(),
        None => std::env::current_dir()?.join(&default_name).to_string_lossy().to_string(),
    };

    if let Err(err) = write_tarball(&stage_root, Path::new(&resolved_out)) {
        let _ = fs::remove_dir_all(&stage_root);
        log::fail(format!("tar failed: {err}"));
    }

    let _ = fs::remove_dir_all(&stage_root);

    log::success(format!("Exported {} tab{} → {resolved_out}", exported.len(), if exported.len() == 1 { "" } else { "s" }));
    for t in &exported {
        let extras: Vec<String> = [
            t.sidecar_files.map(|n| format!("+{n} sidecar files")),
            t.backend.as_ref().map(|b| format!("backend: {b}")),
        ]
        .into_iter()
        .flatten()
        .collect();
        let extras = extras.join(", ");
        let short: String = t.session_id.chars().take(8).collect();
        log::log(format!(
            "  ✓ {}  ({short}…)  {}{}",
            t.name,
            t.cwd,
            if extras.is_empty() { String::new() } else { format!("  [{extras}]") }
        ));
    }
    if !skipped.is_empty() {
        log::warn(format!("Skipped {}:", skipped.len()));
        for (name, reason) in &skipped {
            log::log(format!("  - {name}: {reason}"));
        }
    }
    log::log("");
    log::log(format!("Import on another machine with:  cctabs import {default_name}"));
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Read;

    #[test]
    fn safe_dir_name_replaces_runs_and_caps_length() {
        assert_eq!(safe_dir_name("my tab/with: stuff"), "my_tab_with_stuff");
        assert_eq!(safe_dir_name("ok-name_1.2"), "ok-name_1.2");
        assert_eq!(safe_dir_name(""), "tab");
        assert_eq!(safe_dir_name("åäö"), "_");
        assert_eq!(safe_dir_name(&"a".repeat(100)).len(), 80);
    }

    #[test]
    fn pax_record_counts_its_own_length() {
        let r = pax_record("path", b"abc");
        assert_eq!(r, b"12 path=abc\n");
        let long = "x".repeat(200);
        let r = pax_record("path", long.as_bytes());
        let n: usize = String::from_utf8_lossy(&r).split(' ').next().unwrap().parse().unwrap();
        assert_eq!(n, r.len());
    }

    #[test]
    fn manifest_json_matches_the_ts_shape() {
        let m = ExportedTab {
            engine: None,
            name: "t".into(),
            cwd: "/x".into(),
            session_id: "s".into(),
            claude_project_slug: "-x".into(),
            workspace: Some("ws".into()),
            backend: None,
            sidecar_files: Some(3),
        };
        assert_eq!(
            json_pretty(&m),
            "{\n  \"name\": \"t\",\n  \"cwd\": \"/x\",\n  \"sessionId\": \"s\",\n  \"claudeProjectSlug\": \"-x\",\n  \"workspace\": \"ws\",\n  \"sidecarFiles\": 3\n}"
        );
    }

    /// The archive lists every entry from `./`, as `tar -czf out -C stage .` did.
    #[test]
    fn tarball_names_entries_from_dot_slash() {
        let tmp = tempfile::tempdir().unwrap();
        let stage = tmp.path().join("stage");
        let deep = "d".repeat(90);
        fs::create_dir_all(stage.join("tabs/foo/sidecar").join(&deep).join(&deep)).unwrap();
        fs::write(stage.join("meta.json"), "{}\n").unwrap();
        fs::write(stage.join("tabs/foo/session.jsonl"), "x\n").unwrap();
        fs::write(stage.join("tabs/foo/sidecar").join(&deep).join(&deep).join("a.json"), "y").unwrap();
        let out = tmp.path().join("out.tar.gz");
        write_tarball(&stage, &out).unwrap();

        let mut ar = tar::Archive::new(flate2::read::GzDecoder::new(fs::File::open(&out).unwrap()));
        let mut names = Vec::new();
        for e in ar.entries().unwrap() {
            let mut e = e.unwrap();
            let name = String::from_utf8_lossy(&e.path_bytes()).to_string();
            if name == "./meta.json" {
                let mut s = String::new();
                e.read_to_string(&mut s).unwrap();
                assert_eq!(s, "{}\n");
            }
            names.push(name);
        }
        assert_eq!(names[0], "./");
        assert!(names.contains(&"./meta.json".to_string()));
        assert!(names.contains(&"./tabs/".to_string()));
        assert!(names.contains(&"./tabs/foo/session.jsonl".to_string()));
        assert!(names.contains(&format!("./tabs/foo/sidecar/{deep}/{deep}/a.json")));
    }
}
