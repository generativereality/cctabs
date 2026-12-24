//! Port of `src/core/backends.ts`: backend presets. Each preset resolves to a set of env vars (prepended to the
//! shell command in the new tab) plus a Claude `--model` name.
//!
//! The default `anthropic` preset is a no-op: no env vars, no `--model` override — Claude Code uses its built-in API
//! connection.
//!
//! Ollama-backed presets point ANTHROPIC_BASE_URL at Ollama's Anthropic-compatible /v1/messages endpoint
//! (Ollama ≥ 0.14): <https://docs.ollama.com/openai>
//!
//! The `*-tee` variants route through a local logging proxy on :11500 for wire-level inspection.
//!
//! The builtin presets, the `[backends.<name>]` parser and the merge over a builtin are cctabs-core's
//! `backends::presets` (ported from this file; `rust-core.test.ts` ran both on the same config and got the same
//! names, env, models, descriptions and colours). A `[backends.<name>]` section can override env vars and/or model:
//!
//! ```toml
//! [backends.my-preset]
//! model = "qwen3-coder-next:cloud"
//! base_url = "http://localhost:11434"
//! auth_token = "ollama"          # optional, defaults to "ollama" if base_url is set
//! color = "blue"                 # optional, tab colour for this preset's tabs
//!
//! # Or for full control:
//! [backends.my-preset]
//! model = "..."
//! env_ANTHROPIC_BASE_URL = "..."
//! env_ANTHROPIC_AUTH_TOKEN = "..."
//! ```
//!
//! A section is *merged* over the builtin of the same name, not a replace, and the difference is not cosmetic: the
//! sections are how a preset gets a `color`, so "add one key to `[backends.kimi]`" is a natural thing to write — and
//! a replace would silently drop that preset's ANTHROPIC_BASE_URL, auth token and model along the way.

use cctabs_core::backends::{env_get, Env, Preset};

use crate::core::config::config_path;

/// One preset: env for the `claude` command, a `--model` (empty for none), a description and a tab colour.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BackendSpec {
    /// Env vars to prepend to the `claude` command, in the order TS's object kept them.
    pub env: Env,
    /// Value for `claude --model <name>`.
    pub model: String,
    /// Human-friendly description shown in error messages.
    pub description: Option<String>,
    /// Tab colour for sessions launched under this preset — a palette name or hex value, as accepted by `--color`.
    /// This is what makes one account's tabs visually distinct from another's when a fleet spans several Claude
    /// profiles. Builtin presets set none; `[backends.<name>] color` supplies it.
    pub color: Option<String>,
}

impl From<Preset> for BackendSpec {
    fn from(p: Preset) -> Self {
        BackendSpec { env: p.env, model: p.model, description: p.description, color: p.color }
    }
}

/// Every preset, from config text (`None` = no config file).
fn specs_from(config_toml: Option<&str>) -> Vec<(String, BackendSpec)> {
    let label = config_path().to_string_lossy().to_string();
    cctabs_core::backends::presets(config_toml, &label)
        .into_iter()
        .map(|p| (p.name.clone(), BackendSpec::from(p)))
        .collect()
}

fn load_specs() -> Vec<(String, BackendSpec)> {
    let text = std::fs::read_to_string(config_path()).ok();
    specs_from(text.as_deref())
}

pub fn resolve_backend(name: &str) -> Option<BackendSpec> {
    if name.is_empty() {
        return None;
    }
    load_specs().into_iter().find(|(n, _)| n == name).map(|(_, s)| s)
}

/// `(name, description)` of every preset.
pub fn list_backends() -> Vec<(String, String)> {
    list_backend_specs()
        .into_iter()
        .map(|(name, spec)| (name, spec.description.unwrap_or_default()))
        .collect()
}

/// Every preset, builtin and user-defined, with its full spec: builtins first, then user-defined ones. Session
/// discovery uses this to learn which Claude config directories exist on this machine: a preset that sets
/// `env_CLAUDE_CONFIG_DIR` puts its sessions somewhere other than `~/.claude/projects`, and anything that only looks
/// in the default location simply cannot see them.
pub fn list_backend_specs() -> Vec<(String, BackendSpec)> {
    load_specs()
}

/// A tab launched with `-b <name>` gets CCTABS_ACTIVE_BACKEND=<name> injected into its claude process's env alongside
/// the preset's own vars. Because `new`/`resume`/`fork` run as child processes of that claude process (they're
/// invoked from inside a running Claude Code session, e.g. via its Bash tool), they inherit this var — which is how
/// `--backend` can default to "whatever backend the current session is running under" instead of always falling back
/// to plain `anthropic`. Distinct from CCTABS_BACKEND (terminal.rs), which is an unrelated terminal-detection override
/// alias for CCTABS_TERMINAL.
pub fn resolve_backend_name(explicit: Option<&str>) -> Option<String> {
    if let Some(e) = explicit.filter(|e| !e.is_empty()) {
        return Some(e.to_string());
    }
    std::env::var("CCTABS_ACTIVE_BACKEND").ok().filter(|v| !v.is_empty())
}

fn env_set(env: &mut Env, key: &str, value: &str) {
    match env.iter_mut().find(|(k, _)| k == key) {
        Some(slot) => slot.1 = value.to_string(),
        None => env.push((key.to_string(), value.to_string())),
    }
}

/// The preset that is Claude Code as it comes: its own API connection and its default account.
const DEFAULT_BACKEND: &str = "anthropic";

/// Build the env map for a launch: the preset's own vars plus the marker above.
pub fn backend_env_with_marker(name: &str, backend: &BackendSpec) -> Env {
    let mut env = backend.env.clone();
    env_set(&mut env, "CCTABS_ACTIVE_BACKEND", name);
    // The default preset means the default account, also where the terminal has put another one in the tab's
    // environment (Orca does, for the account selected there). Empty is "unset": see shell::posix_env_prefix.
    if name == DEFAULT_BACKEND && env_get(&env, "CLAUDE_CONFIG_DIR").is_none() {
        env_set(&mut env, "CLAUDE_CONFIG_DIR", "");
    }
    env
}

/// What [`launch_env_for`] answers: both `None` for the default config dir.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct LaunchEnv {
    pub env: Option<Env>,
    pub model: Option<String>,
}

/// Env and model for relaunching a session that was discovered in a particular Claude config directory.
///
/// Resuming a session by id in the wrong config dir does not fail loudly — the id simply isn't there, and you get a
/// fresh conversation instead of the one you asked for. So anything that relaunches a discovered session has to carry
/// its config dir along, whether or not a preset happens to name it:
///
///   - `backend` (a preset): use the preset's full env, so the account, base URL and model all come back too, not
///     just the config dir.
///   - `config_dir` alone (a dir with no preset pointing at it): pass CLAUDE_CONFIG_DIR through directly, which is
///     enough to find the session.
pub fn launch_env_for(backend: Option<&str>, config_dir: Option<&str>) -> LaunchEnv {
    launch_env_with(backend, config_dir, &|name| resolve_backend(name))
}

fn launch_env_with(
    backend: Option<&str>,
    config_dir: Option<&str>,
    resolve: &dyn Fn(&str) -> Option<BackendSpec>,
) -> LaunchEnv {
    let config_dir = config_dir.filter(|d| !d.is_empty());
    if let Some(name) = backend.filter(|b| !b.is_empty()) {
        if let Some(spec) = resolve(name) {
            let mut env = backend_env_with_marker(name, &spec);
            // Defensive: a preset that names no config dir still has to land in the one the session was actually
            // found in.
            if let Some(dir) = config_dir {
                if env_get(&env, "CLAUDE_CONFIG_DIR").is_none_or(|v| v.is_empty()) {
                    env_set(&mut env, "CLAUDE_CONFIG_DIR", dir);
                }
            }
            let model = Some(spec.model).filter(|m| !m.is_empty());
            return LaunchEnv { env: Some(env), model };
        }
    }
    if let Some(dir) = config_dir {
        return LaunchEnv { env: Some(vec![("CLAUDE_CONFIG_DIR".into(), dir.into())]), model: None };
    }
    LaunchEnv::default()
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The builtins only, as on a machine with no config file (the TS tests read the real one, which had no
    /// `[backends.kimi]` override).
    fn builtin(name: &str) -> Option<BackendSpec> {
        specs_from(None).into_iter().find(|(n, _)| n == name).map(|(_, s)| s)
    }
    fn launch(backend: Option<&str>, dir: Option<&str>) -> LaunchEnv {
        launch_env_with(backend, dir, &builtin)
    }

    #[test]
    fn is_a_no_op_for_a_default_config_dir_session() {
        assert_eq!(launch(None, None), LaunchEnv::default());
    }

    // The silent-failure case: without CLAUDE_CONFIG_DIR the id simply isn't there and `claude --resume` opens a
    // fresh conversation instead.
    #[test]
    fn carries_a_bare_config_dir_through_when_no_preset_owns_it() {
        assert_eq!(
            launch(None, Some("/Users/x/.claude-adhoc")),
            LaunchEnv { env: Some(vec![("CLAUDE_CONFIG_DIR".into(), "/Users/x/.claude-adhoc".into())]), model: None }
        );
    }

    #[test]
    fn uses_the_full_preset_env_for_a_known_backend() {
        let env = launch(Some("kimi"), None).env.unwrap();
        assert_eq!(env_get(&env, "CCTABS_ACTIVE_BACKEND"), Some("kimi"));
        assert!(env_get(&env, "ANTHROPIC_BASE_URL").is_some_and(|v| !v.is_empty()));
    }

    #[test]
    fn passes_the_preset_model_through() {
        assert_eq!(launch(Some("kimi"), None).model.as_deref(), Some("kimi-k2.6:cloud"));
    }

    #[test]
    fn falls_back_to_the_discovered_config_dir_when_the_preset_does_not_set_one() {
        let env = launch(Some("kimi"), Some("/Users/x/.claude-other")).env.unwrap();
        assert_eq!(env_get(&env, "CLAUDE_CONFIG_DIR"), Some("/Users/x/.claude-other"));
    }

    #[test]
    fn treats_an_unknown_backend_name_as_no_preset_keeping_the_config_dir() {
        assert_eq!(
            launch(Some("does-not-exist"), Some("/Users/x/.claude-adhoc")),
            LaunchEnv { env: Some(vec![("CLAUDE_CONFIG_DIR".into(), "/Users/x/.claude-adhoc".into())]), model: None }
        );
    }

    // rust-core.test.ts "reads and merges [backends.*] sections the way cctabs does": the TS answers.
    #[test]
    fn reads_and_merges_backend_sections_the_way_cctabs_did() {
        let text = [
            "# a comment",
            "[claude]",
            "color = \"green\"",
            "[backends.kimi]",
            "color = \"blue\"",
            "[backends.mine]",
            "model = \"m:1\"",
            "base_url = \"http://h:1\"",
            "env_ANTHROPIC_AUTH_TOKEN = \"t\"",
            "env_FOO = \"a=b\"",
            "count = 3",
            "[backends.client-x]",
            "env_CLAUDE_CONFIG_DIR = \"/tmp/client-x\"",
            "description = \"Client X\"",
        ]
        .join("\n");
        let specs = specs_from(Some(&text));
        let names: Vec<&str> = specs.iter().map(|(n, _)| n.as_str()).collect();
        assert_eq!(&names[..2], &["anthropic", "kimi"]);
        assert_eq!(&names[names.len() - 2..], &["mine", "client-x"]);
        let get = |n: &str| specs.iter().find(|(x, _)| x == n).unwrap().1.clone();

        // A colour on a builtin keeps its env and model.
        let kimi = get("kimi");
        assert_eq!(kimi.color.as_deref(), Some("blue"));
        assert_eq!(kimi.model, "kimi-k2.6:cloud");
        assert_eq!(env_get(&kimi.env, "ANTHROPIC_BASE_URL"), Some("http://localhost:11434"));
        assert_eq!(kimi.description.as_deref(), Some("Kimi K2.6 via Ollama Cloud (Pro)"));

        let mine = get("mine");
        assert_eq!(mine.model, "m:1");
        assert_eq!(env_get(&mine.env, "ANTHROPIC_BASE_URL"), Some("http://h:1"));
        assert_eq!(env_get(&mine.env, "ANTHROPIC_AUTH_TOKEN"), Some("t"));
        assert_eq!(env_get(&mine.env, "ANTHROPIC_API_KEY"), Some(""));
        assert_eq!(env_get(&mine.env, "ANTHROPIC_SMALL_FAST_MODEL"), Some("m:1"));
        assert_eq!(env_get(&mine.env, "FOO"), Some("a=b"));
        assert_eq!(mine.description, Some(format!("User-defined preset ({})", config_path().display())));
        assert_eq!(mine.color, None);

        let cx = get("client-x");
        assert_eq!(cx.env, vec![("CLAUDE_CONFIG_DIR".to_string(), "/tmp/client-x".to_string())]);
        assert_eq!(cx.model, "");
        assert_eq!(cx.description.as_deref(), Some("Client X"));
    }

    #[test]
    fn the_marker_is_added_to_the_presets_env() {
        let spec = BackendSpec { env: vec![("A".into(), "b".into())], model: String::new(), description: None, color: None };
        assert_eq!(backend_env_with_marker("mine", &spec), vec![("A".into(), "b".into()), ("CCTABS_ACTIVE_BACKEND".into(), "mine".into())]);
    }

    #[test]
    fn the_default_preset_asks_for_the_default_account_by_unsetting_the_folder() {
        let spec = builtin("anthropic").unwrap();
        assert_eq!(env_get(&backend_env_with_marker("anthropic", &spec), "CLAUDE_CONFIG_DIR"), Some(""));
        assert_eq!(env_get(&backend_env_with_marker("kimi", &spec), "CLAUDE_CONFIG_DIR"), None);
    }
}
