//! Port of `src/commands/new.ts`: open a new tab with an agent in it (Claude, Codex or another harness), optionally
//! resuming a session, in a fresh worktree, with a first prompt, or suspended.
//!
//! The TS had no test file. The option checks it ran before opening anything are pulled out into [`check_options`]
//! so they can be tested without a terminal.

use std::path::Path;

use crate::cli::{Arg, Command, Ctx};
use crate::core::adapter::require_adapter;
use crate::core::backends::{backend_env_with_marker, list_backends, resolve_backend, resolve_backend_name};
use crate::core::codex::Engine;
use crate::core::colors::resolve_color_preference;
use crate::core::config::{apply_prefix, home_dir, keep_caller_in_front, load_config};
use crate::core::config_dirs::{resolve_path, ConfigDirScope};
use crate::core::engine::launch_engine;
use crate::core::handoff::build_path_handoff;
use crate::core::harness::{harness_unsupported, parse_harness, Harness};
use crate::core::open_codex::{open_codex_session, OpenCodexOptions};
use crate::core::open_harness::{open_harness_session, OpenHarnessOptions};
use crate::core::open_session::{open_session, OpenSessionOptions};
use crate::core::session::{expand_session_id, path_to_project_slug};
use crate::core::suspend::SuspendRecord;
use crate::core::suspend_ops::open_placeholder_tab;
use crate::core::tab_match::{name_clash_warning, tabs_named};
use crate::core::transcript::locate_transcript_file;
use crate::core::worktree::{setup_worktree, WorktreeSetup};
use crate::log;

/// `TAB_COLOR_NAMES.join(', ')` baked into the description (a test keeps them in step).
const COLOR_DESCRIPTION: &str = "Tab colour: blue, green, orange, purple, red, yellow, none or a hex value like \"#0275d8\". Defaults to the backend preset's `color`, else `[defaults] color`.";

pub const COMMAND: Command = Command {
    name: "new",
    description: "Open a new tab with the calling session’s engine (Claude outside an agent session). Usage: cctabs new <name> [dir] (dir defaults to cwd). From an agent, run it as its own Bash call — no `cd …;`, `; echo` or second `cctabs new` chained to it — so a `Bash(cctabs:*)` allow rule covers it.",
    args: &[
        Arg::positional("name", "Tab name"),
        // `dir` is read from ctx.positionals, deliberately NOT declared: gunshi treated every declared positional as
        // required, so declaring it made `cctabs new <name>` fail despite the documented cwd default.
        Arg::string("workspace", "Target workspace").short('w'),
        Arg::boolean("worktree", "Launch claude with --worktree <name> for isolated branch work").short('W'),
        Arg::string("file", "Send initial prompt from file once Claude is ready").short('f'),
        Arg::string("prompt", "Send initial prompt text once Claude is ready").short('p'),
        Arg::string("path", "Hand the new session this file PATH as its opening instruction and let it read the file itself, instead of pasting the contents through the prompt line. Same handoff as `cctabs send --path`, and the right choice for anything large. NOTE: no short flag — `-p` is `--prompt` here, while on `send` it is `--path`."),
        Arg::string("resume", "Resume an existing Claude session ID (passes --resume <id> to claude). Mutually exclusive with --prompt/--file.").short('r'),
        Arg::string("backend", "Backend preset (e.g. kimi, qwen-cloud, qwen-next-local, gpt-oss). Defaults to the CURRENT session's backend if any (via CCTABS_ACTIVE_BACKEND) — pass -b anthropic to force the default back explicitly. Run `cctabs backends` to list.").short('b'),
        Arg::string("model", "Override the model name (passed as --model to Claude or -m to Codex). Useful with --backend ollama-local.").short('m'),
        Arg::string("color", COLOR_DESCRIPTION).short('c'),
        Arg::string("engine", "Engine: claude, codex, opencode, opencode2, pi, omp, hermes or grok. Defaults to the calling agent, else Claude; an explicit --backend selects Claude. --resume uses that engine’s session ID; Codex --model passes -m.").short('e'),
        Arg::boolean("background", "Keep the tab you ran this from in front; the new tab opens and starts behind it. Default from `[defaults] background` in the config. Needs Tabby plugin 0.2.1+ (`tab-focus`) or Orca.").short('B'),
        Arg::boolean("foreground", "Switch to the new tab (the default), overriding `[defaults] background`."),
        Arg::boolean("suspended", "Open the tab SUSPENDED (needs --resume): named and holding the session, but running a placeholder instead of its agent until woken by Enter, `cctabs resume`/`wake`, or `cctabs send`.").short('s'),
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

/// JS truthiness of an optional string.
fn truthy(v: Option<&str>) -> bool {
    v.is_some_and(|s| !s.is_empty())
}

/// `dir.replace(/^~/, homedir())`.
fn expand_home(dir: &str) -> String {
    match dir.strip_prefix('~') {
        Some(rest) => format!("{}{rest}", home_dir().to_string_lossy()),
        None => dir.to_string(),
    }
}

/// What was asked for, as far as the checks before any work need it.
#[derive(Debug, Clone, Copy, Default)]
pub(crate) struct NewOptions<'a> {
    pub harness: Option<Harness>,
    pub engine: Option<Engine>,
    /// `--engine` as typed.
    pub engine_input: Option<&'a str>,
    pub explicit_backend: Option<&'a str>,
    pub suspended: bool,
    pub worktree: bool,
    pub prompt: Option<&'a str>,
    pub file: Option<&'a str>,
    pub path: Option<&'a str>,
    /// Non-empty `--resume`.
    pub resume: Option<&'a str>,
}

/// The refusals `new` makes before loading config or touching anything, in the TS order. Pure.
pub(crate) fn check_options(o: &NewOptions) -> Result<(), String> {
    if let Some(h) = o.harness {
        let h = h.as_str();
        if truthy(o.explicit_backend) {
            return Err(format!("--backend picks a Claude backend preset; it does not apply to --engine {h}."));
        }
        if o.suspended || o.worktree || o.path.is_some() {
            return Err(format!("--engine {h} opens a tab with an optional --prompt, --file, --resume or --model; --suspended, --worktree and --path are Claude and Codex only for now."));
        }
        if o.resume.is_some() && (o.prompt.is_some() || o.file.is_some()) {
            return Err("--resume cannot be combined with --prompt or --file.".into());
        }
        if o.prompt.is_some() && o.file.is_some() {
            return Err("Pick one initial prompt source — --prompt or --file.".into());
        }
        return Ok(());
    }
    let Some(engine) = o.engine else {
        return Err(format!(
            "Unknown --engine \"{}\". Use claude, codex, opencode, opencode2, pi, omp, hermes or grok.",
            o.engine_input.unwrap_or("undefined")
        ));
    };
    if engine == Engine::Codex && truthy(o.explicit_backend) {
        return Err("--backend picks a Claude backend preset; it does not apply to --engine codex.".into());
    }
    if o.suspended && o.resume.is_none() {
        return Err("--suspended needs --resume <session-id>: a suspended tab holds an existing session until it is woken. For a fresh session, just `cctabs new`.".into());
    }
    if o.suspended && (truthy(o.prompt) || truthy(o.file) || truthy(o.path)) {
        return Err("--suspended cannot be combined with --prompt, --file or --path — nothing is running to receive them. Suspend it, then `cctabs send` wakes it and delivers.".into());
    }
    Ok(())
}

/// The checks after config is loaded (the TS ran them there; the order of messages is kept). Pure.
pub(crate) fn check_prompt_sources(o: &NewOptions) -> Result<(), String> {
    if o.resume.is_some() && (truthy(o.prompt) || truthy(o.file) || truthy(o.path)) {
        return Err("--resume cannot be combined with --prompt, --file or --path (you cannot send an initial prompt to a resumed session via this path).".into());
    }
    let sources: Vec<&str> = [(o.prompt, "--prompt"), (o.file, "--file"), (o.path, "--path")]
        .into_iter()
        .filter(|(v, _)| v.is_some())
        .map(|(_, n)| n)
        .collect();
    if sources.len() > 1 {
        return Err(format!("Pick one initial prompt source — {} were all given.", sources.join(", ")));
    }
    Ok(())
}

/// `cctabs-prompt-<ms>.txt` in the temp dir.
fn temp_prompt_file() -> String {
    let ms = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|d| d.as_millis()).unwrap_or(0);
    std::env::temp_dir().join(format!("cctabs-prompt-{ms}.txt")).to_string_lossy().to_string()
}

fn worktree_note(name: &str, wt: Option<&WorktreeSetup>) -> String {
    match wt {
        Some(wt) => format!(" (worktree: .claude/worktrees/{name} @ {})", short8(&wt.base_sha)),
        None => String::new(),
    }
}

fn run(ctx: &Ctx) -> anyhow::Result<()> {
    let name = ctx.pos(1).unwrap_or("").to_string();
    let dir = match ctx.pos(2) {
        Some(d) => d.to_string(),
        None => std::env::current_dir().map(|p| p.to_string_lossy().to_string()).unwrap_or_default(),
    };
    let workspace = ctx.str("workspace");
    let use_worktree = ctx.flag("worktree");
    let prompt_file = ctx.str("file");
    let prompt_text = ctx.str("prompt");
    let handoff_path = ctx.str("path");
    let resume_id = ctx.str("resume").filter(|s| !s.is_empty());
    let explicit_backend = ctx.str("backend");
    let backend_name = resolve_backend_name(explicit_backend);
    let inherited_backend = !truthy(explicit_backend) && backend_name.is_some();
    let model_override = ctx.str("model").map(str::to_string);
    let color_input = ctx.str("color");
    let suspended = ctx.flag("suspended");
    if name.is_empty() {
        log::fail("Tab name is required");
    }
    let engine_input = ctx.str("engine");
    let harness = parse_harness(engine_input);
    let engine = if harness.is_some() { Some(Engine::Codex) } else { launch_engine(engine_input, explicit_backend, None) };
    let opts = NewOptions {
        harness,
        engine,
        engine_input,
        explicit_backend,
        suspended,
        worktree: use_worktree,
        prompt: prompt_text,
        file: prompt_file,
        path: handoff_path,
        resume: resume_id,
    };
    if let Err(m) = check_options(&opts) {
        log::fail(m);
    }

    if let Some(harness) = harness {
        let config = load_config();
        let background = keep_caller_in_front(ctx.flag("background"), ctx.flag("foreground"), &config);
        let display_name = apply_prefix(&name, &config.defaults.prefix);
        let color = match resolve_color_preference(color_input, None, Some(&config.defaults.color)) {
            Ok(c) => c,
            Err(e) => log::fail(e.to_string()),
        };
        let prompt = match prompt_file {
            Some(f) => Some(std::fs::read_to_string(f)?.trim_end().to_string()),
            None => prompt_text.map(str::to_string),
        };
        if let Some(m) = harness_unsupported(harness, prompt.as_deref(), model_override.as_deref()) {
            log::fail(m);
        }
        match open_harness_session(&OpenHarnessOptions {
            engine: harness,
            tab_name: display_name.clone(),
            dir: dir.clone(),
            prompt,
            resume_id: resume_id.map(str::to_string),
            model: model_override.clone(),
            after_active: true,
            color,
            background,
        }) {
            Ok(tab_id) => {
                let rs = resume_id.map(|r| format!(" resume {}…", short8(r))).unwrap_or_default();
                log::success(format!("Tab \"{display_name}\" [{}] → {}{rs} at {dir}", short8(&tab_id), harness.label()));
            }
            Err(e) => log::fail(e.to_string()),
        }
        return Ok(());
    }
    let engine = engine.expect("checked by check_options");

    let config = load_config();
    let background = keep_caller_in_front(ctx.flag("background"), ctx.flag("foreground"), &config);

    // Prefix (if configured) rides on the tab title + `claude --name` only — the raw `name` still drives the worktree
    // branch/dir so those stay clean.
    let display_name = apply_prefix(&name, &config.defaults.prefix);

    if let Err(m) = check_prompt_sources(&opts) {
        log::fail(m);
    }

    let mut resolved_session_id: Option<String> = None;
    if let Some(resume_id) = resume_id {
        if engine == Engine::Codex {
            resolved_session_id = Some(resume_id.to_string());
        } else {
            let abs_dir = resolve_path(&expand_home(&dir));
            let expanded = match expand_session_id(resume_id, Some(&abs_dir), &ConfigDirScope::All)? {
                Some(e) => Some(e),
                None => expand_session_id(resume_id, None, &ConfigDirScope::All)?,
            };
            if let Some(e) = expanded {
                resolved_session_id = Some(e);
            } else {
                let slug = path_to_project_slug(&abs_dir);
                let expected = home_dir().join(".claude").join("projects").join(slug).join(format!("{resume_id}.jsonl"));
                if !expected.exists() {
                    log::warn(format!(
                        "Session ID \"{resume_id}\" not found in ~/.claude/projects/ — proceeding anyway (claude will error if invalid)."
                    ));
                }
                resolved_session_id = Some(resume_id.to_string());
            }
        }
    }

    let mut env_vars: Option<Vec<(String, String)>> = None;
    let mut resolved_model = model_override.clone();
    let mut backend_color: Option<String> = None;
    if let (Some(bname), Engine::Claude) = (&backend_name, engine) {
        let Some(backend) = resolve_backend(bname) else {
            log::error(format!("Unknown backend \"{bname}\". Available:"));
            for (n, d) in list_backends() {
                log::log(format!("  {n:<22} {d}"));
            }
            std::process::exit(1);
        };
        env_vars = Some(backend_env_with_marker(bname, &backend));
        if resolved_model.is_none() && !backend.model.is_empty() {
            resolved_model = Some(backend.model.clone());
        }
        backend_color = backend.color.clone();
    }

    // Validate before doing any work — a bad colour should cost nothing, not leave a worktree and a tab behind.
    let color = match resolve_color_preference(color_input, backend_color.as_deref(), Some(&config.defaults.color)) {
        Ok(c) => c,
        Err(e) => log::fail(e.to_string()),
    };

    // If prompt text provided, write to temp file so we can pass it via --file
    let mut initial_prompt_file: Option<String> = None;
    if let Some(text) = prompt_text.filter(|s| !s.is_empty()) {
        let f = temp_prompt_file();
        std::fs::write(&f, text)?;
        initial_prompt_file = Some(f);
    } else if let Some(hp) = handoff_path.filter(|s| !s.is_empty()) {
        // Deliver the PATH, not the contents — the same handoff `send --path` performs, so a session that learned the
        // pattern there can reach for it here. Checked before the tab is opened: a tab pointed at a file that isn't
        // there is worse than no tab, because it looks like it worked.
        let abs = resolve_path(hp);
        if !Path::new(&abs).exists() {
            log::fail(format!("--path {abs} does not exist. The new session would be handed a path to nothing."));
        }
        let f = temp_prompt_file();
        std::fs::write(&f, build_path_handoff(&abs))?;
        initial_prompt_file = Some(f);
    } else if let Some(pf) = prompt_file.filter(|s| !s.is_empty()) {
        initial_prompt_file = Some(pf.to_string());
    }

    // When --worktree is requested, create the worktree explicitly here so it's anchored to the target repo's current
    // HEAD. Delegating to `claude --worktree` can branch from the upstream tracking ref (or other unexpected commit)
    // when local commits aren't pushed — silently producing a stale-base worktree.
    let mut session_dir = dir.clone();
    let mut worktree_info: Option<WorktreeSetup> = None;
    if use_worktree {
        match setup_worktree(&dir, &name) {
            Ok(wt) => {
                session_dir = wt.worktree_path.clone();
                if wt.created {
                    let branch_note =
                        if wt.reused_branch { format!(" (reused existing branch {})", wt.branch_name) } else { String::new() };
                    log::info(format!("Worktree created at {} (base {}){branch_note}", wt.worktree_path, short8(&wt.base_sha)));
                    if wt.base_sha != wt.parent_head_sha {
                        log::warn(format!(
                            "Worktree base {} differs from {dir} HEAD {} — branch '{}' already existed and was checked out at its prior tip.",
                            short8(&wt.base_sha),
                            short8(&wt.parent_head_sha),
                            wt.branch_name
                        ));
                    }
                } else {
                    log::info(format!("Worktree already present at {} (base {}) — reusing", wt.worktree_path, short8(&wt.base_sha)));
                }
                worktree_info = Some(wt);
            }
            Err(e) => log::fail(e.to_string()),
        }
    }

    // Best-effort: a terminal we can't list now is the open's problem to report.
    {
        let probe = require_adapter();
        if let Ok(data) = probe.get_all_data() {
            probe.close_socket();
            let clashes = tabs_named(&display_name, &data.tab_names, None);
            if let Some(clash) = name_clash_warning(&display_name, &clashes, &data.tab_names) {
                log::warn(clash);
            }
        }
        // never block a new tab on the warning
    }

    if suspended {
        let sid = resolved_session_id.clone().unwrap_or_default();
        let located = if engine == Engine::Claude { locate_transcript_file(&sid, &ConfigDirScope::All).ok().flatten() } else { None };
        let backend = if engine == Engine::Claude {
            backend_name.clone().filter(|b| !b.is_empty()).or_else(|| located.as_ref().and_then(|l| l.origin.backend.clone()))
        } else {
            None
        };
        let rec = SuspendRecord {
            engine: Some(engine),
            session_id: sid.clone(),
            name: display_name.clone(),
            dir: resolve_path(&expand_home(&session_dir)),
            backend,
            config_dir: located.as_ref().and_then(|l| l.origin.config_dir.clone()),
            ..Default::default()
        };
        match open_placeholder_tab(require_adapter().as_ref(), &rec, true, color) {
            Ok(tab_id) => log::success(format!(
                "⏸ Tab \"{display_name}\" [{}] suspended on {}… at {dir} — wakes on Enter, `cctabs resume`, or `cctabs send`",
                short8(&tab_id),
                short8(&sid)
            )),
            Err(e) => log::fail(e.to_string()),
        }
        return Ok(());
    }

    if engine == Engine::Codex {
        let prompt = match &initial_prompt_file {
            Some(f) => Some(std::fs::read_to_string(f)?.trim_end().to_string()),
            None => None,
        };
        match open_codex_session(&OpenCodexOptions {
            tab_name: display_name.clone(),
            dir: session_dir.clone(),
            prompt,
            resume_id: resolved_session_id.clone(),
            model: model_override.clone(),
            after_active: true,
            color,
            background,
            ..Default::default()
        }) {
            Ok(tab_id) => {
                let wt = worktree_note(&name, worktree_info.as_ref());
                let rs = resolved_session_id.as_deref().map(|r| format!(" resume {}…", short8(r))).unwrap_or_default();
                log::success(format!("Tab \"{display_name}\" [{}] → codex{rs} at {dir}{wt}", short8(&tab_id)));
            }
            Err(e) => log::fail(e.to_string()),
        }
        return Ok(());
    }

    let claude_cmd = match &resolved_session_id {
        Some(sid) => format!("claude --resume {sid} --name {}", json_str(&display_name)),
        None => "claude".to_string(),
    };

    let tab_id = open_session(&OpenSessionOptions {
        tab_name: display_name.clone(),
        dir: session_dir,
        claude_cmd,
        workspace_query: workspace.map(str::to_string),
        initial_prompt_file,
        env_vars,
        model_override: resolved_model.clone(),
        after_active: true,
        color,
        background,
        ..Default::default()
    })?;
    let wt = worktree_note(&name, worktree_info.as_ref());
    let be = match &backend_name {
        Some(n) => format!(
            " [backend: {n}{}{}]",
            if inherited_backend { " (inherited)" } else { "" },
            resolved_model.as_deref().map(|m| format!(" → {m}")).unwrap_or_default()
        ),
        None => String::new(),
    };
    let rs = resolved_session_id.as_deref().map(|r| format!(" --resume {}…", short8(r))).unwrap_or_default();
    log::success(format!("Tab \"{display_name}\" [{}] → claude{rs} at {dir}{wt}{be}", short8(&tab_id)));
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
                "Tab colour: {} or a hex value like \"#0275d8\". Defaults to the backend preset's `color`, else `[defaults] color`.",
                tab_color_names().join(", ")
            )
        );
    }

    fn ctx(a: &[&str]) -> Ctx {
        let argv: Vec<String> = a.iter().map(|s| s.to_string()).collect();
        match parse("new", COMMAND.args, &argv) {
            Parsed::Run(c) => c,
            other => panic!("{other:?}"),
        }
    }

    #[test]
    fn dir_is_an_undeclared_optional_positional() {
        let c = ctx(&["new", "api"]);
        assert_eq!(c.pos(1), Some("api"));
        assert_eq!(c.pos(2), None);
        let c = ctx(&["new", "api", "~/src", "-s", "-r", "abc", "-W"]);
        assert_eq!(c.pos(2), Some("~/src"));
        assert!(c.flag("suspended") && c.flag("worktree"));
        assert_eq!(c.str("resume"), Some("abc"));
        // `-p` is --prompt here, and --path has no short.
        let c = ctx(&["new", "api", "-p", "hi"]);
        assert_eq!(c.str("prompt"), Some("hi"));
    }

    fn base() -> NewOptions<'static> {
        NewOptions { engine: Some(Engine::Claude), ..Default::default() }
    }

    #[test]
    fn refuses_combinations_before_any_work() {
        assert_eq!(check_options(&base()), Ok(()));
        assert_eq!(
            check_options(&NewOptions { engine: None, engine_input: Some("vim"), ..base() }),
            Err("Unknown --engine \"vim\". Use claude, codex, opencode, opencode2, pi, omp, hermes or grok.".into())
        );
        assert_eq!(
            check_options(&NewOptions { engine: Some(Engine::Codex), explicit_backend: Some("kimi"), ..base() }),
            Err("--backend picks a Claude backend preset; it does not apply to --engine codex.".into())
        );
        assert!(check_options(&NewOptions { suspended: true, ..base() }).unwrap_err().starts_with("--suspended needs --resume"));
        assert!(check_options(&NewOptions { suspended: true, resume: Some("x"), prompt: Some("hi"), ..base() })
            .unwrap_err()
            .starts_with("--suspended cannot be combined"));
        assert_eq!(check_options(&NewOptions { suspended: true, resume: Some("x"), ..base() }), Ok(()));
    }

    #[test]
    fn harness_refusals() {
        let h = |o: NewOptions<'static>| NewOptions { harness: Some(Harness::Pi), engine: Some(Engine::Codex), ..o };
        assert_eq!(
            check_options(&h(NewOptions { explicit_backend: Some("kimi"), ..base() })),
            Err("--backend picks a Claude backend preset; it does not apply to --engine pi.".into())
        );
        assert!(check_options(&h(NewOptions { worktree: true, ..base() })).unwrap_err().starts_with("--engine pi opens a tab"));
        assert_eq!(
            check_options(&h(NewOptions { resume: Some("x"), file: Some("f"), ..base() })),
            Err("--resume cannot be combined with --prompt or --file.".into())
        );
        assert_eq!(
            check_options(&h(NewOptions { prompt: Some("a"), file: Some("f"), ..base() })),
            Err("Pick one initial prompt source — --prompt or --file.".into())
        );
        assert_eq!(check_options(&h(NewOptions { prompt: Some("a"), ..base() })), Ok(()));
    }

    #[test]
    fn one_prompt_source() {
        assert!(check_prompt_sources(&NewOptions { resume: Some("x"), path: Some("p"), ..base() })
            .unwrap_err()
            .starts_with("--resume cannot be combined with --prompt, --file or --path"));
        assert_eq!(
            check_prompt_sources(&NewOptions { prompt: Some(""), file: Some("f"), path: Some("p"), ..base() }),
            Err("Pick one initial prompt source — --prompt, --file, --path were all given.".into())
        );
        assert_eq!(check_prompt_sources(&NewOptions { file: Some("f"), ..base() }), Ok(()));
    }

    #[test]
    fn expands_a_leading_tilde_only() {
        let home = home_dir().to_string_lossy().to_string();
        assert_eq!(expand_home("~/x"), format!("{home}/x"));
        assert_eq!(expand_home("/a/~b"), "/a/~b");
    }
}
