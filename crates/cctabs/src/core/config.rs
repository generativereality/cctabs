//! Port of `src/core/config.ts`: `~/.config/cctabs/config.toml`.

use std::collections::BTreeMap;
use std::fs;
use std::path::PathBuf;

use crate::types::{Config, Defaults, FlagsSection};

/// The user's home folder (`HOME`, or `USERPROFILE` on Windows).
pub fn home_dir() -> PathBuf {
    std::env::var_os("HOME")
        .filter(|v| !v.is_empty())
        .or_else(|| std::env::var_os("USERPROFILE"))
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from("."))
}

pub fn config_path() -> PathBuf {
    home_dir().join(".config").join("cctabs").join("config.toml")
}

/// Lets a tab be switched to Bypass Permissions mode. The first `claude` that gets it asks the person, once, to accept
/// that mode, on a screen whose cursor starts on "No, exit" and which cctabs never answers.
const ALLOW_BYPASS: &str = "--allow-dangerously-skip-permissions";

/// Has the person accepted Bypass Permissions mode in Claude Code on this computer? Claude Code records it in
/// `settings.json` (`skipDangerousModePermissionPrompt`), and older versions in `.claude.json`
/// (`bypassPermissionsModeAccepted`).
fn bypass_accepted(settings_json: &str, claude_json: &str) -> bool {
    let on = |text: &str, key: &str| {
        serde_json::from_str::<serde_json::Value>(text).ok().and_then(|v| v.get(key)?.as_bool()).unwrap_or(false)
    };
    on(settings_json, "skipDangerousModePermissionPrompt") || on(claude_json, "bypassPermissionsModeAccepted")
}

fn bypass_accepted_here() -> bool {
    let read = |p: PathBuf| fs::read_to_string(p).unwrap_or_default();
    let (dir, state) = match std::env::var_os("CLAUDE_CONFIG_DIR").filter(|v| !v.is_empty()).map(PathBuf::from) {
        Some(d) => (d.clone(), d.join(".claude.json")),
        None => (home_dir().join(".claude"), home_dir().join(".claude.json")),
    };
    bypass_accepted(&read(dir.join("settings.json")), &read(state))
}

/// The `claude` flags when the config file sets none. Someone who has never accepted Bypass Permissions mode gets no
/// flag: with it, their very first `cctabs new` stopped on that question and the prompt was never delivered. Someone
/// who has accepted it keeps what cctabs has always done.
fn default_claude_flags(bypass_accepted: bool) -> Vec<String> {
    if bypass_accepted {
        vec![ALLOW_BYPASS.into()]
    } else {
        vec![]
    }
}

pub fn default_config() -> Config {
    Config {
        claude: FlagsSection { flags: vec![] },
        codex: FlagsSection { flags: vec![] },
        defaults: Defaults { workspace: String::new(), prefix: String::new(), color: String::new(), background: false },
    }
}

pub const DEFAULT_CONFIG_FILE: &str = r##"# cctabs configuration
# https://cctabs.com

[claude]
# Extra flags passed to every `claude` invocation, for example
# flags = ["--model", "sonnet"]
# Left out, cctabs adds only --allow-dangerously-skip-permissions, and only if you
# have already accepted Bypass Permissions mode in Claude Code.

[codex]
# Extra flags passed to every `codex` launch (`cctabs new … --engine codex`).
flags = []

[defaults]
# Default workspace to open new sessions in. Inert on Tabby, which has no
# workspace concept — kept for config compatibility.
# workspace = ""

# Prefix prepended to every new tab title AND `claude --name` (the claude.ai
# remote-control session name) minted by `new`/`resume`/`fork`. Use it to
# disambiguate this machine's sessions when several machines share one
# remote-control list, e.g. "mbp18-". Empty (no prefix) by default.
# prefix = ""

# Colour for every tab opened by `new`/`resume`/`fork`. One of blue, green,
# orange, purple, red, yellow, none — or a hex value like "#0275d8". A
# `[backends.<name>] color` overrides this for tabs launched under that preset,
# and `--color` overrides both. Empty (uncoloured) by default.
# color = ""

# Keep the tab you ran `cctabs new`/`fork` from in front, instead of switching
# to the new tab. `--background` / `--foreground` override it per command.
# background = false
"##;

/// A value in cctabs' small TOML subset.
#[derive(Debug, Clone, PartialEq)]
pub enum TomlValue {
    Str(String),
    List(Vec<String>),
    Bool(bool),
}

/// cctabs' TOML subset: `[section]`, `key = "str"`, `key = ["a", "b"]`, `key = true|false`. Anything else is skipped.
pub fn parse_toml(text: &str) -> BTreeMap<String, BTreeMap<String, TomlValue>> {
    let mut result: BTreeMap<String, BTreeMap<String, TomlValue>> = BTreeMap::new();
    let mut section: Option<String> = None;
    let quoted = regex::Regex::new(r#""([^"]*)""#).unwrap();
    for raw in text.split('\n') {
        let line = raw.trim();
        if line.is_empty() || line.starts_with('#') {
            continue;
        }
        if line.starts_with('[') && line.ends_with(']') {
            let name = line[1..line.len() - 1].trim().to_string();
            result.entry(name.clone()).or_default();
            section = Some(name);
            continue;
        }
        let Some(sec) = &section else { continue };
        let Some((raw_key, rest)) = line.split_once('=') else { continue };
        let key = raw_key.trim().to_string();
        let val = rest.trim();
        let value = if val.starts_with('[') {
            TomlValue::List(quoted.captures_iter(val).map(|c| c[1].to_string()).collect())
        } else if val.len() >= 2 && val.starts_with('"') && val.ends_with('"') {
            TomlValue::Str(val[1..val.len() - 1].to_string())
        } else if val == "true" || val == "false" {
            TomlValue::Bool(val == "true")
        } else {
            continue;
        };
        result.entry(sec.clone()).or_default().insert(key, value);
    }
    result
}

pub fn load_config() -> Config {
    let mut config = default_config();
    let text = fs::read_to_string(config_path()).unwrap_or_default();
    let parsed = parse_toml(&text);
    config.claude.flags = match parsed.get("claude").and_then(|s| s.get("flags")) {
        Some(TomlValue::List(f)) => f.clone(),
        _ => default_claude_flags(bypass_accepted_here()),
    };
    if let Some(TomlValue::List(f)) = parsed.get("codex").and_then(|s| s.get("flags")) {
        config.codex.flags = f.clone();
    }
    if let Some(d) = parsed.get("defaults") {
        if let Some(TomlValue::Str(s)) = d.get("workspace") {
            config.defaults.workspace = s.clone();
        }
        if let Some(TomlValue::Str(s)) = d.get("prefix") {
            config.defaults.prefix = s.clone();
        }
        if let Some(TomlValue::Str(s)) = d.get("color") {
            config.defaults.color = s.clone();
        }
        if let Some(TomlValue::Bool(b)) = d.get("background") {
            config.defaults.background = *b;
        }
    }
    config
}

/// Prepend the configured prefix to a freshly-minted name. Idempotent.
pub fn apply_prefix(name: &str, prefix: &str) -> String {
    if prefix.is_empty() || name.starts_with(prefix) {
        name.to_string()
    } else {
        format!("{prefix}{name}")
    }
}

/// Should `new`/`fork` keep the caller's tab in front? An explicit flag wins, then `[defaults] background`.
pub fn keep_caller_in_front(background: bool, foreground: bool, config: &Config) -> bool {
    if foreground {
        return false;
    }
    if background {
        return true;
    }
    config.defaults.background
}

pub fn ensure_config_exists() -> PathBuf {
    let p = config_path();
    if !p.exists() {
        if let Some(dir) = p.parent() {
            let _ = fs::create_dir_all(dir);
        }
        let _ = fs::write(&p, DEFAULT_CONFIG_FILE);
    }
    p
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_the_subset() {
        let t = parse_toml("[claude]\nflags = [\"--a\", \"--b\"]\n[defaults]\nprefix = \"mbp-\"\nbackground = true\nbad = 3\n");
        assert_eq!(t["claude"]["flags"], TomlValue::List(vec!["--a".into(), "--b".into()]));
        assert_eq!(t["defaults"]["prefix"], TomlValue::Str("mbp-".into()));
        assert_eq!(t["defaults"]["background"], TomlValue::Bool(true));
        assert!(!t["defaults"].contains_key("bad"));
    }

    #[test]
    fn someone_who_never_accepted_bypass_mode_gets_no_flag_that_asks_about_it() {
        assert!(!bypass_accepted("", ""));
        assert!(!bypass_accepted("{}", r#"{"hasCompletedOnboarding":true}"#));
        assert!(!bypass_accepted(r#"{"skipDangerousModePermissionPrompt":false}"#, "not json"));
        assert!(default_claude_flags(false).is_empty());
    }

    #[test]
    fn someone_who_accepted_it_keeps_the_flag() {
        assert!(bypass_accepted(r#"{"skipDangerousModePermissionPrompt":true}"#, ""));
        assert!(bypass_accepted("", r#"{"bypassPermissionsModeAccepted":true}"#));
        assert_eq!(default_claude_flags(true), ["--allow-dangerously-skip-permissions"]);
    }

    #[test]
    fn the_config_file_cctabs_writes_leaves_the_claude_flags_to_the_default() {
        let t = parse_toml(DEFAULT_CONFIG_FILE);
        assert!(!t["claude"].contains_key("flags"));
        assert_eq!(t["codex"]["flags"], TomlValue::List(vec![]));
    }

    #[test]
    fn prefix_is_idempotent() {
        assert_eq!(apply_prefix("auth", "mbp18-"), "mbp18-auth");
        assert_eq!(apply_prefix("mbp18-auth", "mbp18-"), "mbp18-auth");
        assert_eq!(apply_prefix("auth", ""), "auth");
    }
}
