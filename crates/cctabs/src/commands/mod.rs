//! One file per command, ported from `src/commands/*.ts`.
#![allow(dead_code)]

pub mod account;
pub mod backends;
pub mod close;
pub mod color;
pub mod config_cmd;
pub mod doctor;
pub mod export_cmd;
pub mod fork;
pub mod import_cmd;
pub mod install_tabby_plugin;
pub mod key;
pub mod list;
pub mod manifest;
pub mod new;
pub mod profile_copy;
pub mod rename;
pub mod restart_tabby;
pub mod restart;
pub mod restore;
pub mod resume;
pub mod scrollback;
pub mod send;
pub mod sessions;
pub mod sort;
pub mod suspend;
pub mod transcript;
pub mod whoami;

use crate::cli::Command;

/// Every command under the name it is typed as, in gunshi's help order (`src/commands/index.ts`).
/// Filled in as the commands are ported: each command file exports `pub const COMMAND: Command`.
pub fn registry() -> Vec<(&'static str, Command)> {
    vec![
        ("whoami", whoami::COMMAND),
        ("scrollback", scrollback::COMMAND),
        ("key", key::COMMAND),
        ("config", config_cmd::COMMAND),
        ("backends", backends::COMMAND),
        ("account", account::COMMAND),
        ("doctor", doctor::COMMAND),
        ("sort", sort::COMMAND),
        ("color", color::COMMAND),
    ]
}
