//! Port of `src/commands/transcript.ts`: print what a tab's session has actually SAID, read from its transcript.
//! Also typed as `findings`.

use serde::Serialize;
use serde_json::{Map, Value};

use crate::cli::{Arg, Command, Ctx};
use crate::core::adapter::require_adapter;
use crate::core::claude_procs::{process_cwd, process_exe, read_process_table};
use crate::core::codex::Engine;
use crate::core::codex_history::codex_assistant_turns;
use crate::core::codex_sessions::read_codex_sessions;
use crate::core::config_dirs::ConfigDirScope;
use crate::core::harness_transcript::{harness_in_shell, read_harness_transcript, MatchedBy};
use crate::core::session::{js_slice, resolve_tab_session};
use crate::core::session_lookup::{classify_session_lookup, explain_session_lookup};
use crate::core::tab_agent::tab_agent_with;
use crate::core::tab_session::{exact_tab_session, live_tab_session, proc_tabs_of};
use crate::core::tab_target::{resolve_tab_target, TabTargetResult};
use crate::core::transcript::{count_sessions_in_dir, locate_transcript_file, read_assistant_turns, truncate_turn, AssistantTurn};
use crate::log;

const DEFAULT_TURNS: f64 = 3.0;

pub const COMMAND: Command = Command {
    name: "transcript",
    description: "Print what a tab's Claude, Codex, pi, oh-my-pi or opencode session has actually SAID — its last assistant messages, read from the transcript rather than the screen. Unlike `scrollback` this works on a tab that is mid-turn (whose screen is just a spinner).",
    args: &[
        Arg::positional("target", "Tab name, tab ID prefix, or block ID prefix"),
        Arg::number("turns", "How many trailing assistant messages to print (default: 3)").short('n'),
        Arg::number("chars", "Truncate each message to this many characters (default: no limit)"),
        Arg::boolean("json", "Emit machine-readable JSON").short('j'),
    ],
    run,
};

/// JS `Number(s)`: `None` for NaN / ±Infinity (a missing positional is NaN).
fn js_number(s: Option<&str>) -> Option<f64> {
    let t = s?.trim();
    if t.is_empty() {
        return Some(0.0);
    }
    t.parse::<f64>().ok().filter(|n| n.is_finite())
}

/// `--turns`, else a bare positive `[n]`, else 3.
fn turn_count(turns_opt: Option<f64>, positional: Option<&str>) -> f64 {
    turns_opt.unwrap_or_else(|| js_number(positional).filter(|n| *n > 0.0).unwrap_or(DEFAULT_TURNS))
}

/// JS `arr.slice(-n)`. `n = 0` is `slice(-0)`, the whole array, as the TS had it.
fn js_tail<T: Clone>(v: &[T], n: f64) -> Vec<T> {
    let start = -n;
    let len = v.len() as f64;
    let int = if start.is_nan() { 0.0 } else { start.trunc() };
    let from = if int < 0.0 { (len + int).max(0.0) } else { int.min(len) };
    v[from as usize..].to_vec()
}

/// `--chars` as `truncate_turn` takes it: JS's `!maxChars` (0, NaN) means no limit.
fn max_chars_of(chars: Option<f64>) -> Option<usize> {
    chars.filter(|c| *c > 0.0).map(|c| c as usize)
}

/// One turn as the Claude branch prints it: `timestamp` first, as the TS object literal had it.
#[derive(Serialize)]
struct ClaudeTurn {
    #[serde(skip_serializing_if = "Option::is_none")]
    timestamp: Option<String>,
    text: String,
}

fn put(m: &mut Map<String, Value>, k: &str, v: impl Serialize) {
    m.insert(k.to_string(), serde_json::to_value(v).unwrap_or(Value::Null));
}

/// A key JS `JSON.stringify` would drop when its value is `undefined`.
fn put_opt(m: &mut Map<String, Value>, k: &str, v: Option<impl Serialize>) {
    if let Some(v) = v {
        put(m, k, v);
    }
}

fn print_json(m: Map<String, Value>) {
    println!("{}", serde_json::to_string_pretty(&Value::Object(m)).unwrap_or_default());
}

/// Report a lookup that could not produce a transcript, and exit non-zero.
///
/// Non-zero because a driver that pipes this into a briefing must not mistake "I could not read this session" for
/// "this session has said nothing" — the whole failure this command exists to prevent is briefing from a false
/// picture. `--json` still gets a parseable object so callers can branch on `reason` rather than on exit code alone.
fn fail(as_json: bool, block_id: &str, reason: &str, message: &str) -> ! {
    if as_json {
        let mut m = Map::new();
        put(&mut m, "block_id", block_id);
        put(&mut m, "reason", reason);
        put(&mut m, "error", message);
        print_json(m);
    } else {
        log::error(message);
    }
    std::process::exit(1)
}

fn print_turns_plain(turns: &[AssistantTurn]) {
    for t in turns {
        println!("\n--- {} ---\n{}", t.timestamp.as_deref().unwrap_or("no timestamp"), t.text);
    }
}

fn run(ctx: &Ctx) -> anyhow::Result<()> {
    let query = ctx.pos(1).unwrap_or("");
    // `[n]` as a bare second positional, matching the documented shape `cctabs transcript <tab> [n]`, with --turns as
    // the explicit form.
    let turn_count = turn_count(ctx.num("turns"), ctx.pos(2));
    let max_chars = max_chars_of(ctx.num("chars"));
    let as_json = ctx.flag("json");

    if query.is_empty() {
        log::fail("Usage: cctabs transcript <tab-or-block> [n]");
    }

    let adapter = require_adapter();
    let data = adapter.get_all_data()?;
    let (tabs_by_id, tab_names) = (&data.tabs_by_id, &data.tab_names);
    let target = match resolve_tab_target(adapter.as_ref(), query, tabs_by_id, &data.tab_order, tab_names)? {
        TabTargetResult::Ok(t) => t,
        TabTargetResult::Err { message, lines } => {
            adapter.close_socket();
            log::error(message);
            for line in lines.unwrap_or_default() {
                log::log(line);
            }
            std::process::exit(1);
        }
    };
    let (name, cwd, block_id, tab_id) = (target.name.clone(), target.cwd.clone(), target.block_id.clone(), target.tab_id.clone());
    let name_or_undefined = || name.clone().unwrap_or_else(|| "undefined".into());
    let owner = data
        .tab_order
        .iter()
        .find(|t| tabs_by_id.get(*t).is_some_and(|blocks| blocks.iter().any(|b| b.blockid == block_id)))
        .cloned();
    // A tab running another harness (`cctabs new --engine`) is read from that harness's own store, before the
    // Codex/Claude checks can misread it.
    let rows = read_process_table();
    let shell_pid = owner.as_ref().and_then(|o| tabs_by_id.get(o)?.iter().find(|b| b.view == "term")?.shell_pid);
    if let Some(harness) = harness_in_shell(shell_pid, rows.as_deref().unwrap_or(&[])) {
        adapter.close_socket();
        // The harness's own folder: Tabby's can be wrong (an opencode 2 tab reports the home folder while opencode
        // runs in the launch folder).
        let dir = [process_cwd(harness.proc.pid), harness.proc.cwd.clone(), cwd.clone()]
            .into_iter()
            .flatten()
            .find(|d| !d.is_empty())
            .unwrap_or_default();
        let t = match read_harness_transcript(
            harness.harness,
            &dir,
            name.as_deref().unwrap_or(""),
            &harness.proc,
            process_exe(harness.proc.pid).as_deref(),
        ) {
            Ok(t) => t,
            Err(e) => fail(as_json, &block_id, "unreadable", &format!("{}: {e}", name_or_undefined())),
        };
        let shown: Vec<AssistantTurn> = js_tail(&t.turns, turn_count)
            .into_iter()
            .map(|x| AssistantTurn { text: truncate_turn(&x.text, max_chars), ..x })
            .collect();
        if as_json {
            let mut m = Map::new();
            put(&mut m, "engine", t.engine);
            put_opt(&mut m, "tab", name.as_ref());
            put(&mut m, "block_id", &block_id);
            put(&mut m, "session_id", &t.session_id);
            put(&mut m, "cwd", &dir);
            put(&mut m, "source", &t.source);
            put(&mut m, "matched_by", t.matched_by);
            put(&mut m, "assistant_messages", t.turns.len());
            put(&mut m, "turns", &shown);
            print_json(m);
            return Ok(());
        }
        println!("# {}  engine={}  session={}  source={}", name_or_undefined(), t.engine.as_str(), t.session_id, t.source);
        if t.matched_by == MatchedBy::NewestInDir {
            println!("# {} does not record the tab's name: this is the newest session in the tab's folder", t.engine.label());
        }
        println!("# {} assistant message(s) on record; showing the last {}", t.turns.len(), shown.len());
        print_turns_plain(&shown);
        return Ok(());
    }
    let agent = match &owner {
        Some(o) => Some(tab_agent_with(adapter.as_ref(), &data, o, rows.as_deref(), &read_codex_sessions(None))?),
        None => None,
    };
    if let Some(agent) = &agent {
        if agent.engine.is_none() {
            fail(as_json, &block_id, "unknown-engine", "Cannot identify the tab’s engine; no transcript was selected by name.");
        }
        if agent.engine == Some(Engine::Codex) {
            adapter.close_socket();
            let Some(id) = agent.id.as_deref() else {
                fail(as_json, &block_id, "unresolved-codex", "Codex session identity is unresolved; no Claude transcript was read.")
            };
            let turns = match codex_assistant_turns(id, &read_codex_sessions(None)) {
                Ok(t) => t,
                Err(e) => fail(as_json, &block_id, "unreadable", &e.to_string()),
            };
            let shown: Vec<AssistantTurn> = js_tail(&turns, turn_count)
                .into_iter()
                .map(|t| AssistantTurn { text: truncate_turn(&t.text, max_chars), ..t })
                .collect();
            if as_json {
                let mut m = Map::new();
                put(&mut m, "engine", "codex");
                put_opt(&mut m, "tab", name.as_ref());
                put(&mut m, "block_id", &block_id);
                put(&mut m, "session_id", id);
                put(&mut m, "cwd", &agent.cwd);
                put(&mut m, "assistant_messages", turns.len());
                put(&mut m, "turns", &shown);
                print_json(m);
            } else {
                println!("# {} engine=codex session={id}", name_or_undefined());
                print_turns_plain(&shown);
            }
            return Ok(());
        }
    }
    adapter.close_socket();

    // A block that isn't in a nameable tab has no session we can resolve — resolve_tab_session keys on the tab's
    // name, which is what Claude was launched with as `--name`.
    let (name, cwd) = match (name.filter(|n| !n.is_empty()), cwd.filter(|c| !c.is_empty())) {
        (Some(n), Some(c)) => (n, c),
        _ => fail(as_json, &block_id, "no-tab", "Matched a block, not a named tab — no session to look up. Pass a tab name."),
    };

    let mut session_id: Option<String> = None;
    let mut lookup_error: Option<String> = None;
    match resolve_tab_session(&cwd, &name, &ConfigDirScope::All) {
        Ok(s) => session_id = s.map(|s| s.id),
        Err(e) => lookup_error = Some(e.to_string()),
    }
    // The running Claude's own record wins over a title: two tabs of one name in one folder share the title.
    let exact = tab_id.as_deref().and_then(|t| exact_tab_session(t, &proc_tabs_of(&data), rows.as_deref()));
    let just_started = exact.is_some() && exact != session_id;
    if exact.is_some() {
        session_id = exact;
    }
    // Nothing on disk is titled after the tab — it was renamed after Claude started, or its worktree was. The Claude
    // running in it still knows which session it is on; `sessions` asks it the same way.
    if session_id.is_none() {
        if let Some(tab_id) = &tab_id {
            if let Some(live) = live_tab_session(tab_id, &proc_tabs_of(&data), read_process_table().as_deref()) {
                session_id = Some(live.id);
            }
        }
    }
    let Some(session_id) = session_id else {
        // Exactly the distinction `sessions --json` reports, made by the same code: "looked and found nothing" and
        // "couldn't look" are different answers, and reading the second as the first is how a healthy tab gets
        // written off as dead.
        let lookup = classify_session_lookup(&cwd, false, lookup_error.as_deref(), || count_sessions_in_dir(&cwd, &ConfigDirScope::All));
        let why = explain_session_lookup(&lookup).unwrap_or_else(|| "undefined".into());
        fail(as_json, &block_id, lookup.status.as_str(), &format!("{name}: {why}"));
    };

    let Some(located) = locate_transcript_file(&session_id, &ConfigDirScope::All)? else {
        fail(
            as_json,
            &block_id,
            "no-transcript",
            &if just_started {
                format!("The Claude in this tab is on session {}, which has nothing in it yet.", js_slice(&session_id, 8))
            } else {
                format!(
                    "Session {} resolved but its transcript is not on disk under any Claude config dir. This is a broken state, not an idle tab.",
                    js_slice(&session_id, 8)
                )
            },
        );
    };

    let turns = match read_assistant_turns(&located.file) {
        Ok(t) => t,
        Err(e) => fail(as_json, &block_id, "unreadable", &format!("Could not read {}: {e}", located.file)),
    };
    let shown = js_tail(&turns, turn_count);

    let backend = located.origin.backend.as_deref().filter(|b| !b.is_empty());
    let config_dir = located.origin.config_dir.as_deref().filter(|c| !c.is_empty());
    let origin = match (backend, config_dir) {
        (Some(b), _) => format!(" backend={b}"),
        (None, Some(c)) => format!(" config_dir={c}"),
        _ => String::new(),
    };

    if as_json {
        let mut m = Map::new();
        put(&mut m, "tab", &name);
        put(&mut m, "block_id", &block_id);
        put(&mut m, "session_id", &session_id);
        put(&mut m, "cwd", &cwd);
        put(&mut m, "transcript", &located.file);
        put_opt(&mut m, "backend", backend);
        put_opt(&mut m, "config_dir", config_dir);
        put(&mut m, "assistant_messages", turns.len());
        let shown: Vec<ClaudeTurn> =
            shown.iter().map(|t| ClaudeTurn { timestamp: t.timestamp.clone(), text: truncate_turn(&t.text, max_chars) }).collect();
        put(&mut m, "turns", shown);
        print_json(m);
        return Ok(());
    }

    println!("# {name}  session={}  cwd={cwd}{origin}", js_slice(&session_id, 8));
    println!("# {} assistant message(s) on record; showing the last {}", turns.len(), shown.len());
    if shown.is_empty() {
        println!("# (none yet — the session has not answered anything)");
        return Ok(());
    }
    for t in &shown {
        println!("\n--- {} ---", t.timestamp.as_deref().unwrap_or("no timestamp"));
        println!("{}", truncate_turn(&t.text, max_chars));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn turns_from_option_positional_or_default() {
        assert_eq!(turn_count(Some(5.0), Some("2")), 5.0);
        assert_eq!(turn_count(None, Some("2")), 2.0);
        assert_eq!(turn_count(None, None), 3.0);
        assert_eq!(turn_count(None, Some("x")), 3.0);
        assert_eq!(turn_count(None, Some("-1")), 3.0);
    }

    #[test]
    fn tail_is_js_slice_of_minus_n() {
        let v = [1, 2, 3, 4];
        assert_eq!(js_tail(&v, 2.0), vec![3, 4]);
        assert_eq!(js_tail(&v, 10.0), vec![1, 2, 3, 4]);
        // slice(-0) is slice(0).
        assert_eq!(js_tail(&v, 0.0), vec![1, 2, 3, 4]);
        // slice(--1) is slice(1).
        assert_eq!(js_tail(&v, -1.0), vec![2, 3, 4]);
        assert_eq!(js_tail(&v, 2.7), vec![3, 4]);
    }

    #[test]
    fn chars_zero_means_no_limit() {
        assert_eq!(max_chars_of(None), None);
        assert_eq!(max_chars_of(Some(0.0)), None);
        assert_eq!(max_chars_of(Some(5.0)), Some(5));
    }

    #[test]
    fn claude_turns_put_the_timestamp_first_and_drop_a_missing_one() {
        let a = serde_json::to_string(&ClaudeTurn { timestamp: Some("t".into()), text: "x".into() }).unwrap();
        assert_eq!(a, r#"{"timestamp":"t","text":"x"}"#);
        let b = serde_json::to_string(&ClaudeTurn { timestamp: None, text: "x".into() }).unwrap();
        assert_eq!(b, r#"{"text":"x"}"#);
    }
}
