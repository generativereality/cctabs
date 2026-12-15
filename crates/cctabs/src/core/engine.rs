//! Port of `src/core/engine.ts`: which engine (Claude Code or Codex) a new session runs on when none is named.

use std::collections::HashMap;

use crate::core::claude_procs::{ancestors_of, is_claude_command, read_process_table, ProcRow};
use crate::core::codex::{is_codex_command, parse_engine, Engine};

/// The engine of the agent that called cctabs, from the live process table and environment.
pub fn caller_engine() -> Engine {
    let env: HashMap<String, String> = std::env::vars().collect();
    caller_engine_with(read_process_table().as_deref(), std::process::id(), &env)
}

/// Nearest agent wins: a Claude tool beneath Codex is still a Claude caller. Pure.
pub fn caller_engine_with(rows: Option<&[ProcRow]>, self_pid: u32, env: &HashMap<String, String>) -> Engine {
    let rows = rows.unwrap_or(&[]);
    for pid in ancestors_of(self_pid, rows, 64) {
        if let Some(proc) = rows.iter().find(|r| r.pid == pid) {
            if is_claude_command(&proc.command) {
                return Engine::Claude;
            }
            if is_codex_command(&proc.command) {
                return Engine::Codex;
            }
        }
    }
    // Codex exports these for its tools, including on Windows where ps is absent.
    // Ambiguous inherited environments retain the historical Claude default.
    let set = |k: &str| env.get(k).is_some_and(|v| !v.is_empty());
    if (set("CODEX_THREAD_ID") || set("CODEX_SESSION_ID")) && !set("CLAUDE_CODE_SESSION_ID") {
        Engine::Codex
    } else {
        Engine::Claude
    }
}

/// Explicit engine wins; an explicit Claude backend also selects Claude. `None` for an engine name that is not one.
/// `inherited` `None` asks [`caller_engine`].
pub fn launch_engine(explicit: Option<&str>, backend: Option<&str>, inherited: Option<Engine>) -> Option<Engine> {
    if let Some(e) = explicit {
        return parse_engine(Some(e));
    }
    if backend.is_some_and(|b| !b.is_empty()) {
        return Some(Engine::Claude);
    }
    Some(inherited.unwrap_or_else(caller_engine))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn env(pairs: &[(&str, &str)]) -> HashMap<String, String> {
        pairs.iter().map(|(k, v)| (k.to_string(), v.to_string())).collect()
    }
    fn row(pid: u32, ppid: u32, command: &str) -> ProcRow {
        ProcRow { pid, ppid, command: command.into(), ..Default::default() }
    }

    #[test]
    fn new_inherits_the_nearest_agent_instead_of_a_stale_outer_environment() {
        let rows = vec![row(30, 20, "node dist/index.js new review"), row(20, 10, "/bin/codex resume abc"), row(10, 1, "claude")];
        assert_eq!(caller_engine_with(Some(&rows), 30, &env(&[("CLAUDE_CODE_SESSION_ID", "outer")])), Engine::Codex);
        let swapped = vec![rows[0].clone(), row(20, 10, "claude"), row(10, 1, "codex")];
        assert_eq!(caller_engine_with(Some(&swapped), 30, &env(&[("CODEX_THREAD_ID", "outer")])), Engine::Claude);
    }

    #[test]
    fn codex_tool_environment_works_without_a_process_table_plain_shells_remain_claude() {
        assert_eq!(caller_engine_with(None, 30, &env(&[("CODEX_THREAD_ID", "id")])), Engine::Codex);
        assert_eq!(caller_engine_with(None, 30, &env(&[("CODEX_SESSION_ID", "id")])), Engine::Codex);
        assert_eq!(caller_engine_with(None, 30, &env(&[])), Engine::Claude);
        assert_eq!(
            caller_engine_with(None, 30, &env(&[("CODEX_THREAD_ID", "outer"), ("CLAUDE_CODE_SESSION_ID", "inner")])),
            Engine::Claude
        );
    }

    #[test]
    fn explicit_engine_and_backend_override_inheritance_invalid_engines_fail() {
        assert_eq!(launch_engine(None, None, Some(Engine::Codex)), Some(Engine::Codex));
        assert_eq!(launch_engine(Some("claude"), None, Some(Engine::Codex)), Some(Engine::Claude));
        assert_eq!(launch_engine(Some("codex"), None, Some(Engine::Claude)), Some(Engine::Codex));
        assert_eq!(launch_engine(None, Some("anthropic"), Some(Engine::Codex)), Some(Engine::Claude));
        assert_eq!(launch_engine(Some("other"), None, Some(Engine::Codex)), None);
    }
}
