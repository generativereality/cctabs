//! Port of `src/core/adapter.ts`: the shared shape every terminal backend presents to the commands layer. New methods
//! should be added here first, then implemented in each adapter.
//!
//! The Block / Workspace shape it speaks is baked into the commands layer. Each Tabby tab maps to a single Block with
//! `view = "term"`; Orca and Herdr map one pane to one Block.
//!
//! The TS interface's optional members (`openTabDirect?`, `inputDraft?`, …) are trait methods whose default answer is
//! `None`, "this backend does not implement it". Where a caller asked `if (adapter.inputDraft)` without calling it,
//! it asks [`TerminalAdapter::implements`] with an [`AdapterMethod`].
//!
//! Async in TS, blocking here (rule 4). Every TS method that could throw returns `anyhow::Result`.

use std::collections::{HashMap, HashSet};

use anyhow::Result;
use serde::Serialize;

use crate::core::herdr::HerdrAdapter;
use crate::core::herdr_app::HerdrAppAdapter;
use crate::core::input_draft::DraftState;
use crate::core::orca::OrcaAdapter;
use crate::core::tabby::TabbyAdapter;
use crate::core::terminal::{print_unsupported_terminal_error, print_wave_withdrawn_error, resolve_terminal, KnownTerminal};
use crate::types::{AllData, Block, SessionStatus, Workspace, WorkspaceData};

/// What a backend-native prompt delivery (see `submit_prompt`) observed.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct PromptDelivery {
    /// The backend took the input. False means nothing usable was typed.
    pub accepted: bool,
    /// The agent started (or queued) a turn for it: the prompt was submitted.
    pub submitted: bool,
    /// The backend could watch for submission at all; when false, `submitted` is a guess.
    pub observed: bool,
    /// One line for messages: the stages the backend reported, and any warning.
    pub detail: String,
}

/// A tab a backend just opened.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NewBlock {
    pub block_id: String,
    pub tab_id: String,
}

/// One answer of `resolve_workspace`.
#[derive(Debug, Clone, PartialEq)]
pub struct WorkspaceMatch {
    pub data: WorkspaceData,
    pub window_id: String,
}

/// What `open_tab_direct` launches.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct OpenTabOpts {
    pub cwd: String,
    pub title: String,
    pub command: String,
    pub args: Vec<String>,
    /// Insert the new tab right after the currently-active tab, not at the end.
    pub after_active: bool,
    /// Tab colour to apply as part of the create, so the tab never renders uncoloured first. `None` = not asked for
    /// (the field is left out of the request); `Some(None)` = clear. Only send this when the backend advertises
    /// `tab-color` — a backend without it drops the field silently.
    pub color: Option<Option<String>>,
    /// Keep the CALLING tab in front: once the new tab's process is running, select the caller again. Needs
    /// `tab-focus`; without it the new tab stays in front, with one warning. Not for batch opens (restore): a focus
    /// change between two creates can starve the next tab of the focus it starts on.
    pub background: bool,
    /// The workspace to open it in, by name, made when there is none. `None`: the backend's own choice. Only the Herdr
    /// adapters look at it.
    pub workspace: Option<String>,
}

/// The optional members of the TS interface, for [`TerminalAdapter::implements`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum AdapterMethod {
    OpenTabDirect,
    ReorderTabs,
    SetTabColor,
    BackendCapabilities,
    InputDraft,
    ConfirmDraft,
    ScreenText,
    SubmitPrompt,
}

pub trait TerminalAdapter: Send + Sync {
    // -- bulk reads / lifecycle --
    fn get_all_data(&self) -> Result<AllData>;
    fn close_socket(&self);
    /// The tab list. An error is "could not read", never "no tabs".
    fn blocks_list(&self) -> Result<Vec<Block>>;

    // -- per-block reads --
    /// The last `last_n` lines (TS default 50). `""` when unreadable.
    fn scrollback(&self, block_id: &str, last_n: usize) -> String;
    /// TS defaults: `attempts = 3`, `interval_ms = 500`.
    fn confirm_scrollback_empty(&self, block_id: &str, attempts: u32, interval_ms: u64) -> bool;
    fn detect_session_status(&self, block_id: &str) -> Result<SessionStatus>;

    // -- mutations --
    fn delete_block(&self, block_id: &str) -> Result<()>;
    fn new_tab(&self, focus_window_id: Option<&str>) -> Result<bool>;
    /// TS default `timeout_ms = 15_000`.
    fn wait_for_new_block(&self, before_ids: &HashSet<String>, timeout_ms: u64) -> Result<Option<NewBlock>>;
    fn rename_tab(&self, tab_id: &str, name: &str) -> Result<()>;
    /// What the backend answered (JSON; `Null` for nothing).
    fn send_input(&self, block_id: &str, text: &str) -> Result<serde_json::Value>;

    /// Which optional methods this adapter has: the TS `if (adapter.inputDraft)` check.
    fn implements(&self, _method: AdapterMethod) -> bool {
        false
    }

    /// Optional fast path: create a tab that launches `command args` in `cwd` with `title` already set, and return the
    /// new tab's ids *directly* — no `new_tab()` + `wait_for_new_block()` polling and no separate `rename_tab()`.
    ///
    /// CONCURRENCY: only safe to call in parallel when the backend advertises `spawn-waits-for-pty` via
    /// `backend_capabilities()`. Otherwise the backend makes each new tab the active one as it spawns, and a terminal
    /// tab only starts its command once it first becomes active — fire N in parallel and the ones that lose activation
    /// before their frontend attaches never spawn a process at all. Without that capability, create serially with a
    /// settle gap.
    ///
    /// `None`: not supported by this backend.
    fn open_tab_direct(&self, _opts: &OpenTabOpts) -> Option<Result<NewBlock>> {
        None
    }

    /// Reorder the tab bar to match `order` (tab ids); unlisted tabs keep order and sort after. `None`: not supported.
    fn reorder_tabs(&self, _order: &[String]) -> Option<Result<()>> {
        None
    }

    /// Set an existing tab's colour, or clear it with `None`. Guard calls with the `tab-color` capability: an older
    /// backend has no such route, so an unguarded call fails the command over a cosmetic change. `None`: not supported.
    fn set_tab_color(&self, _tab_id: &str, _color: Option<&str>) -> Option<Result<()>> {
        None
    }

    /// Capability tokens advertised by the backend, for feature detection. `None` (no notion of capabilities) must be
    /// treated as "none".
    ///
    /// Users routinely run a CLI that is newer than the terminal-side plugin it talks to, so behaviour that depends on
    /// a backend fix has to be probed, not assumed.
    ///
    /// Known tokens:
    ///   `spawn-waits-for-pty` — open_tab_direct serialises concurrent creates and only resolves once the new tab's
    ///     process is actually running, making parallel spawning safe.
    ///   `tab-color` — tabs carry a colour: open_tab_direct accepts one, set_tab_color changes it, and blocks_list
    ///     reports it.
    ///   `stable-pid` — blocks_list reports each tab's `shell_pid`, and current_tab_id() matches on it. Without it the
    ///     only pid on offer is a spawn-time snapshot that is usually dead (see Block.shell_pid).
    fn backend_capabilities(&self) -> Option<Vec<String>> {
        None
    }

    /// Whether a tab this terminal reports without any pid has no process. True for Tabby with `stable-pid`, which asks
    /// each tab's own pty; elsewhere a missing pid can just mean the terminal didn't say.
    fn missing_pid_means_no_process(&self) -> bool {
        false
    }

    /// Start the tabs the terminal lists but has not started since it was opened, and return their names. With `dry`,
    /// only name them. `None`: this terminal has no such tabs.
    fn load_tabs(&self, _dry: bool) -> Option<Result<Vec<String>>> {
        None
    }

    /// What is in a Claude input box in this block right now, read from the screen (see core/input_draft.rs).
    /// `Unknown` when the backend can't see the screen — an older plugin without the `screen` capability, or a tab
    /// whose frontend never attached — which callers must treat as "no evidence", not as "empty". `None`: not
    /// supported.
    fn input_draft(&self, _block_id: &str) -> Option<DraftState> {
        None
    }

    /// A second look at a `Draft` that input_draft read, for a backend whose screen can't show dimming and so can't
    /// tell Claude's dim prompt suggestion from typed text (Orca). Only called by the draft guard, just before cctabs
    /// types into the box anyway, so it may touch the box as long as it leaves it as it found it. Returns the
    /// corrected state. `None`: not supported.
    fn confirm_draft(&self, _block_id: &str, _draft: &DraftState) -> Option<Result<DraftState>> {
        None
    }

    /// The block's visible screen as text, one line per row — the CURRENT render only. `Some(None)` when the backend
    /// can't show it (no `screen` capability, or a tab whose frontend never attached); callers then fall back to
    /// scrollback. `None`: not supported.
    fn screen_text(&self, _block_id: &str) -> Option<Option<String>> {
        None
    }

    /// Deliver `text` as a submitted prompt through the backend's own agent-aware path, which knows the agent in the
    /// tab and reports whether the turn started (Orca's `terminal send --enter`). Replaces cctabs' paste-fingerprint
    /// and Enter-retry loop when present.
    ///
    /// `Ok(None)` when the backend cannot do this for this tab — it does not recognise an agent there — BEFORE
    /// anything is typed, so the caller can fall back to keystrokes. `None`: not supported.
    fn submit_prompt(&self, _block_id: &str, _text: &str, _wait_sec: Option<u64>) -> Option<Result<Option<PromptDelivery>>> {
        None
    }

    // -- query helpers (pure data manipulation) --
    /// `tab_ids` are the keys of the TS `tabsById` map, in its order (`AllData.tab_order`). `exact` is
    /// `TabMatchOptions.exact`.
    fn resolve_tab(&self, query: &str, tab_ids: &[String], tab_names: &HashMap<String, String>, exact: bool) -> Result<Vec<String>>;
    fn resolve_block(&self, query: &str, blocks: &[Block]) -> Vec<Block>;
    fn resolve_workspace(&self, workspaces: &[Workspace], query: &str) -> Vec<WorkspaceMatch>;

    // -- current-context helpers ("which tab am I running in?") --
    /// Tab the cctabs process is currently running in, or `""` if unknown.
    fn current_tab_id(&self) -> Result<String>;
    /// Block the cctabs process is currently running in, or `""` if unknown. On Tabby this is the same as
    /// current_tab_id (1:1 tab↔block mapping).
    fn current_block_id(&self) -> Result<String>;
    /// Workspace the cctabs process is currently running in, or `""` if unknown.
    fn current_workspace_id(&self) -> Result<String>;
}

/// The adapter for the running terminal, or `None` when there isn't one.
///
/// For commands that must still answer when cctabs has no terminal to talk to — `whoami` is the case: a plain
/// terminal, an SSH hop or CI has no tab, and "unknown" is a real answer there rather than an error. Everything else
/// wants `require_adapter()` and its self-documenting exit.
pub fn optional_adapter() -> Option<Box<dyn TerminalAdapter>> {
    match resolve_terminal() {
        KnownTerminal::Tabby => Some(Box::new(TabbyAdapter::new())),
        KnownTerminal::Orca => Some(Box::new(OrcaAdapter::new())),
        KnownTerminal::Herdr => Some(Box::new(HerdrAdapter::new())),
        KnownTerminal::HerdrApp => Some(Box::new(HerdrAppAdapter::new())),
        _ => None,
    }
}

/// Returns the adapter that matches the running terminal. Exits with a clear error message if none is supported.
pub fn require_adapter() -> Box<dyn TerminalAdapter> {
    // resolve_terminal() (not detect_terminal()) so an SSH session whose TERM_PROGRAM is empty still resolves to Tabby
    // when the plugin answers on this host — the probe only runs in the otherwise-unknown case.
    let terminal = resolve_terminal();
    match terminal {
        KnownTerminal::Tabby => Box::new(TabbyAdapter::new()),
        KnownTerminal::Orca => Box::new(OrcaAdapter::new()),
        KnownTerminal::Herdr => Box::new(HerdrAdapter::new()),
        KnownTerminal::HerdrApp => Box::new(HerdrAppAdapter::new()),
        KnownTerminal::Wave => {
            print_wave_withdrawn_error();
            std::process::exit(1)
        }
        other => {
            print_unsupported_terminal_error(other);
            std::process::exit(1)
        }
    }
}

/// For test doubles: fills in every required method but `blocks_list` and `send_input` with `unimplemented!()`, so a
/// fake only writes the members its test touches (the TS tests' `{ … } as unknown as TerminalAdapter`).
#[cfg(test)]
macro_rules! required_stubs {
    () => {
        fn get_all_data(&self) -> anyhow::Result<crate::types::AllData> { unimplemented!() }
        fn close_socket(&self) {}
        fn scrollback(&self, _: &str, _: usize) -> String { unimplemented!() }
        fn confirm_scrollback_empty(&self, _: &str, _: u32, _: u64) -> bool { unimplemented!() }
        fn detect_session_status(&self, _: &str) -> anyhow::Result<crate::types::SessionStatus> { unimplemented!() }
        fn delete_block(&self, _: &str) -> anyhow::Result<()> { unimplemented!() }
        fn new_tab(&self, _: Option<&str>) -> anyhow::Result<bool> { unimplemented!() }
        fn wait_for_new_block(&self, _: &std::collections::HashSet<String>, _: u64) -> anyhow::Result<Option<crate::core::adapter::NewBlock>> { unimplemented!() }
        fn rename_tab(&self, _: &str, _: &str) -> anyhow::Result<()> { unimplemented!() }
        fn resolve_tab(&self, _: &str, _: &[String], _: &std::collections::HashMap<String, String>, _: bool) -> anyhow::Result<Vec<String>> { unimplemented!() }
        fn resolve_block(&self, _: &str, _: &[crate::types::Block]) -> Vec<crate::types::Block> { unimplemented!() }
        fn resolve_workspace(&self, _: &[crate::types::Workspace], _: &str) -> Vec<crate::core::adapter::WorkspaceMatch> { unimplemented!() }
        fn current_tab_id(&self) -> anyhow::Result<String> { unimplemented!() }
        fn current_block_id(&self) -> anyhow::Result<String> { unimplemented!() }
        fn current_workspace_id(&self) -> anyhow::Result<String> { unimplemented!() }
    };
}
#[cfg(test)]
pub(crate) use required_stubs;
