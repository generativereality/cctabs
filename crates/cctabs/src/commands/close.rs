//! Port of `src/commands/close.ts`: close a tab by name or ID prefix.

use crate::cli::{Arg, Command, Ctx};
use crate::core::adapter::require_adapter;
use crate::core::claude_procs::read_process_table;
use crate::core::session::js_slice;
use crate::core::suspend::remove_record;
use crate::core::suspend_ops::suspended_tabs_in;
use crate::core::tab_exit::wait_for_tab_exit;
use crate::log;

pub const COMMAND: Command = Command {
    name: "close",
    description: "Close a tab by name or ID prefix",
    args: &[Arg::positional("tab", "Tab name or ID prefix")],
    run,
};

fn run(ctx: &Ctx) -> anyhow::Result<()> {
    let query = ctx.pos(1).unwrap_or("");
    if query.is_empty() {
        log::fail("Tab name or ID is required");
    }
    let adapter = require_adapter();
    let data = adapter.get_all_data()?;
    let (tabs_by_id, tab_names) = (&data.tabs_by_id, &data.tab_names);
    let matches = adapter.resolve_tab(query, &data.tab_order, tab_names, false)?;
    if matches.is_empty() {
        log::fail(format!(
            "No tab matching '{query}' (tabs in workspaces with no open window are not visible — open that workspace first)"
        ));
    }
    if matches.len() > 1 {
        log::error(format!("Multiple tabs match '{query}':"));
        for tid in &matches {
            log::log(format!("  \"{}\"  [{}]", tab_names.get(tid).map(|s| s.as_str()).unwrap_or("undefined"), js_slice(tid, 8)));
        }
        std::process::exit(1);
    }
    let tab_id = &matches[0];
    let name = tab_names.get(tab_id).cloned().unwrap_or_else(|| js_slice(tab_id, 8));
    // Closing a suspended tab is putting that session down, not moving it: forget it, or a later tab that happens to
    // take the name would inherit it.
    let susp = suspended_tabs_in(adapter.as_ref(), &data, read_process_table().as_deref()).remove(tab_id);
    let blocks = tabs_by_id.get(tab_id).cloned().unwrap_or_default();
    for b in &blocks {
        adapter.delete_block(&b.blockid)?;
    }
    if let Some(s) = susp.filter(|s| !s.record.session_id.is_empty()) {
        remove_record(&s.record.session_id, None);
    }
    // The close request returning is not the tab being gone: Orca answers at once and drops the pane ~1.5s later
    // (measured), so a `list` right after still showed it. Wait for the tab and its shell, as fleet commands do.
    let shell_pid = blocks.first().and_then(|b| b.shell_pid);
    let exit = wait_for_tab_exit(adapter.as_ref(), tab_id, shell_pid, 10_000, 250);
    adapter.close_socket();
    let short = js_slice(tab_id, 8);
    if !exit.tab_gone {
        log::warn(format!("Asked to close \"{name}\" [{short}], but it is still in the tab list after 10s."));
    } else if !exit.process_gone {
        let pid = shell_pid.map(|p| p.to_string()).unwrap_or_else(|| "undefined".into());
        log::warn(format!("Closed \"{name}\" [{short}], but its shell (pid {pid}) is still running."));
    } else {
        log::success(format!("Closed \"{name}\" [{short}]"));
    }
    Ok(())
}
