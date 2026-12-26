//! Port of `src/types/index.ts`: the shapes every part of cctabs passes around.

use std::collections::HashMap;

use serde::{Deserialize, Serialize};

/// One terminal pane. A tab holds one or more.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Block {
    pub blockid: String,
    pub tabid: String,
    pub view: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub meta: Option<HashMap<String, String>>,
    /// PID of the process in this terminal, when the backend can report one. `None` means either "no process" or
    /// "this backend doesn't report pids", so callers must tell the two apart before acting on it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pid: Option<u32>,
    /// The tab's own shell, when the backend advertises `stable-pid`. Lives exactly as long as the tab's shell does.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub shell_pid: Option<u32>,
    /// Whether the program in it runs on this computer; `None` when the terminal doesn't say. A Tabby tab connected
    /// over SSH, telnet or a serial port is `Some(false)`, and never has a pid.
    #[serde(default)]
    pub runs_here: Option<bool>,
    /// The tab's header colour. `None` = the backend doesn't report colours; `Some(None)` = no colour set.
    #[serde(default, skip_serializing_if = "Option::is_none", with = "double_option")]
    pub color: Option<Option<String>>,
}

impl Block {
    /// `meta[key]`, if any.
    pub fn meta_get(&self, key: &str) -> Option<&str> {
        self.meta.as_ref().and_then(|m| m.get(key)).map(|s| s.as_str())
    }
}

mod double_option {
    use serde::{Deserialize, Deserializer, Serialize, Serializer};
    pub fn serialize<S: Serializer>(v: &Option<Option<String>>, s: S) -> Result<S::Ok, S::Error> {
        v.serialize(s)
    }
    pub fn deserialize<'de, D: Deserializer<'de>>(d: D) -> Result<Option<Option<String>>, D::Error> {
        Ok(Some(Option::<String>::deserialize(d)?))
    }
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct WorkspaceData {
    pub oid: String,
    pub name: String,
    pub tabids: Vec<String>,
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct Workspace {
    pub workspacedata: WorkspaceData,
    pub windowid: String,
}

/// Everything a terminal reports in one read: blocks, tabs, workspaces, names.
/// `tabs_by_id` keeps insertion order in `tab_order` (TS `Map` iteration order matters for listings).
#[derive(Debug, Clone, Default)]
pub struct AllData {
    pub blocks: Vec<Block>,
    pub tabs_by_id: HashMap<String, Vec<Block>>,
    /// The tab ids in the order the TS `Map` would iterate them (first seen first).
    pub tab_order: Vec<String>,
    pub workspaces: Vec<Workspace>,
    pub tab_names: HashMap<String, String>,
}

/// See `src/types/index.ts`: `active` a turn is in flight; `idle` Claude waits for input; `terminal` a shell prompt;
/// `unreadable` no output could be read (says nothing about liveness); `suspended` a cctabs placeholder, concluded
/// only from a positive signal; `gone` the tab is still there with its last screen, but its program has ended.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum SessionStatus {
    Active,
    Idle,
    Terminal,
    Unreadable,
    Suspended,
    Gone,
}

impl SessionStatus {
    pub fn as_str(&self) -> &'static str {
        match self {
            SessionStatus::Active => "active",
            SessionStatus::Idle => "idle",
            SessionStatus::Terminal => "terminal",
            SessionStatus::Unreadable => "unreadable",
            SessionStatus::Suspended => "suspended",
            SessionStatus::Gone => "gone",
        }
    }
}

/// A permission mode cctabs is willing to hand back to `claude --permission-mode`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum PermissionMode {
    #[serde(rename = "acceptEdits")]
    AcceptEdits,
    #[serde(rename = "auto")]
    Auto,
    #[serde(rename = "bypassPermissions")]
    BypassPermissions,
    #[serde(rename = "manual")]
    Manual,
    #[serde(rename = "plan")]
    Plan,
}

impl PermissionMode {
    pub fn as_str(&self) -> &'static str {
        match self {
            PermissionMode::AcceptEdits => "acceptEdits",
            PermissionMode::Auto => "auto",
            PermissionMode::BypassPermissions => "bypassPermissions",
            PermissionMode::Manual => "manual",
            PermissionMode::Plan => "plan",
        }
    }
    pub fn parse(s: &str) -> Option<Self> {
        Some(match s {
            "acceptEdits" => PermissionMode::AcceptEdits,
            "auto" => PermissionMode::Auto,
            "bypassPermissions" => PermissionMode::BypassPermissions,
            "manual" => PermissionMode::Manual,
            "plan" => PermissionMode::Plan,
            _ => return None,
        })
    }
}

/// `~/.config/cctabs/config.toml`, see `core::config`.
#[derive(Debug, Clone, PartialEq)]
pub struct Config {
    pub claude: FlagsSection,
    pub codex: FlagsSection,
    pub defaults: Defaults,
}

#[derive(Debug, Clone, Default, PartialEq)]
pub struct FlagsSection {
    pub flags: Vec<String>,
}

#[derive(Debug, Clone, Default, PartialEq)]
pub struct Defaults {
    pub workspace: String,
    /// Prepended to every freshly-minted tab title AND `claude --name`.
    pub prefix: String,
    /// Colour for every tab minted by `new`/`resume`/`fork` when no `--color` and no preset colour.
    pub color: String,
    /// Keep the calling tab in front when `new`/`fork` open a tab from inside one.
    pub background: bool,
}
