//! Port of `src/core/tab-agent.ts`: which agent a tab is running, Claude or Codex.

use crate::core::adapter::TerminalAdapter;
use crate::core::claude_procs::{match_tabs_to_claude, read_process_table, ProcMatchVia, ProcRow, ProcTab};
use crate::core::codex::{codex_status, Engine};
use crate::core::codex_sessions::{match_codex_tabs, read_codex_sessions, CodexSession};
use crate::core::codex_state::{codex_identities, remember_codex, CodexIdentity};
use crate::core::session_status::classify_terminal_buffer;
use crate::core::suspend_ops::suspended_tabs_in;
use crate::types::{AllData, SessionStatus};

/// What [`tab_agent`] found. `engine` `None` is the TS `'unknown'`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TabAgent {
    pub engine: Option<Engine>,
    /// The Codex session, when it is known for certain.
    pub id: Option<String>,
    pub cwd: String,
}

impl TabAgent {
    /// The TS spelling: `claude`, `codex` or `unknown`.
    pub fn engine_str(&self) -> &'static str {
        self.engine.map(|e| e.as_str()).unwrap_or("unknown")
    }
}

/// [`tab_agent_with`] on the live process table and Codex rollouts.
pub fn tab_agent(adapter: &dyn TerminalAdapter, data: &AllData, tab_id: &str) -> anyhow::Result<TabAgent> {
    let rows = read_process_table();
    tab_agent_with(adapter, data, tab_id, rows.as_deref(), &read_codex_sessions(None))
}

/// A Codex verdict never falls through to a Claude transcript lookup. `rows` is `None` when there is no process table.
pub fn tab_agent_with(
    adapter: &dyn TerminalAdapter,
    data: &AllData,
    tab_id: &str,
    rows: Option<&[ProcRow]>,
    sessions: &[CodexSession],
) -> anyhow::Result<TabAgent> {
    let blocks = data.tabs_by_id.get(tab_id).cloned().unwrap_or_default();
    let b = blocks.iter().find(|b| b.view == "term");
    let name = data.tab_names.get(tab_id).cloned().unwrap_or_default();
    let cwd = b.and_then(|b| b.meta_get("cmd:cwd")).unwrap_or("").to_string();
    let tabs: Vec<ProcTab> = data
        .tab_order
        .iter()
        .filter_map(|id| {
            let term = data.tabs_by_id.get(id)?.iter().find(|b| b.view == "term")?;
            Some(ProcTab {
                tab_id: id.clone(),
                name: data.tab_names.get(id).cloned().unwrap_or_default(),
                cwd: term.meta_get("cmd:cwd").map(str::to_string),
                shell_pid: term.shell_pid,
            })
        })
        .collect();
    let all_rows = rows.unwrap_or(&[]);
    let claude = match_tabs_to_claude(&tabs, all_rows).remove(tab_id);
    if claude.as_ref().is_some_and(|c| c.via == ProcMatchVia::ShellPid) {
        return Ok(TabAgent { engine: Some(Engine::Claude), id: None, cwd });
    }
    if let Some(suspended) = suspended_tabs_in(adapter, data, rows).remove(tab_id).map(|m| m.record) {
        if suspended.engine == Some(Engine::Codex) {
            return Ok(TabAgent { engine: Some(Engine::Codex), id: Some(suspended.session_id), cwd: suspended.dir });
        }
        return Ok(TabAgent { engine: Some(Engine::Claude), id: None, cwd: suspended.dir });
    }
    if let Some(live) = match_codex_tabs(&tabs, all_rows, sessions).remove(tab_id) {
        let dir = [live.proc.cwd.clone().unwrap_or_default(), cwd.clone(), live.session.as_ref().map(|s| s.cwd.clone()).unwrap_or_default()]
            .into_iter()
            .find(|d| !d.is_empty())
            .unwrap_or_default();
        if let Some(id) = live.id.as_deref() {
            remember_codex(
                &CodexIdentity { id: id.to_string(), name, cwd: dir.clone(), tab_id: Some(tab_id.to_string()), pid: Some(live.proc.pid), updated_at: None },
                None,
            )?;
        }
        return Ok(TabAgent { engine: Some(Engine::Codex), id: live.id, cwd: dir });
    }
    let buffer = b.map(|b| adapter.scrollback(&b.blockid, 80)).unwrap_or_default();
    if b.is_some() && codex_status(&buffer).is_some() {
        return Ok(TabAgent { engine: Some(Engine::Codex), id: None, cwd });
    }
    let cached: Vec<CodexIdentity> =
        codex_identities(None).into_iter().filter(|r| r.tab_id.as_deref() == Some(tab_id) && r.name == name).collect();
    if cached.len() == 1 {
        let c = &cached[0];
        return Ok(TabAgent { engine: Some(Engine::Codex), id: Some(c.id.clone()), cwd: c.cwd.clone() });
    }
    if claude.is_some() {
        return Ok(TabAgent { engine: Some(Engine::Claude), id: None, cwd });
    }
    let status = classify_terminal_buffer(&buffer);
    if status == SessionStatus::Active || status == SessionStatus::Idle {
        return Ok(TabAgent { engine: Some(Engine::Claude), id: None, cwd });
    }
    Ok(TabAgent { engine: None, id: None, cwd })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::core::suspend_ops::test_support::{isolate_state, ScreenAdapter};
    use crate::types::Block;
    use std::collections::HashMap;

    fn data(block: Block, name: &str) -> AllData {
        AllData {
            blocks: vec![block.clone()],
            tabs_by_id: HashMap::from([("t".to_string(), vec![block])]),
            tab_order: vec!["t".into()],
            workspaces: vec![],
            tab_names: HashMap::from([("t".to_string(), name.to_string())]),
        }
    }
    fn block(shell_pid: Option<u32>) -> Block {
        Block {
            tabid: "t".into(),
            blockid: "b".into(),
            view: "term".into(),
            shell_pid,
            meta: Some(HashMap::from([("cmd:cwd".to_string(), "/same".to_string())])),
            ..Default::default()
        }
    }

    // From codex-parity.test.ts.
    #[test]
    fn a_codex_screen_with_unresolved_identity_never_falls_through_to_claude_lookup() {
        isolate_state();
        let adapter = ScreenAdapter::scrollback(">_ OpenAI Codex\n› Ask Codex to do anything");
        let r = tab_agent_with(&adapter, &data(block(Some(10)), "same-name"), "t", Some(&[]), &[]).unwrap();
        assert_eq!(r.engine, Some(Engine::Codex));
        assert_eq!(r.id, None);
    }

    #[test]
    fn a_stale_claude_argv_name_cannot_override_the_target_codex_screen_on_an_older_plugin() {
        isolate_state();
        let adapter = ScreenAdapter::scrollback(">_ OpenAI Codex\n› Ask Codex to do anything");
        let rows = [ProcRow { pid: 20, ppid: 1, command: "claude --name reused-name".into(), ..Default::default() }];
        let r = tab_agent_with(&adapter, &data(block(None), "reused-name"), "t", Some(&rows), &[]).unwrap();
        assert_eq!(r.engine, Some(Engine::Codex));
        assert_eq!(r.id, None);
    }
}
