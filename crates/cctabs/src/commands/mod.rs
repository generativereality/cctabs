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
pub mod loops;
pub mod manifest;
pub mod move_cmd;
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
        ("sessions", sessions::COMMAND),
        ("list", list::COMMAND),
        ("ls", list::COMMAND),
        ("new", new::COMMAND),
        ("resume", resume::COMMAND),
        ("fork", fork::COMMAND),
        ("close", close::COMMAND),
        ("rename", rename::COMMAND),
        ("color", color::COMMAND),
        ("whoami", whoami::COMMAND),
        ("scrollback", scrollback::COMMAND),
        ("transcript", transcript::COMMAND),
        // `findings` reads better at a call site that is asking "what did that tab work out?".
        ("findings", transcript::COMMAND),
        ("send", send::COMMAND),
        ("key", key::COMMAND),
        ("config", config_cmd::COMMAND),
        ("restore", restore::COMMAND),
        ("manifest", manifest::COMMAND),
        ("restart", restart::COMMAND),
        ("move", move_cmd::COMMAND),
        ("restart-app", restart_tabby::RESTART_APP),
        ("restart-tabby", restart_tabby::RESTART_TABBY),
        ("prepare-reboot", restart_tabby::PREPARE_REBOOT),
        ("restart-app-worker", restart_tabby::RESTART_APP_WORKER),
        ("restart-tabby-worker", restart_tabby::RESTART_TABBY_WORKER),
        ("backends", backends::COMMAND),
        ("account", account::COMMAND),
        ("doctor", doctor::COMMAND),
        ("install-tabby-plugin", install_tabby_plugin::COMMAND),
        ("export", export_cmd::COMMAND),
        ("import", import_cmd::COMMAND),
        ("profile-copy", profile_copy::COMMAND),
        ("sort", sort::COMMAND),
        ("suspend", suspend::SUSPEND),
        ("wake", suspend::WAKE),
    ]
}
