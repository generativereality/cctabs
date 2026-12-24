//! Which account a conversation in Claude's own folder belongs to, on a machine where Orca manages several.
//!
//! Orca points `CLAUDE_CONFIG_DIR` at the account selected in its picker, in every pane it opens. Those account homes
//! link `projects` to `~/.claude/projects`, so a conversation from the system default account and one from a managed
//! account sit in the same folder, and relaunching one without naming its account continues it on whichever account
//! happens to be selected at that moment. The transcript says whose it is (`session-owner`), so that is what decides.

use std::path::Path;
use std::sync::Mutex;

use serde_json::Value;

use crate::core::backends::{launch_env_for, LaunchEnv};
use crate::core::config::home_dir;
use crate::core::config_dirs::ConfigDirScope;
use crate::core::terminal::{detect_terminal, KnownTerminal};
use crate::core::transcript::locate_transcript_file;

/// An account, by the ids Claude Code records. `org` tells one person's personal plan from their team's.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AccountIds {
    pub account: String,
    pub org: Option<String>,
}

/// One account Orca manages.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ManagedAccount {
    pub ids: AccountIds,
    /// Its `CLAUDE_CONFIG_DIR`.
    pub home: String,
}

fn ids_of(v: &Value) -> Option<AccountIds> {
    let s = |k: &str| v.get(k).and_then(Value::as_str).filter(|s| !s.is_empty()).map(String::from);
    Some(AccountIds { account: s("accountUuid")?, org: s("organizationUuid") })
}

/// The account a transcript last named as its owner. Pure.
pub fn owner_in(transcript: &str) -> Option<AccountIds> {
    transcript
        .lines()
        .rev()
        .filter(|l| l.contains("\"session-owner\""))
        .filter_map(|l| serde_json::from_str::<Value>(l).ok())
        .find(|v| v.get("type").and_then(Value::as_str) == Some("session-owner"))
        .and_then(|v| ids_of(&v))
}

/// The account signed in in a Claude state file (`.claude.json`): ids only, no login is read.
fn account_in(state_file: &Path) -> Option<AccountIds> {
    let text = std::fs::read_to_string(state_file).ok()?;
    let v: Value = serde_json::from_str(text.trim_start_matches('\u{feff}')).ok()?;
    ids_of(v.get("oauthAccount")?)
}

fn same(a: &AccountIds, b: &AccountIds) -> bool {
    a.account == b.account && (a.org.is_none() || b.org.is_none() || a.org == b.org)
}

/// The `CLAUDE_CONFIG_DIR` to continue `owner`'s conversation with: `""` (unset) for the system default account, a
/// managed account's home, or `None` when nothing here is signed in as that account. Pure.
pub fn config_dir_for(owner: &AccountIds, default: Option<&AccountIds>, managed: &[ManagedAccount]) -> Option<String> {
    if default.is_some_and(|d| same(d, owner)) {
        return Some(String::new());
    }
    managed.iter().find(|m| same(&m.ids, owner)).map(|m| m.home.clone())
}

static MANAGED: Mutex<Option<Vec<ManagedAccount>>> = Mutex::new(None);

/// Orca's managed Claude accounts, asked once per command. Empty when there are none or this Orca can't say.
fn managed_accounts() -> Vec<ManagedAccount> {
    let mut cached = MANAGED.lock().unwrap_or_else(|e| e.into_inner());
    if let Some(m) = cached.as_ref() {
        return m.clone();
    }
    let found: Vec<ManagedAccount> = crate::core::orca::managed_claude_homes()
        .into_iter()
        .filter_map(|home| Some(ManagedAccount { ids: account_in(&Path::new(&home).join(".claude.json"))?, home }))
        .collect();
    *cached = Some(found.clone());
    found
}

/// [`launch_env_for`] for continuing one particular conversation: in Orca, one with no account of its own on record
/// (no preset, Claude's own folder) goes back to the account that owns it instead of the one selected in Orca.
pub fn launch_env_for_session(backend: Option<&str>, config_dir: Option<&str>, session_id: Option<&str>) -> LaunchEnv {
    let launch = launch_env_for(backend, config_dir);
    if launch != LaunchEnv::default() || detect_terminal() != KnownTerminal::Orca {
        return launch;
    }
    let Some(id) = session_id.filter(|s| !s.is_empty()) else { return launch };
    let managed = managed_accounts();
    if managed.is_empty() {
        return launch;
    }
    let owner = locate_transcript_file(id, &ConfigDirScope::All)
        .ok()
        .flatten()
        .and_then(|t| std::fs::read(t.file).ok())
        .and_then(|b| owner_in(&String::from_utf8_lossy(&b)));
    let default = account_in(&home_dir().join(".claude.json"));
    match owner.as_ref().and_then(|o| config_dir_for(o, default.as_ref(), &managed)) {
        Some(dir) => LaunchEnv { env: Some(vec![("CLAUDE_CONFIG_DIR".into(), dir)]), model: None },
        None => {
            let short: String = id.chars().take(8).collect();
            crate::log::warn(format!(
                "Can't tell which account {short}… belongs to: it opens on the one selected in Orca. Name one with -b."
            ));
            launch
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ids(a: &str, o: Option<&str>) -> AccountIds {
        AccountIds { account: a.into(), org: o.map(Into::into) }
    }
    fn managed(a: &str, o: Option<&str>, home: &str) -> ManagedAccount {
        ManagedAccount { ids: ids(a, o), home: home.into() }
    }

    #[test]
    fn reads_the_last_owner_a_transcript_names() {
        let t = concat!(
            "{\"type\":\"session-owner\",\"accountUuid\":\"a1\",\"organizationUuid\":\"o1\"}\n",
            "{\"type\":\"user\",\"message\":{\"content\":\"what is a \\\"session-owner\\\"?\"}}\n",
            "{\"type\":\"session-owner\",\"accountUuid\":\"a2\",\"organizationUuid\":\"o2\"}\n",
            "{\"type\":\"user\",\"message\":{\"content\":\"\\\"session-owner\\\"\"}}\n",
        );
        assert_eq!(owner_in(t), Some(ids("a2", Some("o2"))));
        assert_eq!(owner_in("{\"type\":\"user\"}\nnot json \"session-owner\"\n"), None);
    }

    #[test]
    fn the_system_default_account_unsets_the_folder_and_a_managed_one_names_its_home() {
        let default = ids("a1", Some("o1"));
        let m = [managed("a2", Some("o2"), "/orca/2/home")];
        assert_eq!(config_dir_for(&default, Some(&default), &m).as_deref(), Some(""));
        assert_eq!(config_dir_for(&ids("a2", Some("o2")), Some(&default), &m).as_deref(), Some("/orca/2/home"));
        assert_eq!(config_dir_for(&ids("a3", None), Some(&default), &m), None);
        assert_eq!(config_dir_for(&ids("a1", None), None, &m), None);
    }

    #[test]
    fn one_persons_two_organisations_are_two_accounts() {
        let default = ids("a1", Some("personal"));
        let m = [managed("a1", Some("team"), "/orca/team/home")];
        assert_eq!(config_dir_for(&ids("a1", Some("team")), Some(&default), &m).as_deref(), Some("/orca/team/home"));
        assert_eq!(config_dir_for(&ids("a1", Some("personal")), Some(&default), &m).as_deref(), Some(""));
    }
}
