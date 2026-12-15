//! Port of `src/core/tab-target.ts`: resolve a user-typed target to a block, plus what we know about its tab.
//!
//! The TS `tabsById` Map is passed as the map plus its iteration order (`AllData.tab_order`), since
//! `TerminalAdapter::resolve_tab` takes the order. No TS test file exists for this module.

use std::collections::HashMap;

use anyhow::Result;

use crate::core::adapter::TerminalAdapter;
use crate::types::Block;

/// A resolved send/read target: the terminal block to talk to, plus whatever we know about the tab it belongs to.
///
/// The tab fields are what separates this from a bare block id. `transcript` needs the tab's NAME and CWD to find the
/// Claude session running in it — a block id says nothing about which conversation is inside — and those two are
/// exactly what `resolve_tab_session` takes. They're absent when the query only matched a block, which is the honest
/// answer: a block that isn't in a tab we can name has no session we can resolve.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct TabTarget {
    pub block_id: String,
    pub tab_id: Option<String>,
    pub name: Option<String>,
    pub cwd: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TabTargetResult {
    Ok(TabTarget),
    /// `lines` are the candidate list printed under `message` for an ambiguous query.
    Err { message: String, lines: Option<Vec<String>> },
}

fn short8(s: &str) -> String {
    s.chars().take(8).collect()
}

/// Resolve a user-typed target — tab name, tab id prefix, or block id prefix — the one way, for every command that
/// takes one.
///
/// `send`, `scrollback` and `transcript` each carried a verbatim copy of this (tab first, block as fallback, same two
/// ambiguity messages), which is three places for the resolution order to drift. The order matters: tab names are
/// what a human types and what `cctabs sessions` prints, so a name that is also a block-id prefix must still resolve
/// to the tab.
pub fn resolve_tab_target(
    adapter: &dyn TerminalAdapter,
    query: &str,
    tabs_by_id: &HashMap<String, Vec<Block>>,
    tab_order: &[String],
    tab_names: &HashMap<String, String>,
) -> Result<TabTargetResult> {
    let tab_matches = adapter.resolve_tab(query, tab_order, tab_names, false)?;
    // JS template literal of a missing name prints "undefined".
    let name_of = |tid: &str| tab_names.get(tid).cloned().unwrap_or_else(|| "undefined".to_string());

    if tab_matches.len() > 1 {
        return Ok(TabTargetResult::Err {
            message: format!("Multiple tabs match '{query}':"),
            lines: Some(tab_matches.iter().map(|tid| format!("  \"{}\"  [{}]", name_of(tid), short8(tid))).collect()),
        });
    }

    if tab_matches.len() == 1 {
        let tab_id = &tab_matches[0];
        let blocks: Vec<&Block> = tabs_by_id.get(tab_id).map(|v| v.iter().filter(|b| b.view == "term").collect()).unwrap_or_default();
        let Some(first) = blocks.first() else {
            return Ok(TabTargetResult::Err { message: format!("Tab \"{}\" has no terminal block", name_of(tab_id)), lines: None });
        };
        return Ok(TabTargetResult::Ok(TabTarget {
            block_id: first.blockid.clone(),
            tab_id: Some(tab_id.clone()),
            name: Some(tab_names.get(tab_id).cloned().unwrap_or_else(|| short8(tab_id))),
            cwd: first.meta_get("cmd:cwd").map(String::from),
        }));
    }

    let block_matches = adapter.resolve_block(query, &adapter.blocks_list()?);
    if block_matches.is_empty() {
        return Ok(TabTargetResult::Err {
            message: format!(
                "No tab or block matching '{query}' (tabs in workspaces with no open window are not visible — open that workspace first)"
            ),
            lines: None,
        });
    }
    if block_matches.len() > 1 {
        return Ok(TabTargetResult::Err {
            message: format!("Multiple blocks match '{query}':"),
            lines: Some(block_matches.iter().map(|b| format!("  {}", b.blockid)).collect()),
        });
    }

    let b = &block_matches[0];
    Ok(TabTargetResult::Ok(TabTarget {
        block_id: b.blockid.clone(),
        tab_id: Some(b.tabid.clone()),
        name: None,
        cwd: b.meta_get("cmd:cwd").map(String::from),
    }))
}
