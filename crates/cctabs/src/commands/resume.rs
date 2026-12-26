//! Port of `src/commands/resume.ts`: resume a Claude or Codex session by name — wake it if its tab is suspended, else
//! reuse its tab or open one.
//!
//! The TS had no test file; the tests below cover the pure helpers (the command line sent into a reused tab, ages and
//! sizes in the "several sessions" listing) and the declared args.

use std::path::Path;
use std::time::Duration;

use crate::cli::{Arg, Command, Ctx};
use crate::core::resume_report::typed_line;
use crate::core::adapter::require_adapter;
use crate::core::backends::{backend_env_with_marker, list_backends, resolve_backend, resolve_backend_name};
use crate::core::claude_procs::{claude_procs_of, live_session_of, live_session_pids, read_process_table, registered_session_of, ProcRow};
use crate::core::codex::{codex_status, Engine};
use crate::core::codex_sessions::read_codex_sessions;
use crate::core::codex_state::named_codex;
use crate::core::colors::{apply_tab_color, resolve_color_preference};
use crate::core::config::{apply_prefix, home_dir, load_config};
use crate::core::config_dirs::{default_config_root, resolve_path, ConfigDirScope, SessionOrigin};
use crate::core::engine::launch_engine;
use crate::core::open_codex::{open_codex_session, OpenCodexOptions};
use crate::core::open_session::{open_session, OpenSessionOptions};
use crate::core::session::{find_sessions_by_name, list_session_names, locate_session_by_id, path_to_project_slug};
use crate::core::session_copy::{archive_project_dir, execute_session_copy, project_dir_has_transcripts, remove_source_session};
use crate::core::session_relocate::{plan_resume_relocation, RelocationDecision};
use crate::core::session_rows::{collect_session_rows, SessionRow};
use crate::core::orca_accounts::launch_env_for_session;
use crate::core::shell::{posix_env_prefix, resolve_tab_shell, shell_quote_arg};
use crate::core::suspend_ops::{suspended_tabs_in, WakeTarget};
use crate::core::tab_gone::tab_is_gone;
use crate::log;
use crate::types::SessionStatus;

use super::suspend::wake_in_place;

/// `TAB_COLOR_NAMES.join(', ')` baked into the description (a test keeps them in step).
const COLOR_DESCRIPTION: &str = "Tab colour: blue, green, orange, purple, red, yellow, none or a hex value like \"#0275d8\". Applied whether the tab is reused or created. Defaults to the backend preset's `color`, else `[defaults] color`.";

pub const COMMAND: Command = Command {
    name: "resume",
    description: "Resume a Claude or Codex session by name — wakes it if suspended, else reuses its tab or creates one. Usage: cctabs resume <name> [dir] (dir defaults to cwd)",
    args: &[
        Arg::positional("name", "Tab / session name"),
        // `dir` is read from ctx.positionals, deliberately NOT declared: gunshi treated every declared positional as
        // required, so declaring it made `cctabs resume <name>` fail despite the documented cwd default.
        Arg::string("engine", "claude or codex; defaults to the target tab/session, then calling engine. Closed Codex sessions need --session <id>.").short('e'),
        Arg::string("session", "Session ID to resume (use when multiple sessions share the same name). With a [dir], a session filed under a worktree that has since been deleted is moved into [dir]'s project folder first, with its subagent transcripts.").short('s'),
        Arg::string("backend", "Backend preset (e.g. kimi, qwen-cloud, qwen-next-local). Defaults to the backend whose Claude config dir the session was found in, else the CURRENT session's backend (via CCTABS_ACTIVE_BACKEND) — pass -b anthropic to force the default back explicitly. Run `cctabs backends` to list.").short('b'),
        Arg::string("model", "Override the model name (passed as --model to Claude or -m to Codex).").short('m'),
        Arg::string("color", COLOR_DESCRIPTION).short('c'),
    ],
    run,
};

fn short8(s: &str) -> String {
    s.chars().take(8).collect()
}

/// `JSON.stringify` of a string.
fn json_str(s: &str) -> String {
    serde_json::to_string(s).unwrap_or_default()
}

fn shell_quote_env(env: &[(String, String)]) -> String {
    posix_env_prefix(&resolve_tab_shell().command, env, &json_str)
}

/// JS `Math.round`: halves go up.
fn js_round(x: f64) -> i64 {
    (x + 0.5).floor() as i64
}

fn format_age_at(mtime_ms: f64, now_ms: f64) -> String {
    let mins = js_round((now_ms - mtime_ms) / 60_000.0);
    if mins < 60 {
        return format!("{mins}m ago");
    }
    let hours = js_round(mins as f64 / 60.0);
    if hours < 24 {
        return format!("{hours}h ago");
    }
    format!("{}d ago", js_round(hours as f64 / 24.0))
}

fn now_ms() -> f64 {
    std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|d| d.as_millis() as f64).unwrap_or(0.0)
}

fn format_age(mtime_ms: f64) -> String {
    format_age_at(mtime_ms, now_ms())
}

fn format_size(bytes: u64) -> String {
    if bytes < 1024 {
        return format!("{bytes}B");
    }
    if bytes < 1024 * 1024 {
        return format!("{:.1}KB", bytes as f64 / 1024.0);
    }
    format!("{:.1}MB", bytes as f64 / (1024.0 * 1024.0))
}

/// `dir.replace(/^~/, homedir())`.
fn expand_home(dir: &str) -> String {
    match dir.strip_prefix('~') {
        Some(rest) => format!("{}{rest}", home_dir().to_string_lossy()),
        None => dir.to_string(),
    }
}

/// The line typed into an existing tab's shell to resume the session there.
pub(crate) fn resume_line(
    dir: &str,
    env_vars: Option<&[(String, String)]>,
    flags: &[String],
    session_id: &str,
    display_name: &str,
    model: Option<&str>,
) -> String {
    let extra_flags = flags.iter().map(|f| shell_quote_arg(f)).collect::<Vec<_>>().join(" ");
    let env_prefix = env_vars.map(shell_quote_env).unwrap_or_default();
    let model_part = model.map(|m| format!(" --model {}", json_str(m))).unwrap_or_default();
    format!(
        "cd {} && {env_prefix}claude{} --resume {session_id} --name {}{model_part}\r",
        json_str(dir),
        if extra_flags.is_empty() { String::new() } else { format!(" {extra_flags}") },
        json_str(display_name)
    )
}

/// `new Date().toISOString()` with `-`/`:` and the fraction dropped, `T` → `-`: `20261214-093000`.
fn archive_stamp() -> String {
    chrono::Utc::now().format("%Y%m%d-%H%M%S").to_string()
}

fn basename(p: &str) -> String {
    Path::new(p).file_name().map(|s| s.to_string_lossy().to_string()).unwrap_or_default()
}

fn dirname(p: &str) -> String {
    Path::new(p).parent().map(|s| s.to_string_lossy().to_string()).unwrap_or_default()
}

/// A session filed under a worktree that no longer exists is moved, with its sidecar, into the folder of the directory
/// it is being resumed in (see core/session_relocate.rs). Copy first, then remove the source only when no Claude is
/// running it, and archive the dead worktree's folder once it is empty so `restore` stops taking it for a live
/// worktree.
fn relocate_from_dead_worktree(session_id: &str, dir: &str, config_root: &str) -> anyhow::Result<()> {
    let projects_root = Path::new(config_root).join("projects").to_string_lossy().to_string();
    let RelocationDecision::Relocate(plan) = plan_resume_relocation(session_id, dir, &projects_root)? else {
        return Ok(());
    };
    let source_project_dir = dirname(&plan.source_jsonl);
    match execute_session_copy(&plan, true) {
        Ok(copied) => log::info(format!(
            "Session {} was filed under {}, whose directory is gone. Moved it to {} ({} sidecar file(s) with it).",
            short8(session_id),
            basename(&source_project_dir),
            basename(&plan.target_project_dir),
            copied.sidecar_files_copied
        )),
        Err(e) => {
            log::warn(format!(
                "Could not move session {} out of {}: {e}. Resuming it where it is.",
                short8(session_id),
                basename(&source_project_dir)
            ));
            return Ok(());
        }
    }
    let rows = read_process_table();
    let running = rows.as_ref().is_some_and(|r| live_session_pids(r).contains_key(session_id));
    if rows.is_none() || running {
        log::warn(format!(
            "Left the original in {}: {}.",
            basename(&source_project_dir),
            if rows.is_some() { "a Claude is still running it" } else { "could not read the process table" }
        ));
        return Ok(());
    }
    remove_source_session(&plan.source_jsonl, session_id)?;
    if !project_dir_has_transcripts(&source_project_dir) {
        if let Some(archived) = archive_project_dir(&source_project_dir, config_root, &archive_stamp())? {
            log::info(format!("Archived the empty folder → {archived}"));
        }
    }
    Ok(())
}

/// The pid of a Claude that is on `session_id` now, by its registry entry or else the id it was launched on.
fn running_on(rows: &[ProcRow], session_id: &str, registered: impl Fn(u32) -> Option<String>) -> Option<u32> {
    claude_procs_of(rows)
        .into_iter()
        .find(|p| live_session_of(p, &registered).is_some_and(|l| l.id.eq_ignore_ascii_case(session_id)))
        .map(|p| p.pid)
}

fn all_rows(adapter: &dyn crate::core::adapter::TerminalAdapter) -> anyhow::Result<Vec<SessionRow>> {
    Ok(collect_session_rows(adapter, read_process_table().as_deref())?.into_iter().flat_map(|w| w.sessions).collect())
}

fn run(ctx: &Ctx) -> anyhow::Result<()> {
    let name = ctx.pos(1).unwrap_or("").to_string();
    let dir_given = ctx.pos(2).is_some_and(|d| !d.is_empty());
    let raw_dir = match ctx.pos(2) {
        Some(d) => d.to_string(),
        None => std::env::current_dir().map(|p| p.to_string_lossy().to_string()).unwrap_or_default(),
    };
    let dir = resolve_path(&expand_home(&raw_dir));
    if name.is_empty() {
        log::fail("Tab name is required");
    }

    // On a prefixed install everything this machine minted is "<prefix><name>", so resume resolves the tab, looks up
    // the session, and re-launches `--name` all in prefixed-name space. Empty prefix → display_name == name, i.e.
    // unchanged behaviour.
    let config = load_config();
    let display_name = apply_prefix(&name, &config.defaults.prefix);
    let default_color = Some(config.defaults.color.as_str());

    let session_opt = ctx.str("session").filter(|s| !s.is_empty());
    let engine_opt = ctx.str("engine");
    let explicit_backend = ctx.str("backend").filter(|s| !s.is_empty());
    let named = if session_opt.is_some() || engine_opt == Some("claude") || explicit_backend.is_some() {
        None
    } else {
        named_codex(&display_name, if dir_given { Some(&dir) } else { None }, None)?
    };
    let explicit_session: Option<String> = ctx.str("session").map(str::to_string).or_else(|| named.as_ref().map(|n| n.id.clone()));
    let explicit_session = explicit_session.filter(|s| !s.is_empty());

    let Some(requested_engine) = launch_engine(engine_opt, explicit_backend, None) else {
        log::fail(format!("Unknown --engine \"{}\". Use claude or codex.", engine_opt.unwrap_or("undefined")));
    };

    // A suspended tab of this name already knows its session, directory and backend, so resuming it is waking it —
    // regardless of the cwd this was run from, which the by-name session search below would otherwise depend on.
    if explicit_session.is_none() {
        let adapter = require_adapter();
        let data = adapter.get_all_data()?;
        let hits = adapter.resolve_tab(&display_name, &data.tab_order, &data.tab_names, true)?;
        let susp = if hits.len() == 1 {
            suspended_tabs_in(adapter.as_ref(), &data, read_process_table().as_deref()).remove(&hits[0])
        } else {
            None
        };
        if let Some(susp) = susp {
            let rec_engine = susp.record.engine.unwrap_or(Engine::Claude);
            if (engine_opt.is_some() && requested_engine != rec_engine)
                || (explicit_backend.is_some() && susp.record.engine == Some(Engine::Codex))
            {
                log::fail("The suspended tab has a different engine; wake it without an engine/backend override.");
            }
            let block = data.tabs_by_id.get(&hits[0]).and_then(|bs| bs.iter().find(|b| b.view == "term")).cloned();
            let code = match block {
                Some(b) => wake_in_place(
                    adapter.as_ref(),
                    WakeTarget { block_id: b.blockid, tab_id: hits[0].clone(), name: display_name.clone(), record: susp.record },
                    susp.dormant,
                    &data,
                    120.0,
                )?,
                None => 1,
            };
            adapter.close_socket();
            if code != 0 {
                std::process::exit(code);
            }
            return Ok(());
        }
        adapter.close_socket();
    }
    let engine_adapter = require_adapter();
    let engine_data = engine_adapter.get_all_data()?;
    let targets = engine_adapter.resolve_tab(&display_name, &engine_data.tab_order, &engine_data.tab_names, true)?;
    if targets.len() > 1 {
        log::fail(format!("Multiple tabs match '{display_name}'"));
    }
    let target: Option<SessionRow> =
        if !targets.is_empty() { all_rows(engine_adapter.as_ref())?.into_iter().find(|r| r.tab_id == targets[0]) } else { None };
    let codex_matches: Vec<_> = match &explicit_session {
        Some(s) => read_codex_sessions(None).into_iter().filter(|c| c.id.starts_with(s.as_str())).collect(),
        None => Vec::new(),
    };
    let target_block = targets
        .first()
        .and_then(|t| engine_data.tabs_by_id.get(t))
        .and_then(|bs| bs.iter().find(|b| b.view == "term"))
        .cloned();
    // Its program has ended: whatever is on the screen, the tab is there to be opened again.
    let target_gone = target.as_ref().is_some_and(|t| t.status == "gone");
    let codex_on_screen = !target_gone
        && target.as_ref().and_then(|t| t.claude_pid).is_none_or(|p| p == 0)
        && target_block.as_ref().is_some_and(|b| codex_status(&engine_adapter.scrollback(&b.blockid, 80)).is_some());
    let known_claude_id = match &explicit_session {
        Some(s) if codex_matches.is_empty() => locate_session_by_id(s, None, &ConfigDirScope::All)?.is_some(),
        _ => false,
    };
    let source_engine: Option<Engine> = if explicit_session.is_some() {
        if !codex_matches.is_empty() {
            Some(Engine::Codex)
        } else if known_claude_id {
            Some(Engine::Claude)
        } else {
            None
        }
    } else if codex_on_screen {
        Some(Engine::Codex)
    } else {
        target.as_ref().and_then(|t| t.engine)
    };
    let engine = launch_engine(engine_opt, explicit_backend, Some(source_engine.unwrap_or(requested_engine)));
    let model = ctx.str("model").map(str::to_string);
    if engine == Some(Engine::Codex) {
        if explicit_backend.is_some() {
            log::fail("--backend applies to Claude, not Codex.");
        }
        let session_id: Option<String> = if explicit_session.is_some() {
            if codex_matches.len() == 1 {
                Some(codex_matches[0].id.clone())
            } else {
                None
            }
        } else if target.as_ref().is_some_and(|t| t.engine == Some(Engine::Codex)) {
            target.as_ref().and_then(|t| t.session_id.clone())
        } else {
            None
        };
        let Some(session_id) = session_id.filter(|s| !s.is_empty()) else {
            log::fail("Cannot identify the Codex session unambiguously. Use --engine codex --session <full-id>; no Claude session was opened.");
        };
        if !targets.is_empty() && !target_gone {
            let same = target.as_ref().is_some_and(|t| t.engine == Some(Engine::Codex) && t.session_id.as_deref() == Some(&session_id));
            if !same {
                log::fail(format!("Tab \"{display_name}\" already exists with a different or unknown session; use another name."));
            }
            let color = match resolve_color_preference(ctx.str("color"), None, default_color) {
                Ok(c) => c,
                Err(e) => log::fail(e.to_string()),
            };
            if let Some(c) = &color {
                apply_tab_color(engine_adapter.as_ref(), &targets[0], c.as_deref())?;
            }
            log::info(format!("Codex is already running in tab \"{display_name}\" — skipping resume"));
            engine_adapter.close_socket();
            return Ok(());
        }
        let elsewhere = all_rows(engine_adapter.as_ref())?.into_iter().find(|r| {
            r.engine == Some(Engine::Codex)
                && r.session_id.as_deref() == Some(&session_id)
                && (r.codex_pid.is_some() || r.status == "suspended")
        });
        if let Some(e) = elsewhere {
            log::fail(format!("Codex session is already in tab \"{}\"; use that tab instead of opening a duplicate.", e.name));
        }
        let color = match resolve_color_preference(ctx.str("color"), None, default_color) {
            Ok(c) => c,
            Err(e) => log::fail(e.to_string()),
        };
        let open_dir = if dir_given {
            dir.clone()
        } else {
            named.as_ref().map(|n| n.cwd.clone()).or_else(|| codex_matches.first().map(|s| s.cwd.clone())).unwrap_or_default()
        };
        if target_gone {
            log::info(format!("The program in tab \"{display_name}\" has ended — opening it again"));
            for b in engine_data.tabs_by_id.get(&targets[0]).into_iter().flatten() {
                engine_adapter.delete_block(&b.blockid)?;
            }
        }
        let tab_id = open_codex_session(&OpenCodexOptions {
            tab_name: display_name.clone(),
            dir: open_dir,
            resume_id: Some(session_id.clone()),
            model: model.clone(),
            after_active: true,
            color,
            ..Default::default()
        })?;
        log::success(format!("Tab \"{display_name}\" [{}] → codex resume {session_id}", short8(&tab_id)));
        return Ok(());
    }
    if target.as_ref().is_some_and(|t| t.engine == Some(Engine::Codex)) || codex_on_screen {
        log::fail("The target tab runs Codex; use --engine codex or a different tab name.");
    }
    engine_adapter.close_socket();

    let model_override = model;

    let session_id: Option<String>;
    // Where the session turned out to live. A session in a backend's own CLAUDE_CONFIG_DIR must be resumed under that
    // backend, so discovery — not the ambient CCTABS_ACTIVE_BACKEND of whatever tab you happen to be in — is the
    // better default when the user didn't name one.
    let found_origin: SessionOrigin;

    if let Some(explicit) = &explicit_session {
        let located = match locate_session_by_id(explicit, Some(&dir), &ConfigDirScope::All)? {
            Some(l) => Some(l),
            None => locate_session_by_id(explicit, None, &ConfigDirScope::All)?,
        };
        let Some(located) = located else {
            log::fail(format!("Session '{explicit}' not found (or matches multiple sessions). Pass the full UUID."));
        };
        session_id = Some(located.id.clone());
        found_origin = located.origin.clone();
        // Only for a directory named on the command line: moving a transcript into whatever folder this happened to
        // be run from is not a request.
        if dir_given {
            let root = located.origin.config_dir.clone().unwrap_or_else(default_config_root);
            relocate_from_dead_worktree(&located.id, &dir, &root)?;
        }
    } else {
        let sessions = find_sessions_by_name(&dir, &display_name, &ConfigDirScope::All)?;
        if sessions.is_empty() {
            log::error(format!("No session named \"{display_name}\" in {dir}"));
            let available = list_session_names(&dir, &ConfigDirScope::All)?;
            if !available.is_empty() {
                log::info("Available session names:");
                for s in available.iter().take(15) {
                    let be = s.backend.as_deref().map(|b| format!("  [backend: {b}]")).unwrap_or_default();
                    log::log(format!("  {}  ({}…){be}", s.name, short8(&s.id)));
                }
            } else {
                log::info(format!("Looked in {}/ under every known Claude config dir.", path_to_project_slug(&dir)));
            }
            std::process::exit(1);
        } else if sessions.len() == 1 {
            session_id = Some(sessions[0].id.clone());
            found_origin = sessions[0].origin.clone();
        } else {
            log::error(format!("Multiple \"{display_name}\" sessions found. Use --session <id> to pick one:\n"));
            for s in &sessions {
                let be = s.origin.backend.as_deref().map(|b| format!("  [backend: {b}]")).unwrap_or_default();
                log::log(format!("  {}  {}  {}{be}", s.id, format_age(s.mtime), format_size(s.size)));
                if !s.first_prompt.is_empty() {
                    log::log(format!("    start: \"{}\"", s.first_prompt));
                }
                if !s.last_activity.is_empty() {
                    log::log(format!("    last:  \"{}\"", s.last_activity));
                }
            }
            std::process::exit(1);
        }
    }

    // Backend precedence: what the user asked for, else what the session's own config dir implies, else the backend
    // of the tab we were invoked from.
    let backend_name: Option<String> = explicit_backend
        .map(str::to_string)
        .or_else(|| found_origin.backend.clone().filter(|b| !b.is_empty()))
        .or_else(|| resolve_backend_name(None));
    let mut env_vars: Option<Vec<(String, String)>> = None;
    let mut resolved_model = model_override.clone();
    let mut backend_color: Option<String> = None;
    let found_config_dir = found_origin.config_dir.clone().filter(|d| !d.is_empty());
    if let Some(bname) = &backend_name {
        let Some(backend) = resolve_backend(bname) else {
            log::error(format!("Unknown backend \"{bname}\". Available:"));
            for (n, d) in list_backends() {
                log::log(format!("  {n:<22} {d}"));
            }
            std::process::exit(1);
        };
        let mut env = backend_env_with_marker(bname, &backend);
        if let Some(cd) = &found_config_dir {
            match env.iter_mut().find(|(k, _)| k == "CLAUDE_CONFIG_DIR") {
                Some(slot) if slot.1.is_empty() => slot.1 = cd.clone(),
                Some(_) => {}
                None => env.push(("CLAUDE_CONFIG_DIR".into(), cd.clone())),
            }
        }
        env_vars = Some(env);
        if resolved_model.is_none() && !backend.model.is_empty() {
            resolved_model = Some(backend.model.clone());
        }
        backend_color = backend.color.clone();
    } else if let Some(cd) = &found_config_dir {
        // A config dir nothing has a preset for: pass it through directly, so the resume at least looks for the
        // session where it actually lives.
        env_vars = Some(vec![("CLAUDE_CONFIG_DIR".into(), cd.clone())]);
    } else {
        // Claude's own folder and no preset: back to the account that owns the conversation.
        env_vars = launch_env_for_session(None, None, session_id.as_deref()).env;
    }
    let color = match resolve_color_preference(ctx.str("color"), backend_color.as_deref(), default_color) {
        Ok(c) => c,
        Err(e) => log::fail(e.to_string()),
    };

    let inferred_backend = explicit_backend.is_none() && found_origin.backend.as_deref().is_some_and(|b| !b.is_empty());
    let inherited_backend = explicit_backend.is_none() && !inferred_backend && backend_name.is_some();
    let be = match &backend_name {
        Some(n) => format!(
            " [backend: {n}{}]",
            if inferred_backend {
                " (from session)"
            } else if inherited_backend {
                " (inherited)"
            } else {
                ""
            }
        ),
        None => String::new(),
    };

    let adapter = require_adapter();
    let data = adapter.get_all_data()?;
    // Exact-name only. The prefix fallback is for hand-typed lookups; here the question is "does THIS session's tab
    // already exist?", and a longer-named neighbour (`work-login` for `work`) answering yes makes resume
    // refuse with "already running" for a tab that isn't even open.
    let matching_tabs = adapter.resolve_tab(&display_name, &data.tab_order, &data.tab_names, true)?;

    if matching_tabs.len() > 1 {
        log::error(format!("Multiple tabs match '{display_name}':"));
        for tid in &matching_tabs {
            let n = data.tab_names.get(tid).map(String::as_str).unwrap_or("undefined");
            log::error(format!("  \"{n}\"  [{}]", short8(tid)));
        }
        std::process::exit(1);
    }

    let resume_cmd = |sid: &str| format!("claude --resume {sid} --name {}", json_str(&display_name));

    if matching_tabs.len() == 1 {
        // Reuse existing tab
        let Some(session_id) = session_id else {
            log::fail(format!("Tab \"{display_name}\" exists but no Claude session found to resume in {dir}"));
        };
        let tab_id = matching_tabs[0].clone();
        let blocks = data.tabs_by_id.get(&tab_id).cloned().unwrap_or_default();
        let Some(term_block) = blocks.iter().find(|b| b.view == "term").cloned() else {
            log::fail(format!("No terminal block found in tab '{display_name}'"));
        };

        // The "is Claude running" guard exists to protect OTHER tabs — we don't want to spray `claude --resume…` into
        // a tab where Claude is at its prompt. But for the current tab the guard misfires: the user is literally at a
        // shell prompt (they just ran cctabs), and the detector is reading stale Claude UI out of scrollback. Skip the
        // guard when we're invoked from a real shell in the target tab. Still honor it when cctabs is invoked from
        // inside Claude itself (CLAUDECODE=1) — there send_input would go to Claude's UI, not a shell.
        let is_current_tab = tab_id == adapter.current_tab_id()?;
        let inside_claude = std::env::var("CLAUDECODE").is_ok_and(|v| !v.is_empty());
        let recreate = || -> anyhow::Result<()> {
            for b in &blocks {
                adapter.delete_block(&b.blockid)?;
            }
            adapter.close_socket();
            let new_tab_id = open_session(&OpenSessionOptions {
                tab_name: display_name.clone(),
                dir: dir.clone(),
                claude_cmd: resume_cmd(&session_id),
                env_vars: env_vars.clone(),
                model_override: resolved_model.clone(),
                after_active: true,
                color: color.clone(),
                ..Default::default()
            })?;
            log::success(format!(
                "Tab \"{display_name}\" [{}] → claude --resume {}… at {dir} (recreated){be}",
                short8(&new_tab_id),
                short8(&session_id)
            ));
            Ok(())
        };

        // The screen still shows Claude, but its program has ended. Asked again here, right before the tab is closed.
        if target_gone && !is_current_tab {
            let rows = read_process_table();
            if tab_is_gone(adapter.as_ref(), &data, rows.as_deref(), &tab_id) {
                if let Some(pid) = rows.as_deref().and_then(|r| running_on(r, &session_id, |p| registered_session_of(p, None))) {
                    adapter.close_socket();
                    log::fail(format!(
                        "Tab \"{display_name}\" has no program left, but session {}… is still running outside it (pid {pid}). A second Claude on it would mix two conversations, so nothing was opened.",
                        short8(&session_id)
                    ));
                }
                log::info(format!("The program in tab \"{display_name}\" has ended (only its last screen is left) — recreating"));
                return recreate();
            }
        }

        let status = adapter.detect_session_status(&term_block.blockid)?;
        let can_be_dead_unseen = adapter.missing_pid_means_no_process()
            && term_block.runs_here.is_none()
            && term_block.shell_pid.is_none_or(|p| p == 0);
        if matches!(status, SessionStatus::Active | SessionStatus::Idle) && !(is_current_tab && !inside_claude) {
            adapter.close_socket();
            log::warn(format!("Claude is already running in tab \"{display_name}\" ({}) — skipping resume", status.as_str()));
            // The older Tabby plugin can't tell a killed tab from a live SSH one, so the user has to.
            if can_be_dead_unseen {
                log::info(format!(
                    "Tabby reports no process for it. If the tab is dead, close it (cctabs close {}) and resume again. The tabby-cctabs plugin 0.2.2 or later lets cctabs do that itself.",
                    short8(&tab_id)
                ));
            }
            std::process::exit(0);
        }

        // Nothing captured for this tab. That is typical after a terminal restart — no shell, so recreate rather than
        // send into the void — but it also happens to a perfectly live tab whose output the backend never captured.
        // The pid tells the two apart; without one we'd be closing a running Claude to "restore" the session already
        // inside it.
        if status == SessionStatus::Unreadable {
            if let Some(pid) = term_block.pid.filter(|p| *p != 0) {
                adapter.close_socket();
                log::warn(format!(
                    "Tab \"{display_name}\" has no captured output but pid {pid} is running — refusing to recreate it. Open the tab to see what's in it."
                ));
                std::process::exit(0);
            }
            let still_empty = adapter.confirm_scrollback_empty(&term_block.blockid, 3, 500);
            if still_empty {
                log::info(format!("Tab \"{display_name}\" has no live shell (no process, no output) — recreating"));
                return recreate();
            }
        }

        // Resuming into an existing tab is the case a create-time-only colour would miss — the tab is already there,
        // so colour it in place.
        if let Some(c) = &color {
            apply_tab_color(adapter.as_ref(), &tab_id, c.as_deref())?;
        }

        let cmd = resume_line(&dir, env_vars.as_deref(), &config.claude.flags, &session_id, &display_name, resolved_model.as_deref());
        adapter.send_input(&term_block.blockid, &(typed_line(adapter.as_ref(), cmd.trim_end_matches('\r')) + "\r"))?;

        // For the current tab the verification poll can't work: the resume command sits in the pty buffer until
        // cctabs exits and the shell takes over, which happens *after* this function returns. Just queue it.
        if is_current_tab {
            adapter.close_socket();
            log::success(format!(
                "Tab \"{display_name}\" [{}] → claude --resume {}… at {dir} (queued in this shell){be}",
                short8(&tab_id),
                short8(&session_id)
            ));
            return Ok(());
        }

        // Verify Claude actually started (poll for up to 15s)
        let mut verified = false;
        let deadline = std::time::Instant::now() + Duration::from_millis(15_000);
        while std::time::Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(1500));
            let new_status = adapter.detect_session_status(&term_block.blockid)?;
            if matches!(new_status, SessionStatus::Active | SessionStatus::Idle) {
                verified = true;
                break;
            }
        }

        adapter.close_socket();
        if verified {
            log::success(format!(
                "Tab \"{display_name}\" [{}] → claude --resume {}… at {dir}{be}",
                short8(&tab_id),
                short8(&session_id)
            ));
        } else {
            log::warn(format!(
                "Tab \"{display_name}\" [{}] — command sent but Claude may not have started (scrollback check inconclusive)",
                short8(&tab_id)
            ));
        }
    } else if let Some(session_id) = session_id {
        // No existing tab but session found — create a new tab and resume
        adapter.close_socket();
        let tab_id = open_session(&OpenSessionOptions {
            tab_name: display_name.clone(),
            dir: dir.clone(),
            claude_cmd: resume_cmd(&session_id),
            env_vars,
            model_override: resolved_model,
            after_active: true,
            color,
            ..Default::default()
        })?;
        log::success(format!(
            "Tab \"{display_name}\" [{}] → claude --resume {}… at {dir} (new tab){be}",
            short8(&tab_id),
            short8(&session_id)
        ));
    } else {
        // No existing tab and no session — create a new tab with a fresh claude session
        adapter.close_socket();
        let tab_id = open_session(&OpenSessionOptions {
            tab_name: display_name.clone(),
            dir: dir.clone(),
            claude_cmd: "claude".into(),
            env_vars,
            model_override: resolved_model,
            color,
            ..Default::default()
        })?;
        log::success(format!("Tab \"{display_name}\" [{}] → claude at {dir} (new tab, no prior session found){be}", short8(&tab_id)));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::cli::{parse, Parsed};
    use crate::core::colors::tab_color_names;

    #[test]
    fn color_description_lists_the_palette() {
        assert_eq!(
            COLOR_DESCRIPTION,
            format!(
                "Tab colour: {} or a hex value like \"#0275d8\". Applied whether the tab is reused or created. Defaults to the backend preset's `color`, else `[defaults] color`.",
                tab_color_names().join(", ")
            )
        );
    }

    #[test]
    fn finds_a_claude_on_the_session_by_its_registry_before_its_argv() {
        let a = "aaaaaaaa-1111-4111-8111-111111111111";
        let b = "bbbbbbbb-2222-4222-8222-222222222222";
        let rows = crate::core::claude_procs::parse_process_table(&format!("7 1 claude --resume {a}\n8 1 -zsh"));
        assert_eq!(running_on(&rows, a, |_| None), Some(7));
        // After a `/clear` it is on another one.
        assert_eq!(running_on(&rows, a, |_| Some(b.to_string())), None);
        assert_eq!(running_on(&rows, b, |_| Some(b.to_string())), Some(7));
    }

    #[test]
    fn dir_is_an_undeclared_optional_positional() {
        let argv: Vec<String> = ["resume", "api", "-s", "abc"].iter().map(|s| s.to_string()).collect();
        let Parsed::Run(ctx) = parse("resume", COMMAND.args, &argv) else { panic!() };
        assert_eq!(ctx.pos(1), Some("api"));
        assert_eq!(ctx.pos(2), None);
        assert_eq!(ctx.str("session"), Some("abc"));
    }

    #[test]
    fn the_line_typed_into_a_reused_tab() {
        let env = vec![("CLAUDE_CONFIG_DIR".to_string(), "/x y".to_string())];
        assert_eq!(
            resume_line("/repo", Some(&env), &["--permission-mode".into(), "auto".into()], "sid", "api", Some("opus")),
            "cd \"/repo\" && CLAUDE_CONFIG_DIR=\"/x y\" claude '--permission-mode' 'auto' --resume sid --name \"api\" --model \"opus\"\r"
        );
        assert_eq!(resume_line("/repo", None, &[], "sid", "api", None), "cd \"/repo\" && claude --resume sid --name \"api\"\r");
    }

    #[test]
    fn ages_and_sizes() {
        let now = 1_000_000_000_000.0;
        assert_eq!(format_age_at(now - 5.0 * 60_000.0, now), "5m ago");
        assert_eq!(format_age_at(now - 90.0 * 60_000.0, now), "2h ago");
        assert_eq!(format_age_at(now - 50.0 * 3_600_000.0, now), "2d ago");
        assert_eq!(format_size(512), "512B");
        assert_eq!(format_size(2048), "2.0KB");
        assert_eq!(format_size(3 * 1024 * 1024), "3.0MB");
    }
}
