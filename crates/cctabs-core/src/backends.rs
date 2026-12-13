//! **Places to run a session**: the Claude accounts on this computer, Codex, and the model presets cctabs knows
//! (Ollama local and Ollama Cloud, or any other Anthropic-compatible endpoint), as one list a *Continue on…* menu can
//! offer and a launcher can start.
//!
//! The presets are cctabs' `[backends.<name>]` sections (`~/.config/cctabs/config.toml`) laid over its builtin ones,
//! ported from `src/core/backends.ts` with the same parser and the same merge, so cctabs and the brand apps read one
//! config the same way. The config's text, the home folder and the installed Ollama models are arguments: nothing here
//! reads a fixed path or opens a socket.

use std::path::{Path, PathBuf};

use serde::Serialize;

use crate::accounts;

/// An ordered env map: later writes of a key replace it in place, like a JavaScript object spread.
pub type Env = Vec<(String, String)>;

fn env_set(env: &mut Env, key: &str, value: &str) {
    match env.iter_mut().find(|(k, _)| k == key) {
        Some(slot) => slot.1 = value.to_string(),
        None => env.push((key.to_string(), value.to_string())),
    }
}

/// The value of `key` in `env`.
pub fn env_get<'a>(env: &'a Env, key: &str) -> Option<&'a str> {
    env.iter().find(|(k, _)| k == key).map(|(_, v)| v.as_str())
}

/// **A cctabs backend preset**: env vars for the `claude` command and a `--model` name.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Preset {
    pub name: String,
    pub env: Env,
    /// `claude --model`; empty for no override.
    pub model: String,
    pub description: Option<String>,
    /// Tab colour, a palette name or hex value.
    pub color: Option<String>,
    /// True for a cctabs builtin (whether or not the config also has a section for it).
    pub builtin: bool,
}

pub const OLLAMA_LOCAL: &str = "http://localhost:11434";
pub const OLLAMA_TEE: &str = "http://localhost:11500";

/// The env cctabs gives an Ollama-backed Claude Code: the small/fast and haiku models are pinned to the same model,
/// or Claude Code's background haiku calls 404 against Ollama.
pub fn ollama_env(base_url: &str, model: &str) -> Env {
    let mut env = Env::new();
    for (k, v) in [
        ("ANTHROPIC_BASE_URL", base_url),
        ("ANTHROPIC_AUTH_TOKEN", "ollama"),
        ("ANTHROPIC_API_KEY", ""),
        ("ANTHROPIC_SMALL_FAST_MODEL", model),
        ("ANTHROPIC_DEFAULT_HAIKU_MODEL", model),
    ] {
        env_set(&mut env, k, v);
    }
    env
}

/// **cctabs' builtin presets**, in its order (`BUILTIN_BACKENDS` in `src/core/backends.ts`).
pub fn builtin_presets() -> Vec<Preset> {
    let o = |name: &str, base: &str, model: &str, description: &str| Preset {
        name: name.into(),
        env: ollama_env(base, model),
        model: model.into(),
        description: Some(description.into()),
        color: None,
        builtin: true,
    };
    vec![
        Preset {
            name: "anthropic".into(),
            env: Env::new(),
            model: String::new(),
            description: Some("Default Anthropic API (no override)".into()),
            color: None,
            builtin: true,
        },
        o(
            "kimi",
            OLLAMA_LOCAL,
            "kimi-k2.6:cloud",
            "Kimi K2.6 via Ollama Cloud (Pro)",
        ),
        o(
            "qwen-cloud",
            OLLAMA_LOCAL,
            "qwen3-coder-next:cloud",
            "Qwen3 Coder Next via Ollama Cloud",
        ),
        o(
            "gemma-cloud",
            OLLAMA_LOCAL,
            "gemma4:31b-cloud",
            "Gemma4 31B via Ollama Cloud",
        ),
        o(
            "qwen-local",
            OLLAMA_LOCAL,
            "qwen3-coder:30b",
            "Qwen3 Coder 30B local (18GB)",
        ),
        o(
            "qwen-next-local",
            OLLAMA_LOCAL,
            "qwen3-coder-next:q3_K_M",
            "Qwen3 Coder Next Q3_K_M local (38GB) — needs `ollama create` import",
        ),
        o(
            "gpt-oss",
            OLLAMA_LOCAL,
            "gpt-oss:20b",
            "gpt-oss 20B local (13GB)",
        ),
        o(
            "llama",
            OLLAMA_LOCAL,
            "llama3.1:8b",
            "Llama 3.1 8B local (5GB) — note: garbles on Claude Code's 50k system prompt",
        ),
        o(
            "gemma-local",
            OLLAMA_LOCAL,
            "gemma4:26b",
            "Gemma4 26B local (17GB)",
        ),
        o(
            "kimi-tee",
            OLLAMA_TEE,
            "kimi-k2.6:cloud",
            "Kimi via tee proxy (logs to /tmp/ollama-tee.log)",
        ),
        o(
            "qwen-cloud-tee",
            OLLAMA_TEE,
            "qwen3-coder-next:cloud",
            "Qwen Cloud via tee proxy",
        ),
        o(
            "qwen-next-local-tee",
            OLLAMA_TEE,
            "qwen3-coder-next:q3_K_M",
            "Qwen Next local Q3 via tee proxy",
        ),
    ]
}

/// A `[backends.<name>]` section as written; unset fields fall back to a builtin of the same name.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
struct Section {
    env: Env,
    model: Option<String>,
    description: Option<String>,
    color: Option<String>,
}

/// cctabs' line parser for `[backends.*]` sections: only `key = "string"` lines count, `#` lines are skipped, and
/// `base_url` (with `auth_token`, default `ollama`) expands to the Ollama env, `env_<VAR>` sets `<VAR>`.
fn parse_sections(config_toml: &str) -> Vec<(String, Section)> {
    let mut raw: Vec<(String, Vec<(String, String)>)> = Vec::new();
    let mut current: Option<usize> = None;
    for line in config_toml.lines().map(str::trim) {
        if line.is_empty() || line.starts_with('#') {
            continue;
        }
        if line.starts_with('[') && line.ends_with(']') {
            let name = line[1..line.len() - 1].trim().to_string();
            current = Some(match raw.iter().position(|(n, _)| *n == name) {
                Some(i) => i,
                None => {
                    raw.push((name, Vec::new()));
                    raw.len() - 1
                }
            });
            continue;
        }
        let Some(i) = current else { continue };
        if !raw[i].0.starts_with("backends.") {
            continue;
        }
        let Some((key, val)) = line.split_once('=') else {
            continue;
        };
        let val = val.trim();
        if val.len() >= 2 && val.starts_with('"') && val.ends_with('"') {
            let kv = &mut raw[i].1;
            let key = key.trim().to_string();
            let val = val[1..val.len() - 1].to_string();
            match kv.iter_mut().find(|(k, _)| *k == key) {
                Some(slot) => slot.1 = val,
                None => kv.push((key, val)),
            }
        }
    }

    raw.into_iter()
        .filter_map(|(section, kv)| {
            let name = section.strip_prefix("backends.")?.to_string();
            let get = |k: &str| kv.iter().find(|(key, _)| key == k).map(|(_, v)| v.clone());
            let model = get("model").unwrap_or_default();
            let mut env = Env::new();
            if let Some(base) = get("base_url").filter(|b| !b.is_empty()) {
                env_set(&mut env, "ANTHROPIC_BASE_URL", &base);
                env_set(
                    &mut env,
                    "ANTHROPIC_AUTH_TOKEN",
                    &get("auth_token").unwrap_or_else(|| "ollama".into()),
                );
                env_set(&mut env, "ANTHROPIC_API_KEY", "");
                if !model.is_empty() {
                    env_set(&mut env, "ANTHROPIC_SMALL_FAST_MODEL", &model);
                    env_set(&mut env, "ANTHROPIC_DEFAULT_HAIKU_MODEL", &model);
                }
            }
            for (k, v) in &kv {
                if let Some(var) = k.strip_prefix("env_") {
                    env_set(&mut env, var, v);
                }
            }
            let nonempty = |s: Option<String>| s.filter(|s| !s.is_empty());
            Some((
                name,
                Section {
                    env,
                    model: nonempty(Some(model)),
                    description: nonempty(get("description")),
                    color: nonempty(get("color")),
                },
            ))
        })
        .collect()
}

/// **Every preset**: the builtins, then the config's own, each config section *merged* over the builtin of the same
/// name (env key by key, unset fields falling through), as cctabs' `listBackendSpecs` does. `config_label` names
/// the config file in a user-defined preset's default description.
pub fn presets(config_toml: Option<&str>, config_label: &str) -> Vec<Preset> {
    let sections = config_toml.map(parse_sections).unwrap_or_default();
    let mut out = builtin_presets();
    for (name, s) in sections {
        let slot = match out.iter().position(|p| p.name == name) {
            Some(i) => i,
            None => {
                out.push(Preset {
                    name: name.clone(),
                    env: Env::new(),
                    model: String::new(),
                    description: Some(format!("User-defined preset ({config_label})")),
                    color: None,
                    builtin: false,
                });
                out.len() - 1
            }
        };
        let p = &mut out[slot];
        for (k, v) in &s.env {
            env_set(&mut p.env, k, v);
        }
        if let Some(m) = s.model {
            p.model = m;
        }
        if s.description.is_some() {
            p.description = s.description;
        }
        if s.color.is_some() {
            p.color = s.color;
        }
    }
    out
}

/// What kind of place a session would run in.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "kebab-case")]
pub enum PlaceKind {
    /// A Claude account (the person's own, or a `~/.claude-<name>` folder), on Anthropic's API.
    ClaudeAccount,
    /// The Codex CLI.
    Codex,
    /// Claude Code against a model running on this computer's Ollama.
    OllamaLocal,
    /// Claude Code against an Ollama Cloud model, through this computer's Ollama.
    OllamaCloud,
    /// Claude Code against some other Anthropic-compatible endpoint.
    OtherEndpoint,
}

/// Which program runs in the place.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "kebab-case")]
pub enum Engine {
    Claude,
    Codex,
}

/// **One place to run a session**, enough for a menu row and for a launch.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Place {
    /// Stable id: `claude:<account>`, `codex`, or `preset:<name>`.
    pub id: String,
    pub kind: PlaceKind,
    pub engine: Engine,
    /// The account name (`default` for the person's own) for a Claude account; the preset name otherwise.
    pub name: String,
    /// The cctabs preset that launches it (`cctabs new -b <preset>`), when there is one.
    pub preset: Option<String>,
    /// The Claude config folder its sessions are filed under, when it is not the default.
    pub config_dir: Option<PathBuf>,
    /// The env to start it with (without `CCTABS_ACTIVE_BACKEND`, which cctabs adds).
    pub env: Env,
    /// `--model`, when set.
    pub model: Option<String>,
    pub description: Option<String>,
    pub color: Option<String>,
    /// Whether it can be used now: signed in, for an account or Codex; the model installed, for Ollama when the
    /// caller passed the installed list; `None` when not known.
    pub ready: Option<bool>,
    /// The account's email, when signed in.
    pub email: Option<String>,
    /// A Claude account signed in to a team that gave it no Claude Code seat ([`accounts::SignIn::no_seat`]): shown
    /// ("No Claude Code seat on its team"), never `ready`, never offered for a move.
    pub no_seat: bool,
}

/// The model names in Ollama's `GET /api/tags` answer (`{"models":[{"name":"…"},…]}`). Empty for anything else.
pub fn ollama_models_from_tags(json: &str) -> Vec<String> {
    serde_json::from_str::<serde_json::Value>(json)
        .ok()
        .and_then(|v| v.get("models")?.as_array().cloned())
        .unwrap_or_default()
        .iter()
        .filter_map(|m| {
            m.get("name")
                .or_else(|| m.get("model"))?
                .as_str()
                .map(str::to_string)
        })
        .collect()
}

fn ollama_has(installed: &[String], model: &str) -> bool {
    // Ollama names an untagged model `<name>:latest`.
    let want = if model.contains(':') {
        model.to_string()
    } else {
        format!("{model}:latest")
    };
    installed.iter().any(|m| *m == want || m == model)
}

fn is_cloud_model(model: &str) -> bool {
    model.ends_with(":cloud") || model.ends_with("-cloud")
}

fn is_local_host(url: &str) -> bool {
    let rest = url.split_once("://").map(|(_, r)| r).unwrap_or(url);
    let host = rest.split(['/', ':']).next().unwrap_or("");
    matches!(host, "localhost" | "127.0.0.1" | "[::1]" | "0.0.0.0")
}

/// What to look at when listing places.
#[derive(Debug, Clone)]
pub struct PlacesInput<'a> {
    pub home: &'a Path,
    /// cctabs' config text, when the file exists.
    pub config_toml: Option<&'a str>,
    /// Shown in a user-defined preset's description.
    pub config_label: &'a str,
    /// `CODEX_HOME`, when set (else `<home>/.codex`).
    pub codex_home: Option<&'a Path>,
    /// The models this computer's Ollama has (from [`ollama_models_from_tags`]); `None` when Ollama was not asked,
    /// `Some(&[])` when it is not running.
    pub ollama_models: Option<&'a [String]>,
    /// Keep the presets that only route through a logging proxy (`*-tee`, port 11500). Off for a menu.
    pub include_debug: bool,
}

/// **Every place a session could run on this computer**, in menu order: the person's own Claude account, the other
/// Claude accounts (`~/.claude-<name>`, then folders only a preset names), Codex when it is installed, then the
/// model presets (local Ollama, Ollama Cloud, other endpoints).
///
/// An account folder and a preset that points at it are one place, named by the account and carrying the preset.
/// `anthropic` is the person's own account. A preset with no `ANTHROPIC_BASE_URL` and no config folder is a variant of
/// the own account (a model choice) and is listed as an endpoint place only when it sets a model.
pub fn places(input: &PlacesInput) -> Vec<Place> {
    let home = input.home;
    let all = presets(input.config_toml, input.config_label);
    let norm = |p: &Path| p.components().collect::<PathBuf>();
    let preset_dir = |p: &Preset| {
        env_get(&p.env, "CLAUDE_CONFIG_DIR")
            .filter(|d| !d.is_empty())
            .map(PathBuf::from)
    };
    let preset_for = |dir: &Path| {
        all.iter()
            .find(|p| preset_dir(p).is_some_and(|d| norm(&d) == norm(dir)))
    };

    let mut out = Vec::new();
    let mut used_presets: Vec<String> = vec!["anthropic".into()];

    let account_place = |name: String, dir: Option<PathBuf>, preset: Option<&Preset>| {
        let sign = accounts::account_signed_in(home, dir.as_deref());
        Place {
            id: format!("claude:{name}"),
            kind: PlaceKind::ClaudeAccount,
            engine: Engine::Claude,
            name,
            preset: preset.map(|p| p.name.clone()),
            env: match (preset, &dir) {
                (Some(p), _) => p.env.clone(),
                (None, Some(d)) => {
                    vec![("CLAUDE_CONFIG_DIR".into(), d.to_string_lossy().into_owned())]
                }
                (None, None) => Env::new(),
            },
            model: preset.map(|p| p.model.clone()).filter(|m| !m.is_empty()),
            description: preset.and_then(|p| p.description.clone()),
            color: preset.and_then(|p| p.color.clone()),
            config_dir: dir,
            ready: Some(sign.signed_in && !sign.no_seat()),
            no_seat: sign.no_seat(),
            email: sign.email,
        }
    };

    // The person's own account.
    out.push(account_place(accounts::DEFAULT_ACCOUNT.into(), None, None));
    // Every ~/.claude-<name> account, with the preset that points at it.
    for a in accounts::accounts_in(home) {
        let dir = home.join(format!(".claude-{}", a.name));
        let preset = preset_for(&dir);
        if let Some(p) = preset {
            used_presets.push(p.name.clone());
        }
        out.push(account_place(a.name, Some(dir), preset));
    }
    // Presets that name a config folder outside ~/.claude-* (`cctabs account add x --config-dir /elsewhere`).
    for p in &all {
        if used_presets.contains(&p.name) {
            continue;
        }
        let Some(dir) = preset_dir(p) else { continue };
        if norm(&dir) == norm(&home.join(".claude")) {
            continue;
        }
        if env_get(&p.env, "ANTHROPIC_BASE_URL").is_some_and(|b| !b.is_empty()) {
            continue; // an endpoint preset that also keeps its own folder: listed below
        }
        used_presets.push(p.name.clone());
        out.push(account_place(p.name.clone(), Some(dir), Some(p)));
    }

    // Codex.
    let codex_home = input
        .codex_home
        .map(Path::to_path_buf)
        .unwrap_or_else(|| home.join(".codex"));
    if codex_home.is_dir() {
        out.push(Place {
            id: "codex".into(),
            kind: PlaceKind::Codex,
            engine: Engine::Codex,
            name: "codex".into(),
            preset: None,
            config_dir: input.codex_home.map(Path::to_path_buf),
            env: input
                .codex_home
                .map(|d| vec![("CODEX_HOME".to_string(), d.to_string_lossy().into_owned())])
                .unwrap_or_default(),
            model: None,
            description: Some("Codex CLI".into()),
            color: None,
            ready: Some(codex_home.join("auth.json").is_file()),
            email: None,
            no_seat: false,
        });
    }

    // Model presets.
    let mut endpoint_places: Vec<Place> = Vec::new();
    for p in &all {
        if used_presets.contains(&p.name) {
            continue;
        }
        let base = env_get(&p.env, "ANTHROPIC_BASE_URL").filter(|b| !b.is_empty());
        if base.is_none() && p.model.is_empty() {
            continue;
        }
        let debug = base.is_some_and(|b| b.starts_with(OLLAMA_TEE)) || p.name.ends_with("-tee");
        if debug && !input.include_debug {
            continue;
        }
        let ollama = base.is_some_and(is_local_host);
        let kind = match (ollama, is_cloud_model(&p.model)) {
            (true, true) => PlaceKind::OllamaCloud,
            (true, false) => PlaceKind::OllamaLocal,
            (false, _) => PlaceKind::OtherEndpoint,
        };
        let ready = match (ollama, input.ollama_models) {
            (true, Some(installed)) => Some(ollama_has(installed, &p.model)),
            _ => None,
        };
        let dir = preset_dir(p);
        endpoint_places.push(Place {
            id: format!("preset:{}", p.name),
            kind,
            engine: Engine::Claude,
            name: p.name.clone(),
            preset: Some(p.name.clone()),
            config_dir: dir,
            env: p.env.clone(),
            model: Some(p.model.clone()).filter(|m| !m.is_empty()),
            description: p.description.clone(),
            color: p.color.clone(),
            ready,
            email: None,
            no_seat: false,
        });
    }
    let rank = |k: PlaceKind| match k {
        PlaceKind::OllamaLocal => 0,
        PlaceKind::OllamaCloud => 1,
        _ => 2,
    };
    endpoint_places.sort_by_key(|p| rank(p.kind)); // stable: keeps preset order within a kind
    out.extend(endpoint_places);
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn write(path: &Path, text: &str) {
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(path, text).unwrap();
    }

    #[test]
    fn a_config_section_is_merged_over_its_builtin_not_replacing_it() {
        let ps = presets(Some("[backends.kimi]\ncolor = \"blue\"\n"), "cfg");
        let kimi = ps.iter().find(|p| p.name == "kimi").unwrap();
        assert_eq!(kimi.color.as_deref(), Some("blue"));
        assert_eq!(kimi.model, "kimi-k2.6:cloud");
        assert_eq!(env_get(&kimi.env, "ANTHROPIC_BASE_URL"), Some(OLLAMA_LOCAL));
    }

    #[test]
    fn base_url_expands_to_the_ollama_env_and_env_keys_win_in_order() {
        let cfg = "# c\n[claude]\nx = \"1\"\n[backends.mine]\nmodel = \"m:1\"\nbase_url = \"http://h:1\"\nenv_ANTHROPIC_AUTH_TOKEN = \"t\"\nenv_FOO = \"bar\"\ncount = 3\n";
        let ps = presets(Some(cfg), "cfg");
        let mine = ps.last().unwrap();
        assert_eq!(mine.name, "mine");
        assert!(!mine.builtin);
        assert_eq!(
            mine.description.as_deref(),
            Some("User-defined preset (cfg)")
        );
        let keys: Vec<&str> = mine.env.iter().map(|(k, _)| k.as_str()).collect();
        assert_eq!(
            keys,
            [
                "ANTHROPIC_BASE_URL",
                "ANTHROPIC_AUTH_TOKEN",
                "ANTHROPIC_API_KEY",
                "ANTHROPIC_SMALL_FAST_MODEL",
                "ANTHROPIC_DEFAULT_HAIKU_MODEL",
                "FOO"
            ]
        );
        assert_eq!(env_get(&mine.env, "ANTHROPIC_AUTH_TOKEN"), Some("t"));
        assert!(!ps.iter().any(|p| p.name == "claude"));
    }

    #[test]
    fn ollama_tags_are_read_and_untagged_models_mean_latest() {
        let tags = r#"{"models":[{"name":"gpt-oss:20b","size":1},{"name":"llama3.1:latest"},{"model":"kimi-k2.6:cloud"}]}"#;
        let m = ollama_models_from_tags(tags);
        assert_eq!(m, ["gpt-oss:20b", "llama3.1:latest", "kimi-k2.6:cloud"]);
        assert!(ollama_has(&m, "llama3.1"));
        assert!(!ollama_has(&m, "qwen3-coder:30b"));
        assert!(ollama_models_from_tags("not json").is_empty());
    }

    #[test]
    fn places_lists_accounts_once_with_their_preset_then_codex_then_models() {
        let home = tempfile::tempdir().unwrap();
        let h = home.path();
        write(
            &h.join(".claude.json"),
            r#"{"oauthAccount":{"emailAddress":"own@example.org"}}"#,
        );
        write(
            &h.join(".claude-work/.claude.json"),
            r#"{"oauthAccount":{"emailAddress":"w@example.org"}}"#,
        );
        std::fs::create_dir_all(h.join(".claude-spare")).unwrap();
        write(&h.join(".codex/auth.json"), "{}");
        let elsewhere = h.join("elsewhere");
        let cfg = format!(
            "[backends.work]\nenv_CLAUDE_CONFIG_DIR = \"{}\"\ncolor = \"red\"\n[backends.client]\nenv_CLAUDE_CONFIG_DIR = \"{}\"\n[backends.remote]\nmodel = \"x\"\nbase_url = \"https://api.example.org\"\n",
            h.join(".claude-work").display(),
            elsewhere.display()
        );
        let installed = vec!["gpt-oss:20b".to_string()];
        let ps = places(&PlacesInput {
            home: h,
            config_toml: Some(&cfg),
            config_label: "cfg",
            codex_home: None,
            ollama_models: Some(&installed),
            include_debug: false,
        });
        let ids: Vec<&str> = ps.iter().map(|p| p.id.as_str()).collect();
        assert_eq!(
            ids,
            [
                "claude:default",
                "claude:spare",
                "claude:work",
                "claude:client",
                "codex",
                "preset:qwen-local",
                "preset:qwen-next-local",
                "preset:gpt-oss",
                "preset:llama",
                "preset:gemma-local",
                "preset:kimi",
                "preset:qwen-cloud",
                "preset:gemma-cloud",
                "preset:remote",
            ]
        );
        let own = &ps[0];
        assert_eq!(
            (own.ready, own.email.as_deref()),
            (Some(true), Some("own@example.org"))
        );
        assert_eq!(ps[1].ready, Some(false), "spare has no sign-in");
        let work = &ps[2];
        assert_eq!(
            (work.preset.as_deref(), work.color.as_deref()),
            (Some("work"), Some("red"))
        );
        assert_eq!(ps[3].config_dir.as_deref(), Some(elsewhere.as_path()));
        assert_eq!(ps[4].ready, Some(true));
        assert!(ps.iter().all(|p| !p.no_seat));
        // Signed in to a team that gave it no seat: listed, never ready.
        write(
            &h.join(".claude-spare/.claude.json"),
            r#"{"oauthAccount":{"emailAddress":"s@example.org","seatTier":"unassigned"}}"#,
        );
        let again = places(&PlacesInput {
            home: h,
            config_toml: Some(&cfg),
            config_label: "cfg",
            codex_home: None,
            ollama_models: Some(&installed),
            include_debug: false,
        });
        let spare = again.iter().find(|p| p.id == "claude:spare").unwrap();
        assert_eq!((spare.ready, spare.no_seat), (Some(false), true));
        let gpt = ps.iter().find(|p| p.id == "preset:gpt-oss").unwrap();
        assert_eq!((gpt.kind, gpt.ready), (PlaceKind::OllamaLocal, Some(true)));
        let qwen = ps.iter().find(|p| p.id == "preset:qwen-local").unwrap();
        assert_eq!(qwen.ready, Some(false));
        let kimi = ps.iter().find(|p| p.id == "preset:kimi").unwrap();
        assert_eq!(kimi.kind, PlaceKind::OllamaCloud);
        let remote = ps.last().unwrap();
        assert_eq!(
            (remote.kind, remote.ready),
            (PlaceKind::OtherEndpoint, None)
        );
    }

    #[test]
    fn debug_presets_only_on_request_and_no_codex_without_its_folder() {
        let home = tempfile::tempdir().unwrap();
        let ps = places(&PlacesInput {
            home: home.path(),
            config_toml: None,
            config_label: "cfg",
            codex_home: None,
            ollama_models: None,
            include_debug: true,
        });
        assert!(ps.iter().any(|p| p.id == "preset:kimi-tee"));
        assert!(!ps.iter().any(|p| p.id == "codex"));
        assert_eq!(
            ps.iter().find(|p| p.id == "preset:llama").unwrap().ready,
            None,
            "Ollama not asked"
        );
    }
}
