//! Port of `src/commands/list.ts`: list all workspaces, tabs and blocks. Also typed as `ls`.

use crate::cli::{Command, Ctx};
use crate::commands::backends::pad_end;
use crate::core::adapter::require_adapter;
use crate::core::claude_procs::read_process_table;
use crate::core::codex_sessions::read_codex_sessions;
use crate::core::context_usage::{context_by_tab, context_of_session, format_context};
use crate::core::session::js_slice;
use crate::core::suspend_ops::suspended_tabs_in;

pub const COMMAND: Command = Command { name: "list", description: "List all workspaces, tabs, and blocks", args: &[], run };

fn run(_ctx: &Ctx) -> anyhow::Result<()> {
    let adapter = require_adapter();
    let data = adapter.get_all_data()?;
    let (tabs_by_id, tab_names) = (&data.tabs_by_id, &data.tab_names);
    let current_block = adapter.current_block_id()?;
    let current_tab = adapter.current_tab_id()?;
    let current_ws = adapter.current_workspace_id()?;
    let proc_rows = read_process_table();
    let codex_sessions = read_codex_sessions(None);
    let mut context = context_by_tab(&data, proc_rows.as_deref(), &codex_sessions);
    // A suspended tab has no process to ask, but its registry names the session.
    for (tab_id, susp) in suspended_tabs_in(adapter.as_ref(), &data, proc_rows.as_deref()) {
        if susp.record.session_id.is_empty() {
            continue;
        }
        if let Some(u) = context_of_session(&susp.record.session_id, susp.record.engine.map(|e| e.as_str()), &codex_sessions) {
            context.insert(tab_id, u);
        }
    }

    for wsp in &data.workspaces {
        let ws = &wsp.workspacedata;
        let no_window = if wsp.windowid.is_empty() { "  (no window)" } else { "" };
        let ws_marker = if ws.oid == current_ws { "  ◄ current" } else { no_window };
        println!("Workspace: {}  [{}]{ws_marker}", ws.name, js_slice(&ws.oid, 8));
        println!();

        let tab_ids: Vec<&String> = ws.tabids.iter().filter(|t| tabs_by_id.contains_key(*t)).collect();
        if tab_ids.is_empty() {
            println!("  (no open tabs)");
            println!();
            continue;
        }

        for tab_id in tab_ids {
            let tab_name = tab_names.get(tab_id).cloned().unwrap_or_else(|| js_slice(tab_id, 8));
            let cur = if *tab_id == current_tab { "  ◄" } else { "" };
            let ctx = context.get(tab_id).map(|u| format!("  {}", format_context(u))).unwrap_or_default();
            println!("  Tab  \"{tab_name}\"  [{}]{ctx}{cur}", js_slice(tab_id, 8));
            for b in tabs_by_id.get(tab_id).map(|v| v.as_slice()).unwrap_or(&[]) {
                let here = if b.blockid == current_block { "  ◄ here" } else { "" };
                let cwd = b.meta_get("cmd:cwd").unwrap_or("");
                let cwd = if cwd.is_empty() { String::new() } else { format!("  {cwd}") };
                println!("    {}  {}{cwd}{here}", pad_end(&b.view, 8), js_slice(&b.blockid, 8));
            }
            println!();
        }
    }
    Ok(())
}
