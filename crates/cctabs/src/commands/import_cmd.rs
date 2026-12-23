//! Port of `src/commands/import-cmd.ts`: `cctabs import <archive>` — tabs and sessions from a `cctabs export`
//! tarball, each opened as a new tab.
//!
//! The TS shelled out to `tar -xzf <archive> -C <stage>`; this extracts with the `tar` and `flate2` crates, so it needs
//! no `tar` on PATH. It reads archives the old cctabs wrote with the system tar (bsdtar on macOS and Windows, GNU tar
//! on Linux: ustar, pax and GNU long names, `./`-prefixed entries, macOS `._*` AppleDouble files — those extract as
//! plain files and are skipped, as the TS import skipped them). Extraction refuses entries that would land outside the
//! scratch dir.
//!
//! No `import-cmd.test.ts` existed; the tests here cover the archive and the pure parts.

use std::fs;
use std::path::Path;

use serde::Deserialize;

use crate::cli::{Arg, Command, Ctx};
use crate::core::backends::{launch_env_for, resolve_backend};
use crate::core::claude_procs::{read_process_table, rows_or_unknown};
use crate::core::codex_history::{codex_history_files, import_codex_history};
use crate::core::codex_sessions::{codex_live_session_pids, read_codex_sessions};
use crate::core::codex_state::{remember_codex, CodexIdentity};
use crate::core::config::{home_dir, load_config};
use crate::core::config_dirs::{default_config_root, resolve_path};
use crate::core::open_codex::{open_codex_session, OpenCodexOptions};
use crate::core::open_session::{open_session, OpenSessionOptions};
use crate::core::orca::make_temp_dir;
use crate::core::session::path_to_project_slug;
use crate::core::session_copy::{copy_dir_recursive, sidecar_dir_for};
use crate::core::shell::shell_quote_arg;
use crate::log;

/// Must match the export's staged sidecar directory name.
const STAGED_SIDECAR: &str = crate::commands::export_cmd::STAGED_SIDECAR;

#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase")]
struct ExportedTab {
    #[serde(default)]
    engine: Option<String>,
    name: String,
    cwd: String,
    session_id: String,
    #[serde(default)]
    #[allow(dead_code)]
    claude_project_slug: Option<String>,
    #[serde(default)]
    #[allow(dead_code)]
    workspace: Option<String>,
    /// Preset owning the profile this session came from, when not the default.
    #[serde(default)]
    backend: Option<String>,
    #[serde(default)]
    #[allow(dead_code)]
    sidecar_files: Option<u64>,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase")]
struct ExportMeta {
    #[serde(default)]
    cctabs_export_version: serde_json::Value,
    #[serde(default)]
    cctabs_version: Option<String>,
    #[serde(default)]
    exported_at: Option<String>,
    #[serde(default)]
    source_machine: Option<String>,
    tabs: Vec<ExportedTab>,
}

pub const COMMAND: Command = Command {
    name: "import",
    description: "Import tabs + sessions from a cctabs-export tarball (produced by `cctabs export`) and open each one as a new tab.",
    args: &[
        Arg::string("cwd", "Target working directory. With a single-tab archive, replaces the original cwd. Ignored for multi-tab archives.").short('C'),
        Arg::string("workspace", "Workspace to open the new tab(s) in (defaults to current).").short('w'),
        Arg::boolean("force", "Overwrite an existing session jsonl in the target profile if the same session id already exists locally.").short('f'),
        Arg::boolean("dry-run", "Report what would happen without copying files or spawning tabs.").short('n'),
    ],
    run,
};

/// `p.startsWith('~') ? join(homedir(), p.slice(1)) : p`.
fn expand_home(p: &str) -> String {
    match p.strip_prefix('~') {
        Some(rest) => {
            let rest = rest.trim_start_matches(['/', '\\']);
            let home = home_dir();
            if rest.is_empty() {
                home.to_string_lossy().to_string()
            } else {
                resolve_path(&home.join(rest).to_string_lossy())
            }
        }
        None => p.to_string(),
    }
}

fn pjoin(a: &str, b: &str) -> String {
    Path::new(a).join(b).to_string_lossy().to_string()
}

fn exists(p: &str) -> bool {
    Path::new(p).exists()
}

fn is_dir(p: &str) -> bool {
    fs::metadata(p).map(|m| m.is_dir()).unwrap_or(false)
}

/// `tar -xzf <archive> -C <dest>`.
pub fn extract_tarball(archive: &Path, dest: &Path) -> std::io::Result<()> {
    let file = fs::File::open(archive)?;
    let mut ar = tar::Archive::new(flate2::read::GzDecoder::new(file));
    ar.set_preserve_permissions(true);
    ar.set_overwrite(true);
    ar.unpack(dest)
}

/// JS `String(v)` of the version field, for the error line.
fn js_string(v: &serde_json::Value) -> String {
    match v {
        serde_json::Value::String(s) => s.clone(),
        // A missing field: the TS printed `undefined`.
        serde_json::Value::Null => "undefined".to_string(),
        other => other.to_string(),
    }
}

/// `[1, 2].includes(v)`: a JSON number 1 or 2, nothing else.
fn supported_version(v: &serde_json::Value) -> bool {
    matches!(v.as_f64(), Some(n) if v.is_number() && (n == 1.0 || n == 2.0))
}

/// JS `s.padEnd(n)` on UTF-16 units.
fn pad_end(s: &str, n: usize) -> String {
    let len = s.encode_utf16().count();
    if len >= n {
        s.to_string()
    } else {
        format!("{s}{}", " ".repeat(n - len))
    }
}

fn run(ctx: &Ctx) -> anyhow::Result<()> {
    let archive = ctx.pos(1).filter(|a| !a.is_empty());
    let cwd_override = ctx.str("cwd").filter(|c| !c.is_empty());
    let workspace_query = ctx.str("workspace").map(str::to_string);
    let force = ctx.flag("force");
    let dry_run = ctx.flag("dry-run");

    let Some(archive) = archive else { log::fail("Archive path is required.") };
    let archive_path = resolve_path(&expand_home(archive));
    if !exists(&archive_path) {
        log::fail(format!("Archive not found: {archive_path}"));
    }

    // Extract to a scratch dir
    let stage_root = make_temp_dir("cctabs-import-")?;
    let stage = stage_root.to_string_lossy().to_string();
    let cleanup = || {
        let _ = fs::remove_dir_all(&stage_root);
    };
    if let Err(err) = extract_tarball(Path::new(&archive_path), &stage_root) {
        cleanup();
        log::fail(format!("tar failed to extract {archive_path}: {err}"));
    }

    let meta_path = pjoin(&stage, "meta.json");
    if !exists(&meta_path) {
        cleanup();
        log::fail("Archive does not contain meta.json — not a cctabs export.");
    }

    let meta: ExportMeta = match fs::read_to_string(&meta_path).map_err(anyhow::Error::from).and_then(|s| Ok(serde_json::from_str(&s)?)) {
        Ok(m) => m,
        Err(err) => {
            cleanup();
            log::fail(format!("meta.json is malformed: {err}"));
        }
    };

    if !supported_version(&meta.cctabs_export_version) {
        cleanup();
        log::fail(format!(
            "Unsupported cctabsExportVersion: {} (this build understands versions 1 and 2).",
            js_string(&meta.cctabs_export_version)
        ));
    }

    let n_tabs = meta.tabs.len();
    if cwd_override.is_some() && n_tabs > 1 {
        log::warn(format!("--cwd was provided but archive contains {n_tabs} tabs; --cwd is ignored for multi-tab imports."));
    }

    log::info(format!("Importing {n_tabs} tab{} from {archive_path}", if n_tabs == 1 { "" } else { "s" }));
    if let Some(src) = meta.source_machine.as_deref().filter(|s| !s.is_empty()) {
        let ver = match meta.cctabs_version.as_deref().filter(|v| !v.is_empty()) {
            Some(v) => format!(" (cctabs {v})"),
            None => String::new(),
        };
        log::log(format!("  Source: {src}{ver}"));
    }
    if let Some(at) = meta.exported_at.as_deref().filter(|s| !s.is_empty()) {
        log::log(format!("  Exported: {at}"));
    }
    log::log("");

    // The export staged each tab under tabs/<safe-name>/. Match staged dirs to manifest entries by sessionId.
    let tabs_dir = pjoin(&stage, "tabs");
    let staged_dirs: Vec<String> = if exists(&tabs_dir) {
        fs::read_dir(&tabs_dir)?
            .filter_map(|e| e.ok())
            .map(|e| e.file_name().to_string_lossy().to_string())
            .filter(|n| is_dir(&pjoin(&tabs_dir, n)))
            .collect()
    } else {
        Vec::new()
    };

    let mut results: Vec<(String, String)> = Vec::new();
    let mut exit_code = 0;

    for entry in &meta.tabs {
        // Locate the staged tab dir for this entry by reading each manifest.json
        let mut staged_dir: Option<String> = None;
        for d in &staged_dirs {
            let m = pjoin(&pjoin(&tabs_dir, d), "manifest.json");
            if !exists(&m) {
                continue;
            }
            let Ok(text) = fs::read_to_string(&m) else { continue };
            let Ok(parsed) = serde_json::from_str::<serde_json::Value>(&text) else { continue };
            if parsed.get("sessionId").and_then(|v| v.as_str()) == Some(entry.session_id.as_str()) {
                staged_dir = Some(pjoin(&tabs_dir, d));
                break;
            }
        }
        let Some(staged_dir) = staged_dir else {
            let short: String = entry.session_id.chars().take(8).collect();
            results.push((entry.name.clone(), format!("staged tab dir not found for sessionId {short}…")));
            continue;
        };

        let target_cwd = resolve_path(&expand_home(match cwd_override {
            Some(c) if n_tabs == 1 => c,
            _ => &entry.cwd,
        }));
        if !exists(&target_cwd) {
            results.push((entry.name.clone(), format!("cwd missing on this machine: {target_cwd} (clone the repo, then re-run)")));
            continue;
        }

        if let Some(engine) = entry.engine.as_deref() {
            if engine != "claude" && engine != "codex" {
                cleanup();
                anyhow::bail!("Unsupported engine: {engine}");
            }
        }
        if entry.engine.as_deref() == Some("codex") {
            let outcome = (|| -> anyhow::Result<Option<String>> {
                let history_dir = pjoin(&staged_dir, "codex");
                // Validate complete ancestry even for a dry run; no partial-history success.
                let staged = read_codex_sessions(Some(&history_dir));
                let files: Vec<String> = codex_history_files(&entry.session_id, &staged)?.into_iter().map(|s| s.file).collect();
                if dry_run {
                    return Ok(Some(format!("dry-run: would import {} Codex rollout(s) and resume {}", files.len(), entry.session_id)));
                }
                let rows = rows_or_unknown(read_process_table())
                    .ok_or_else(|| anyhow::anyhow!("can't read the list of running programs, so can't tell whether this conversation is already running"))?;
                if codex_live_session_pids(&rows).contains_key(&entry.session_id) {
                    anyhow::bail!("This Codex conversation is already running; close its tab before importing");
                }
                if workspace_query.is_some() {
                    anyhow::bail!("Codex import cannot select a workspace in Tabby");
                }
                let codex_home = std::env::var("CODEX_HOME")
                    .ok()
                    .filter(|h| !h.is_empty())
                    .unwrap_or_else(|| home_dir().join(".codex").to_string_lossy().to_string());
                import_codex_history(&files, &pjoin(&codex_home, "sessions"), force)?;
                remember_codex(
                    &CodexIdentity { id: entry.session_id.clone(), name: entry.name.clone(), cwd: target_cwd.clone(), ..Default::default() },
                    None,
                )?;
                open_codex_session(&OpenCodexOptions {
                    tab_name: entry.name.clone(),
                    dir: target_cwd.clone(),
                    resume_id: Some(entry.session_id.clone()),
                    ..Default::default()
                })?;
                Ok(Some(format!("imported {} Codex rollout(s), tab opened", files.len())))
            })();
            match outcome {
                Ok(Some(status)) => results.push((entry.name.clone(), status)),
                Ok(None) => {}
                Err(e) => {
                    results.push((entry.name.clone(), format!("Codex import failed: {e}")));
                    exit_code = 1;
                }
            }
            continue;
        }

        // Put the session back under the account it came from when this machine has a preset of that name.
        // Importing a second-account session into the default profile doesn't fail — `claude --resume` just can't
        // find the id there and silently opens a fresh conversation instead.
        let mut target_config_root = default_config_root();
        let mut target_backend: Option<String> = None;
        if let Some(b) = entry.backend.as_deref().filter(|b| !b.is_empty()) {
            let dir = resolve_backend(b)
                .and_then(|spec| cctabs_core::backends::env_get(&spec.env, "CLAUDE_CONFIG_DIR").map(str::to_string))
                .filter(|d| !d.is_empty());
            if let Some(dir) = dir {
                target_config_root = expand_home(&dir);
                target_backend = Some(b.to_string());
            } else {
                log::warn(format!(
                    "\"{}\" came from backend \"{b}\", which isn't defined on this machine — importing into the default profile. Define that preset and re-import if the session belongs to another account.",
                    entry.name
                ));
            }
        }

        let target_slug = path_to_project_slug(&target_cwd);
        let target_project_dir = pjoin(&pjoin(&target_config_root, "projects"), &target_slug);
        let target_jsonl = pjoin(&target_project_dir, &format!("{}.jsonl", entry.session_id));
        let src_jsonl = pjoin(&staged_dir, "session.jsonl");
        let src_sidecar = pjoin(&staged_dir, STAGED_SIDECAR);

        if exists(&target_jsonl) && !force {
            results.push((entry.name.clone(), format!("already present at {target_jsonl} (pass --force to overwrite)")));
            continue;
        }

        if dry_run {
            let sc = if exists(&src_sidecar) { " (+ sidecar)" } else { "" };
            results.push((entry.name.clone(), format!("dry-run: would copy → {target_jsonl}{sc} and open tab in {target_cwd}")));
            continue;
        }

        fs::create_dir_all(&target_project_dir)?;
        fs::copy(&src_jsonl, &target_jsonl)?;

        // Restore the sidecar (subagent transcripts, tool results) alongside the transcript. Archives written before
        // sidecars were bundled simply have none, so this is a no-op for them.
        let mut sidecar_restored = 0;
        if is_dir(&src_sidecar) {
            sidecar_restored = copy_dir_recursive(&src_sidecar, &sidecar_dir_for(&target_jsonl))?;
        }

        // Spawn the tab
        let config = load_config();
        let extra_flags = if config.claude.flags.is_empty() {
            String::new()
        } else {
            format!(" {}", config.claude.flags.iter().map(|f| shell_quote_arg(f)).collect::<Vec<_>>().join(" "))
        };
        let claude_cmd = format!(
            "claude{extra_flags} --resume {} --name {}",
            entry.session_id,
            serde_json::to_string(&entry.name).unwrap_or_default()
        );
        let launch = launch_env_for(target_backend.as_deref(), target_backend.as_ref().map(|_| target_config_root.as_str()));
        let bundled = if sidecar_restored > 0 { format!(", +{sidecar_restored} sidecar files") } else { String::new() };
        match open_session(&OpenSessionOptions {
            tab_name: entry.name.clone(),
            dir: target_cwd.clone(),
            claude_cmd,
            workspace_query: workspace_query.clone(),
            env_vars: launch.env,
            model_override: launch.model,
            ..Default::default()
        }) {
            Ok(_) => results.push((entry.name.clone(), format!("imported → {target_jsonl}{bundled}, tab opened"))),
            Err(err) => results.push((entry.name.clone(), format!("jsonl copied{bundled} but failed to open tab: {err}"))),
        }
    }

    cleanup();

    log::log("");
    log::log("Results:");
    for (name, status) in &results {
        log::log(format!("  {} {status}", pad_end(name, 24)));
    }
    if exit_code != 0 {
        // `process.exitCode = 1`: finish, then exit 1.
        std::process::exit(exit_code);
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::commands::export_cmd::write_tarball;

    fn stage_tree(root: &Path) {
        fs::create_dir_all(root.join("tabs/foo/sidecar/sub")).unwrap();
        fs::write(root.join("meta.json"), "{\"cctabsExportVersion\":1,\"tabs\":[]}\n").unwrap();
        fs::write(root.join("tabs/foo/session.jsonl"), "x\n").unwrap();
        fs::write(root.join("tabs/foo/sidecar/sub/a.json"), "y").unwrap();
    }

    fn assert_tree(root: &Path) {
        assert_eq!(fs::read_to_string(root.join("meta.json")).unwrap(), "{\"cctabsExportVersion\":1,\"tabs\":[]}\n");
        assert_eq!(fs::read_to_string(root.join("tabs/foo/session.jsonl")).unwrap(), "x\n");
        assert_eq!(fs::read_to_string(root.join("tabs/foo/sidecar/sub/a.json")).unwrap(), "y");
    }

    #[test]
    fn round_trips_what_export_writes() {
        let tmp = tempfile::tempdir().unwrap();
        stage_tree(&tmp.path().join("stage"));
        let out = tmp.path().join("a.tar.gz");
        write_tarball(&tmp.path().join("stage"), &out).unwrap();
        let dest = tmp.path().join("dest");
        fs::create_dir_all(&dest).unwrap();
        extract_tarball(&out, &dest).unwrap();
        assert_tree(&dest);
    }

    fn system_tar() -> bool {
        std::process::Command::new("tar").arg("--version").output().map(|o| o.status.success()).unwrap_or(false)
    }

    /// An archive the old cctabs made (`tar -czf out -C stage .`) imports, and one this makes extracts with `tar -xzf`.
    #[test]
    fn interoperates_with_the_system_tar() {
        if !system_tar() {
            return;
        }
        let tmp = tempfile::tempdir().unwrap();
        let stage = tmp.path().join("stage");
        stage_tree(&stage);
        // A name too long for ustar: pax on both sides.
        let deep = format!("tabs/foo/sidecar/{}/{}", "d".repeat(90), "e".repeat(90));
        fs::create_dir_all(stage.join(&deep)).unwrap();
        fs::write(stage.join(&deep).join("long.json"), "z").unwrap();

        let old = tmp.path().join("old.tar.gz");
        let st = std::process::Command::new("tar").arg("-czf").arg(&old).arg("-C").arg(&stage).arg(".").status().unwrap();
        assert!(st.success());
        let dest = tmp.path().join("from-old");
        fs::create_dir_all(&dest).unwrap();
        extract_tarball(&old, &dest).unwrap();
        assert_tree(&dest);
        assert_eq!(fs::read_to_string(dest.join(&deep).join("long.json")).unwrap(), "z");

        let new = tmp.path().join("new.tar.gz");
        write_tarball(&stage, &new).unwrap();
        let dest = tmp.path().join("from-new");
        fs::create_dir_all(&dest).unwrap();
        let st = std::process::Command::new("tar").arg("-xzf").arg(&new).arg("-C").arg(&dest).status().unwrap();
        assert!(st.success());
        assert_tree(&dest);
        assert_eq!(fs::read_to_string(dest.join(&deep).join("long.json")).unwrap(), "z");
    }

    #[test]
    fn version_check_is_numeric_1_or_2() {
        assert!(supported_version(&serde_json::json!(1)));
        assert!(supported_version(&serde_json::json!(2)));
        assert!(!supported_version(&serde_json::json!(3)));
        assert!(!supported_version(&serde_json::json!("1")));
        assert_eq!(js_string(&serde_json::json!(3)), "3");
    }

    #[test]
    fn pads_names_like_pad_end() {
        assert_eq!(pad_end("ab", 4), "ab  ");
        assert_eq!(pad_end("abcdef", 4), "abcdef");
    }
}
