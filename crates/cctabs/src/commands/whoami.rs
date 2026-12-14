//! Port of `src/commands/whoami.ts`: print the name of the cctabs tab this session is running in (or "unknown").

use std::collections::HashMap;
use std::path::Path;

use serde_json::{Map, Value};

use crate::cli::{Arg, Command, Ctx};
use crate::core::adapter::optional_adapter;
use crate::core::claude_procs::{own_claude_proc, read_process_table, ProcTab};
use crate::core::codex::Engine;
use crate::core::codex_sessions::{match_codex_tabs, read_codex_sessions};
use crate::core::codex_state::codex_identities;
use crate::core::config_dirs::{list_claude_config_dirs, origin_of, SessionOrigin};
use crate::core::engine::caller_engine_with;
use crate::core::session::path_to_project_slug;
use crate::core::whoami::{resolve_identity, IdentityInput, WhoamiTab, WhoamiVia, UNKNOWN_TAB};
use crate::log;

pub const COMMAND: Command = Command {
    name: "whoami",
    description: "Print the name of the cctabs tab this session is running in (or \"unknown\")",
    args: &[Arg::boolean(
        "json",
        "Emit the full identity as JSON: engine, tab, tab_id, session_id, cwd, worktree, backend, config_dir, color, via.",
    )
    .short('j')],
    run,
};

/// Locate the project directory holding `session_id`'s transcript.
///
/// Filenames only — the point of this command is to answer without paying for a transcript scan. Returns the slug
/// (the project dir's own name) plus which config dir it was found in, since that is also the session's Claude
/// account.
fn find_session_slug(session_id: &str) -> Option<(String, SessionOrigin)> {
    for cfg in list_claude_config_dirs() {
        let root = Path::new(&cfg.projects_root);
        if !root.exists() {
            continue;
        }
        let Ok(entries) = std::fs::read_dir(root) else { continue };
        for entry in entries.flatten() {
            let slug = entry.file_name().to_string_lossy().into_owned();
            if root.join(&slug).join(format!("{session_id}.jsonl")).exists() {
                return Some((slug, origin_of(&cfg)));
            }
        }
    }
    None
}

fn non_empty_env(key: &str) -> Option<String> {
    std::env::var(key).ok().filter(|v| !v.is_empty())
}

fn run(ctx: &Ctx) -> anyhow::Result<()> {
    let as_json = ctx.flag("json");
    // Claude Code exports this into every session, so a session always knows its own id even when the process-tree
    // walk below can't find its tab.
    let proc_rows = read_process_table();
    let env: HashMap<String, String> = std::env::vars().collect();
    let engine = caller_engine_with(proc_rows.as_deref(), std::process::id(), &env);
    let session_id = match engine {
        Engine::Codex => non_empty_env("CODEX_THREAD_ID").or_else(|| non_empty_env("CODEX_SESSION_ID")),
        Engine::Claude => non_empty_env("CLAUDE_CODE_SESSION_ID"),
    };

    // This command must not die the way the others do when there is no terminal to talk to. `unknown` is its
    // documented answer for a plain terminal, an SSH hop or CI, and `$(cctabs whoami)` is meant to stay safe under
    // `set -e` — a self-documenting exit(1) would break exactly the callers the command exists for. So: no tabs, no
    // adapter, still an answer.
    let adapter = optional_adapter();
    let mut tabs: Vec<WhoamiTab> = Vec::new();
    let mut current_tab_id: Option<String> = None;
    let mut current_tab_via = WhoamiVia::Pid;
    if let Some(adapter) = adapter.as_ref() {
        let attempt = (|| -> anyhow::Result<()> {
            let data = adapter.get_all_data()?;
            let term_of = |tab_id: &str| data.tabs_by_id.get(tab_id).and_then(|blocks| blocks.iter().find(|b| b.view == "term"));
            tabs = data
                .tab_order
                .iter()
                .filter_map(|tab_id| {
                    let term = term_of(tab_id)?;
                    Some(WhoamiTab {
                        tab_id: tab_id.clone(),
                        name: data.tab_names.get(tab_id).cloned().unwrap_or_else(|| tab_id.chars().take(8).collect()),
                        cwd: term.meta_get("cmd:cwd").map(String::from),
                        color: term.color.clone(),
                    })
                })
                .collect();
            current_tab_id = Some(adapter.current_tab_id()?).filter(|s| !s.is_empty());
            if current_tab_id.is_none() && engine == Engine::Codex {
                if let Some(sid) = session_id.as_deref() {
                    let proc_tabs: Vec<ProcTab> = data
                        .tab_order
                        .iter()
                        .filter_map(|tab_id| {
                            let b = term_of(tab_id)?;
                            Some(ProcTab {
                                tab_id: tab_id.clone(),
                                name: data.tab_names.get(tab_id).cloned().unwrap_or_default(),
                                shell_pid: b.shell_pid,
                                cwd: b.meta_get("cmd:cwd").map(String::from),
                            })
                        })
                        .collect();
                    let matches = match_codex_tabs(&proc_tabs, proc_rows.as_deref().unwrap_or(&[]), &read_codex_sessions(None));
                    // In tab order, as the TS Map iterated.
                    let ids: Vec<&String> = data
                        .tab_order
                        .iter()
                        .filter(|id| matches.get(*id).is_some_and(|m| m.id.as_deref() == Some(sid)))
                        .collect();
                    if ids.len() == 1 {
                        current_tab_id = Some(ids[0].clone());
                    } else if ids.is_empty() {
                        let saved: Vec<_> = codex_identities(None)
                            .into_iter()
                            .filter(|r| {
                                r.id == sid
                                    && match (r.tab_id.as_deref().filter(|t| !t.is_empty()), r.pid.filter(|p| *p != 0)) {
                                        (Some(t), Some(pid)) => matches.get(t).is_some_and(|m| m.proc.pid == pid),
                                        _ => false,
                                    }
                            })
                            .collect();
                        if saved.len() == 1 {
                            current_tab_id = saved[0].tab_id.clone();
                        }
                    }
                    if current_tab_id.is_some() {
                        current_tab_via = WhoamiVia::CodexSession;
                    }
                }
            }
            Ok(())
        })();
        if let Err(err) = attempt {
            // An unreachable plugin is a broken setup, but reporting it by failing would strand every caller. Say so
            // on stderr; keep stdout an answer.
            log::warn(format!("Could not reach the terminal, so the tab is unknown: {err}"));
        }
    }

    let located = if engine == Engine::Claude { session_id.as_deref().and_then(find_session_slug) } else { None };
    // One `ps` call and no transcript reads, so whoami stays cheap.
    let own_claude_name = match (engine, proc_rows.as_deref()) {
        (Engine::Claude, Some(rows)) => own_claude_proc(rows, std::process::id()).and_then(|p| p.name),
        _ => None,
    };
    let slug_of = |p: &str| path_to_project_slug(p);
    let identity = resolve_identity(&IdentityInput {
        session_id: session_id.clone(),
        tabs: &tabs,
        current_tab_id,
        current_tab_via: Some(current_tab_via),
        session_slug: located.as_ref().map(|(s, _)| s.clone()),
        slug_of: Some(&slug_of),
        origin_backend: located.as_ref().and_then(|(_, o)| o.backend.clone()),
        origin_config_dir: located.as_ref().and_then(|(_, o)| o.config_dir.clone()),
        own_claude_name,
    });
    if let Some(a) = adapter.as_ref() {
        a.close_socket();
    }

    if as_json {
        println!("{}", serde_json::to_string_pretty(&identity_json(engine, &identity))?);
        return Ok(());
    }

    // Bare name on stdout, so this drops straight into a command substitution the way the shell snippet it replaces
    // did. `unknown` (exit 0, not an error) is a real answer: a session in a plain terminal, over SSH or in CI has no
    // tab, and callers are meant to say so rather than invent a name.
    println!("{}", identity.tab.as_deref().unwrap_or(UNKNOWN_TAB));
    if identity.tab.is_none() && adapter.is_none() {
        log::warn("No supported terminal here, so this session has no cctabs tab — run `cctabs doctor` if you expected one.");
    } else if identity.tab.is_none() && session_id.is_none() && engine == Engine::Claude {
        log::warn("CLAUDE_CODE_SESSION_ID is not set — not running inside a Claude Code session, so only the process-tree match was available.");
    }
    Ok(())
}

/// The `--json` object, keys in the TS order. Like `JSON.stringify`, a field that is undefined is left out; a colour
/// reported as none is `null`.
fn identity_json(engine: Engine, identity: &crate::core::whoami::WhoamiIdentity) -> Value {
    let mut m = Map::new();
    m.insert("engine".into(), Value::String(engine.as_str().into()));
    let mut opt = |k: &str, v: &Option<String>| {
        if let Some(v) = v {
            m.insert(k.into(), Value::String(v.clone()));
        }
    };
    opt("tab", &identity.tab);
    opt("tab_id", &identity.tab_id);
    opt("session_id", &identity.session_id);
    opt("cwd", &identity.cwd);
    opt("worktree", &identity.worktree);
    opt("backend", &identity.backend);
    opt("config_dir", &identity.config_dir);
    if let Some(color) = &identity.color {
        m.insert("color".into(), color.clone().map(Value::String).unwrap_or(Value::Null));
    }
    if let Some(via) = identity.via {
        m.insert("via".into(), Value::String(via.as_str().into()));
    }
    Value::Object(m)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::core::whoami::WhoamiIdentity;

    #[test]
    fn json_leaves_out_what_is_undefined_and_keeps_the_ts_key_order() {
        let none = identity_json(Engine::Claude, &WhoamiIdentity::default());
        assert_eq!(serde_json::to_string(&none).unwrap(), r#"{"engine":"claude"}"#);
        let full = WhoamiIdentity {
            tab: Some("t".into()),
            tab_id: Some("id".into()),
            session_id: Some("s".into()),
            cwd: Some("/x".into()),
            worktree: None,
            via: Some(WhoamiVia::SessionSlug),
            backend: Some("b".into()),
            config_dir: Some("/c".into()),
            color: Some(None),
        };
        assert_eq!(
            serde_json::to_string(&identity_json(Engine::Codex, &full)).unwrap(),
            r#"{"engine":"codex","tab":"t","tab_id":"id","session_id":"s","cwd":"/x","backend":"b","config_dir":"/c","color":null,"via":"session-slug"}"#
        );
    }

    #[test]
    fn declares_json_with_short_j() {
        let argv: Vec<String> = vec!["whoami".into(), "-j".into()];
        match crate::cli::parse("whoami", COMMAND.args, &argv) {
            crate::cli::Parsed::Run(ctx) => assert!(ctx.flag("json")),
            other => panic!("{other:?}"),
        }
    }
}
