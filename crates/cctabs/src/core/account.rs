//! Port of `src/core/account.ts`: adding another Claude account as a backend preset — `cctabs account add`.
//!
//! An account is just its own CLAUDE_CONFIG_DIR, signed in once with Claude's normal login. Claude Code keys its
//! macOS Keychain entry by that dir (`Claude Code-credentials-<sha256(dir)[0:8]>`, read from 2.1.311's own source on
//! 2026-10-27), so a login there does not touch yours, and the two run side by side. No token is minted, pasted or
//! stored: the preset holds a path.
//!
//! Older advice (and older cctabs docs) said the Keychain entry was global and minted a `claude setup-token` for each
//! account instead. Presets written that way keep working: CLAUDE_CODE_OAUTH_TOKEN still wins over the Keychain.
//!
//! The name rule and the account folder are cctabs-core's `accounts` (same words; `rust-core.test.ts` compared them
//! on every name).

use std::fs;
use std::path::{Path, PathBuf};

use cctabs_core::backends::Env;

use crate::core::config::{config_path, home_dir};

/// A preset name is a TOML table key and part of a directory name. `None` when the name is fine.
pub fn account_name_problem(name: Option<&str>) -> Option<String> {
    cctabs_core::accounts::account_name_problem(name)
}

/// Where the account's own Claude config dir goes: `~/.claude-<name>`.
pub fn default_account_config_dir(name: &str) -> PathBuf {
    cctabs_core::accounts::default_account_config_dir(&home_dir(), name)
}

/// Is there already a `[backends.<name>]` table in this config text?
pub fn has_preset_section(config_text: &str, name: &str) -> bool {
    let want = format!("[backends.{name}]");
    config_text.split('\n').any(|l| l.trim() == want)
}

/// The preset's TOML table: a name and a config dir, nothing secret.
pub fn account_preset_block(name: &str, config_dir: &str) -> String {
    [
        format!("[backends.{name}]"),
        format!("description = \"Claude account: {name} (cctabs account add)\""),
        format!("env_CLAUDE_CONFIG_DIR = \"{config_dir}\""),
        String::new(),
    ]
    .join("\n")
}

/// Config text with the block appended after a blank line.
pub fn append_preset(config_text: &str, block: &str) -> String {
    if config_text.is_empty() {
        return block.to_string();
    }
    let base = if config_text.ends_with('\n') { config_text.to_string() } else { format!("{config_text}\n") };
    format!("{base}\n{block}")
}

/// Write the preset into the config file (`path`, default cctabs' own), never over one of the same name.
pub fn write_account_preset(name: &str, config_dir: &str, path: Option<&Path>) -> anyhow::Result<()> {
    let default = config_path();
    let path = path.unwrap_or(&default);
    let text = if path.exists() { fs::read_to_string(path)? } else { String::new() };
    if has_preset_section(&text, name) {
        anyhow::bail!("[backends.{name}] already exists in {}", path.display());
    }
    if let Some(dir) = path.parent() {
        fs::create_dir_all(dir)?;
    }
    fs::write(path, append_preset(&text, &account_preset_block(name, config_dir)))?;
    Ok(())
}

/// Is this preset another Claude account rather than another model provider? It has its own config dir and still
/// talks to Anthropic.
pub fn is_account_preset(env: &Env) -> bool {
    let get = |k: &str| cctabs_core::backends::env_get(env, k).filter(|v| !v.is_empty());
    get("CLAUDE_CONFIG_DIR").is_some() && get("ANTHROPIC_BASE_URL").is_none()
}

/// What `claude auth status --json` says about a login, as far as we use it.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct AuthStatus {
    pub logged_in: bool,
    pub email: Option<String>,
    pub auth_method: Option<String>,
}

pub fn parse_auth_status(stdout: &str) -> Option<AuthStatus> {
    let v: serde_json::Value = serde_json::from_str(stdout.trim()).ok()?;
    // `JSON.parse('null').loggedIn` threw, which the TS caught as "not readable".
    if v.is_null() {
        return None;
    }
    let s = |k: &str| v.get(k).and_then(|x| x.as_str()).map(String::from);
    Some(AuthStatus {
        logged_in: v.get("loggedIn") == Some(&serde_json::Value::Bool(true)),
        email: s("email"),
        auth_method: s("authMethod"),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn env(pairs: &[(&str, &str)]) -> Env {
        pairs.iter().map(|(k, v)| (k.to_string(), v.to_string())).collect()
    }

    #[test]
    fn accepts_a_plain_preset_name() {
        assert_eq!(account_name_problem(Some("client-x")), None);
    }

    #[test]
    fn refuses_names_that_would_break_the_toml_table_or_the_directory() {
        for bad in ["Client X", "a.b", "-x", "x/y", ""] {
            assert!(account_name_problem(Some(bad)).is_some(), "{bad}");
        }
        assert!(account_name_problem(None).unwrap().contains("required"));
    }

    #[test]
    fn refuses_the_default_accounts_own_preset_name() {
        assert!(account_name_problem(Some("anthropic")).unwrap().contains("your own account"));
    }

    // rust-core.test.ts compared the crate and the TS on these names; these are the TS answers.
    #[test]
    fn same_rule_as_the_ts_on_every_name() {
        let ok = ["client-x", "gapfinder", "0x"];
        let bad = ["Client X", "a.b", "-x", "x/y", "../x", "anthropic", "default", "x_y", "ÅÄÖ"];
        for n in ok {
            assert_eq!(account_name_problem(Some(n)), None, "{n}");
        }
        for n in bad {
            assert!(account_name_problem(Some(n)).is_some(), "{n}");
        }
        assert_eq!(account_name_problem(Some(&"a".repeat(40))), None);
        assert!(account_name_problem(Some(&"a".repeat(41))).is_some());
        assert_eq!(
            account_name_problem(Some("Client X")).unwrap(),
            "\"Client X\" can't be an account name: use lower-case letters, digits and dashes (e.g. client-x)."
        );
    }

    #[test]
    fn puts_an_account_in_home_dot_claude_name() {
        assert_eq!(default_account_config_dir("client-x"), home_dir().join(".claude-client-x"));
    }

    #[test]
    fn writes_the_env_the_backend_loader_reads() {
        let block = account_preset_block("client-x", "/Users/me/.claude-client-x");
        assert!(block.contains("[backends.client-x]"));
        assert!(block.contains("env_CLAUDE_CONFIG_DIR = \"/Users/me/.claude-client-x\""));
    }

    // The login lives in the config dir's own Keychain entry, so nothing secret goes into config.toml.
    #[test]
    fn holds_no_token() {
        assert!(!account_preset_block("client-x", "/tmp/c").contains("TOKEN"));
    }

    #[test]
    fn finds_an_existing_table_and_appends_after_a_blank_line() {
        assert!(has_preset_section("[claude]\n[backends.client-x]\nx = \"1\"\n", "client-x"));
        assert!(!has_preset_section("[backends.client-xy]\n", "client-x"));
        assert_eq!(append_preset("[claude]\nflags = []", "B\n"), "[claude]\nflags = []\n\nB\n");
    }

    #[test]
    fn appends_the_preset_after_what_is_there() {
        let dir = tempfile::Builder::new().prefix("cctabs-account-").tempdir().unwrap();
        let path = dir.path().join("config.toml");
        fs::write(&path, "[claude]\nflags = []\n").unwrap();
        write_account_preset("client-x", "/tmp/c", Some(&path)).unwrap();
        let text = fs::read_to_string(&path).unwrap();
        assert!(text.contains("[backends.client-x]"));
        assert!(text.starts_with("[claude]\n"));
    }

    #[test]
    fn never_overwrites_a_preset_of_the_same_name() {
        let dir = tempfile::Builder::new().prefix("cctabs-account-").tempdir().unwrap();
        let path = dir.path().join("config.toml");
        write_account_preset("client-x", "/tmp/c", Some(&path)).unwrap();
        let e = write_account_preset("client-x", "/tmp/c", Some(&path)).unwrap_err();
        assert!(e.to_string().contains("already exists"));
    }

    #[test]
    fn is_a_config_dir_that_still_talks_to_anthropic() {
        assert!(is_account_preset(&env(&[("CLAUDE_CONFIG_DIR", "/tmp/c")])));
        assert!(is_account_preset(&env(&[("CLAUDE_CONFIG_DIR", "/tmp/c"), ("CLAUDE_CODE_OAUTH_TOKEN", "x")])));
        assert!(!is_account_preset(&env(&[("ANTHROPIC_BASE_URL", "http://localhost:11434")])));
        assert!(!is_account_preset(&env(&[])));
    }

    #[test]
    fn reads_claude_auth_status_json() {
        assert_eq!(
            parse_auth_status(r#"{"loggedIn":true,"email":"me@x.io","authMethod":"claude.ai"}"#),
            Some(AuthStatus { logged_in: true, email: Some("me@x.io".into()), auth_method: Some("claude.ai".into()) })
        );
        assert_eq!(parse_auth_status("not json"), None);
    }
}
