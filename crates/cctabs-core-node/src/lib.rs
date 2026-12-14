//! **The Node binding for `cctabs-core`**: a handful of its functions, named as cctabs' TypeScript names them, so a
//! test can hold the two side by side. Each `#[napi]` function is a thin call into the core; the logic and its tests
//! live there. Built as a `.node` file (`npm run build:native` in the cctabs repo); cctabs' shipped code does not load
//! it yet.

use std::path::{Path, PathBuf};

use cctabs_core::{accounts, backends, handover, quota, records, transcript};
use napi_derive::napi;

/// `accountNameProblem`: what is wrong with an account name, or `null`.
#[napi]
pub fn account_name_problem(name: Option<String>) -> Option<String> {
    accounts::account_name_problem(name.as_deref())
}

/// `defaultAccountConfigDir`: `<home>/.claude-<name>`.
#[napi]
pub fn default_account_config_dir(home: String, name: String) -> String {
    accounts::default_account_config_dir(Path::new(&home), &name)
        .to_string_lossy()
        .into_owned()
}

#[napi(object)]
pub struct SignIn {
    pub signed_in: bool,
    pub email: Option<String>,
    /// `oauthAccount.seatTier`, when the file says.
    pub seat_tier: Option<String>,
    /// Signed in, but its team gave it no Claude Code seat (`seatTier` is `unassigned`): never offered for a move.
    pub no_seat: bool,
}

/// Whether the account in `configDir` (none: the person's own, `~/.claude.json`) is signed in, and as whom.
#[napi]
pub fn account_signed_in(home: String, config_dir: Option<String>) -> SignIn {
    let s = accounts::account_signed_in(Path::new(&home), config_dir.as_deref().map(Path::new));
    SignIn {
        signed_in: s.signed_in,
        no_seat: s.no_seat(),
        email: s.email,
        seat_tier: s.seat_tier,
    }
}

/// `pathToProjectSlug`, without its `resolve()`: Claude Code's project folder name for an absolute folder path.
#[napi]
pub fn project_slug(dir: String) -> String {
    records::project_slug(&dir)
}

/// Every Claude config folder: the environment's, `<home>/.claude`, `<home>/.claude-<name>`, then `extra`.
#[napi]
pub fn claude_config_dirs(
    home: String,
    env_config_dir: Option<String>,
    extra: Vec<String>,
) -> Vec<String> {
    let extra: Vec<PathBuf> = extra.into_iter().map(PathBuf::from).collect();
    records::claude_config_dirs(Path::new(&home), env_config_dir.as_deref(), &extra)
        .into_iter()
        .map(|p| p.to_string_lossy().into_owned())
        .collect()
}

#[napi(object)]
pub struct Located {
    pub file: String,
    pub config_dir: String,
}

/// `locateTranscriptFile`: a session's record by id across `configDirs`, newest first, never a metadata trailer.
#[napi]
pub fn locate_claude(config_dirs: Vec<String>, id: String) -> Option<Located> {
    let dirs: Vec<PathBuf> = config_dirs.into_iter().map(PathBuf::from).collect();
    records::locate_claude(&dirs, &id).map(|l| Located {
        file: l.path.to_string_lossy().into_owned(),
        config_dir: l.config_dir.to_string_lossy().into_owned(),
    })
}

/// `isMetadataOnlyTranscript` over a record's text.
#[napi]
pub fn is_metadata_only(text: String, session_id: Option<String>) -> bool {
    records::is_metadata_only(&text, session_id.as_deref())
}

/// The newest recorded `cwd` that still exists as a folder.
#[napi]
pub fn record_cwd(text: String) -> Option<String> {
    records::record_cwd(&text)
}

#[napi(object)]
pub struct CopyTarget {
    pub dir: String,
    /// `recorded-cwd` | `repo-root` | `fallback`, as cctabs names them.
    pub reason: String,
}

/// `resolveCopyTargetCwd` over a record's text.
#[napi]
pub fn copy_target_cwd(text: String, fallback: Option<String>) -> Option<CopyTarget> {
    records::copy_target_cwd(&text, fallback.as_deref()).map(|(dir, r)| CopyTarget {
        dir,
        reason: match r {
            records::TargetReason::RecordedCwd => "recorded-cwd",
            records::TargetReason::RepoRoot => "repo-root",
            records::TargetReason::Fallback => "fallback",
        }
        .to_string(),
    })
}

#[napi(object)]
pub struct Copied {
    pub path: String,
    pub sidecar_files: u32,
    pub bridge_lines_removed: u32,
}

/// Copy a record and its sidecar into `targetProjects/<slug of cwd>/`, without its bridge lines.
#[napi]
pub fn copy_record(
    record: String,
    cwd: String,
    target_projects: String,
    overwrite: bool,
) -> napi::Result<Copied> {
    let c = records::copy_record(
        Path::new(&record),
        &cwd,
        Path::new(&target_projects),
        overwrite,
    )
    .map_err(|e| napi::Error::from_reason(e.to_string()))?;
    Ok(Copied {
        path: c.path.to_string_lossy().into_owned(),
        sidecar_files: c.sidecar_files as u32,
        bridge_lines_removed: c.bridge_lines_removed as u32,
    })
}

fn env_object(env: &backends::Env) -> serde_json::Value {
    serde_json::Value::Object(
        env.iter()
            .map(|(k, v)| (k.clone(), serde_json::Value::String(v.clone())))
            .collect(),
    )
}

fn with_env_object<T: serde::Serialize>(item: &T, env: &backends::Env) -> serde_json::Value {
    let mut v = serde_json::to_value(item).unwrap_or_default();
    v["env"] = env_object(env);
    v
}

/// `listBackendSpecs`: every preset (builtins, then the config's own, merged), from the config's text.
#[napi]
pub fn presets(config_toml: Option<String>, config_label: String) -> Vec<serde_json::Value> {
    backends::presets(config_toml.as_deref(), &config_label)
        .iter()
        .map(|p| with_env_object(p, &p.env))
        .collect()
}

/// Every place a session could run: Claude accounts, Codex, then model presets. `ollamaTags` is Ollama's
/// `/api/tags` answer when the caller asked it (an empty string when Ollama is not running).
#[napi]
pub fn places(
    home: String,
    config_toml: Option<String>,
    config_label: String,
    codex_home: Option<String>,
    ollama_tags: Option<String>,
    include_debug: bool,
) -> Vec<serde_json::Value> {
    let models = ollama_tags
        .as_deref()
        .map(backends::ollama_models_from_tags);
    let input = backends::PlacesInput {
        home: Path::new(&home),
        config_toml: config_toml.as_deref(),
        config_label: &config_label,
        codex_home: codex_home.as_deref().map(Path::new),
        ollama_models: models.as_deref(),
        include_debug,
    };
    backends::places(&input)
        .iter()
        .map(|p| with_env_object(p, &p.env))
        .collect()
}

/// A statusline refresh (Claude Code's stdin JSON, as text) as a reading, or `null` (no session id, or not JSON).
#[napi]
pub fn statusline_reading(
    input: String,
    config_dir: Option<String>,
    home: String,
    now: i64,
) -> Option<serde_json::Value> {
    let v: serde_json::Value = serde_json::from_str(&input).ok()?;
    let r = quota::reading(&v, config_dir.as_deref(), &home, now)?;
    serde_json::to_value(r).ok()
}

/// A Codex rollout's newest `token_count` as a reading, or `null`.
#[napi]
pub fn codex_reading(
    rollout: String,
    session_id: String,
    codex_home: Option<String>,
) -> Option<serde_json::Value> {
    serde_json::to_value(quota::codex_reading(
        &rollout,
        &session_id,
        codex_home.as_deref(),
    )?)
    .ok()
}

/// The handover file's text from a record (`engine`: `claude` | `codex`), or `null` when it holds no step.
#[napi]
pub fn handover_text(
    engine: String,
    record: String,
    why: String,
    record_path: String,
    budget: Option<u32>,
) -> Option<String> {
    let engine = transcript::Engine::from_wire(&engine)?;
    handover::handover_text(
        engine,
        &record,
        &why,
        &record_path,
        budget.map(|b| b as usize).unwrap_or(handover::BUDGET_CHARS),
    )
}

/// The words a session taking over starts with.
#[napi]
pub fn takeover_prompt(handover_path: String, from_codex: bool) -> String {
    handover::takeover_prompt(&handover_path, from_codex)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_binding_answers_as_the_core_does() {
        assert_eq!(account_name_problem(Some("client-x".into())), None);
        assert!(account_name_problem(None).unwrap().contains("required"));
        assert_eq!(project_slug("/x/emoji-😀-dir".into()), "-x-emoji----dir");
        let r = statusline_reading(
            r#"{"session_id":"s","context_window":{"used_percentage":28.4},"rate_limits":{"five_hour":{"used_percentage":40,"resets_at":5}}}"#.into(),
            Some("/Users/a/.claude-dal".into()),
            "/Users/a".into(),
            1,
        )
        .unwrap();
        assert_eq!(r["account"], "dal");
        assert_eq!(r["five_hour"]["resets_at"], 5);
        assert!(statusline_reading("not json".into(), None, "/Users/a".into(), 1).is_none());
        assert!(handover_text("nope".into(), "{}".into(), "x".into(), "/r".into(), None).is_none());
    }

    #[test]
    fn a_copy_reports_its_path_and_counts() {
        let src = tempfile::tempdir().unwrap();
        let work = tempfile::tempdir().unwrap();
        let target = tempfile::tempdir().unwrap();
        let cwd = work.path().to_string_lossy().into_owned();
        let rec = src.path().join("id1.jsonl");
        std::fs::write(
            &rec,
            format!("{{\"type\":\"user\",\"cwd\":{cwd:?}}}\n{{\"type\":\"bridge-session\"}}\n"),
        )
        .unwrap();
        let c = copy_record(
            rec.to_string_lossy().into(),
            cwd.clone(),
            target.path().to_string_lossy().into(),
            false,
        )
        .unwrap();
        assert_eq!((c.sidecar_files, c.bridge_lines_removed), (0, 1));
        assert!(copy_record(
            rec.to_string_lossy().into(),
            cwd,
            target.path().to_string_lossy().into(),
            false
        )
        .is_err());
    }
}
