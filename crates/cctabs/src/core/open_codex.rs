//! Port of `src/core/open-codex.ts`: open a tab running OpenAI's Codex CLI, and the line that starts it.
//!
//! Not 1:1, on purpose: on Windows the TS launched Codex through an encoded Node bootstrap (`node -e eval(…)`). cctabs
//! needs no Node any more, so that bootstrap is now cctabs itself: the tab runs the hidden internal subcommand
//! [`LAUNCH_ARG`] with the same data (directory and argv) base64-encoded, and [`run_launch`] does what the script did
//! — find Codex (the npm entry first, else a native `codex.exe`), and run it with an argv array, no shell in between.
//! The TS tests that evaluated the bootstrap with a fake `require` are ported as tests of the decoded payload and of
//! [`resolve_codex`] with a fake `where.exe`.

use std::path::Path;
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

use anyhow::{bail, Result};
use base64::Engine as _;
use serde::{Deserialize, Serialize};

use crate::core::adapter::{require_adapter, AdapterMethod, OpenTabOpts, TerminalAdapter};
use crate::core::codex::{codex_args, codex_startup_settled, codex_status, codex_trust_dialog, CodexArgs};
use crate::core::codex_state::{remember_codex, CodexIdentity};
use crate::core::config::{home_dir, load_config};
use crate::core::config_dirs::resolve_path;
use crate::core::open_session::read_tab;
use crate::core::shell::{resolve_tab_shell, shell_quote_arg, tab_launch_argv};
use crate::core::tab_agent::tab_agent;

/// The hidden subcommand a Windows Codex tab runs: `cctabs __cctabs-codex-launch <payload>`. Never listed in help.
pub const LAUNCH_ARG: &str = "__cctabs-codex-launch";

fn sleep(ms: u64) {
    std::thread::sleep(Duration::from_millis(ms));
}

#[derive(Debug, Clone, Default)]
pub struct OpenCodexOptions {
    pub tab_name: String,
    pub dir: String,
    /// The first turn. Passed on argv: Codex runs it at once, nothing is typed.
    pub prompt: Option<String>,
    pub resume_id: Option<String>,
    pub fork_id: Option<String>,
    pub model: Option<String>,
    pub after_active: bool,
    /// `None` = not asked for; `Some(None)` = no colour.
    pub color: Option<Option<String>>,
    /// Keep the calling tab in front (see `open_tab_direct`'s `background`).
    pub background: bool,
}

/// `realpathSync.native`: Node gives a plain drive path on Windows, not the `\\?\` form canonicalize returns.
fn realpath(p: &str) -> String {
    match std::fs::canonicalize(p) {
        Ok(r) => {
            let s = r.to_string_lossy().to_string();
            s.strip_prefix(r"\\?\").map(str::to_string).unwrap_or(s)
        }
        Err(_) => p.to_string(),
    }
}

static USAGE: std::sync::LazyLock<regex::Regex> = std::sync::LazyLock::new(|| regex::Regex::new(r"Usage: codex").unwrap());
static ERROR_LINE: std::sync::LazyLock<regex::Regex> =
    std::sync::LazyLock::new(|| regex::Regex::new(r"(?:^|\n)\s*error:").unwrap());

/// Open a tab running OpenAI's Codex CLI instead of Claude Code.
///
/// Simpler than the Claude path in one way, because the prompt rides on argv: no paste, no confirming it landed, no
/// Enter to land. Codex still shows its folder-trust prompt first in a git folder — even with a prompt on argv — and
/// holds the prompt until it is answered. Its default option IS "Trust and continue" (Claude's default exits), so for
/// the directory the caller named explicitly, cctabs presses Enter once it has seen the cursor there.
pub fn open_codex_session(opts: &OpenCodexOptions) -> Result<String> {
    let requested_dir = match opts.dir.strip_prefix('~') {
        Some(rest) => resolve_path(&format!("{}{rest}", home_dir().to_string_lossy())),
        None => resolve_path(&opts.dir),
    };
    if !Path::new(&requested_dir).exists() {
        bail!("Directory does not exist: {requested_dir}");
    }
    let dir = realpath(&requested_dir);
    let adapter = require_adapter();
    let adapter: &dyn TerminalAdapter = adapter.as_ref();
    if !adapter.implements(AdapterMethod::OpenTabDirect) {
        bail!("Codex tabs need a backend that opens a tab with a command (Tabby with its plugin, or Orca).");
    }

    let shell = resolve_tab_shell();

    let read_claude_md = Path::new(&dir).join("CLAUDE.md").exists() && !Path::new(&dir).join("AGENTS.md").exists();
    let args = CodexArgs {
        prompt: opts.prompt.clone(),
        resume_id: opts.resume_id.clone(),
        fork_id: opts.fork_id.clone(),
        cwd: Some(dir.clone()),
        model: opts.model.clone(),
        read_claude_md,
        extra_flags: Vec::new(),
    };
    let body = codex_launch_body(&args, None, shell.posix, crate::core::shell::platform_name())?;

    let created = adapter
        .open_tab_direct(&OpenTabOpts {
            cwd: dir.clone(),
            title: opts.tab_name.clone(),
            command: shell.command.clone(),
            args: tab_launch_argv(&shell, &body),
            after_active: opts.after_active,
            color: opts.color.clone(),
            background: opts.background,
            workspace: None,
        })
        .unwrap_or_else(|| bail!("Codex tabs need a backend that opens a tab with a command (Tabby with its plugin, or Orca)."))?;
    let (block_id, tab_id) = (created.block_id, created.tab_id);
    if read_claude_md {
        crate::log::info("This folder has a CLAUDE.md and no AGENTS.md, so Codex is told to read CLAUDE.md.");
    }

    let remember = || -> Result<String> {
        if let Some(id) = opts.resume_id.as_deref() {
            remember_codex(
                &CodexIdentity { id: id.to_string(), name: opts.tab_name.clone(), cwd: dir.clone(), tab_id: Some(tab_id.clone()), ..Default::default() },
                None,
            )?;
        } else {
            let seen = adapter.get_all_data().and_then(|data| tab_agent(adapter, &data, &tab_id).map(|_| ()));
            if let Err(e) = seen {
                crate::log::warn(format!("Codex identity not yet saved: {e}"));
            }
        }
        Ok(tab_id.clone())
    };

    // Get past the trust prompt, then confirm Codex is up.
    let deadline = Instant::now() + Duration::from_millis(45_000);
    let mut answered = false;
    let mut frames: Vec<String> = Vec::new();
    while Instant::now() < deadline {
        sleep(700);
        let screen = read_tab(adapter, &block_id, 40);
        if USAGE.is_match(&screen) && ERROR_LINE.is_match(&screen) && codex_status(&screen).is_none() {
            bail!("Codex rejected its launch arguments: {}", screen.trim());
        }
        frames.push(screen.clone());
        if frames.len() > 3 {
            frames.remove(0);
        }
        let trust = codex_trust_dialog(&screen);
        if trust.visible {
            if answered {
                continue;
            }
            if !trust.on_trust {
                crate::log::warn(
                    "Codex is asking whether to trust this folder, and the cursor is not on \"Trust and continue\". Left for you to answer in the tab.",
                );
                return remember();
            }
            sleep(400); // let the dialog's key handler attach
            // Windows can replace this frame with its sandbox setup question. An Enter authorized for folder trust
            // must not answer a different dialog.
            let current = codex_trust_dialog(&read_tab(adapter, &block_id, 40));
            if !current.visible || !current.on_trust {
                frames.clear();
                continue;
            }
            adapter.send_input(&block_id, "\r")?;
            answered = true;
            continue;
        }
        if codex_startup_settled(&frames) {
            return remember();
        }
    }
    crate::log::warn("Could not confirm Codex started within 45s — check the tab. (Signed out? `codex login`.)");
    remember()
}

/// What [`LAUNCH_ARG`] carries: the directory to start in and Codex's argv. JSON, then base64.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct LaunchPayload {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cwd: Option<String>,
    pub args: Vec<String>,
}

pub(crate) fn encode_payload<T: Serialize>(v: &T) -> String {
    base64::engine::general_purpose::STANDARD.encode(serde_json::to_vec(v).unwrap_or_default())
}

pub(crate) fn decode_payload<T: for<'de> Deserialize<'de>>(s: &str) -> Result<T> {
    let bytes = base64::engine::general_purpose::STANDARD.decode(s.trim())?;
    Ok(serde_json::from_slice(&bytes)?)
}

/// This program, as a word cmd.exe runs as a command. Bare when the path needs no quoting; otherwise its 8.3 short
/// form, which has no spaces; quoted only as the last resort. Quotes are avoided because ConPTY's CRT quoting passes
/// an embedded double quote through as `\"`, which cmd does not understand (the reason the TS bootstrap had none).
pub(crate) fn cmd_exe_word(exe: &str) -> String {
    let plain = |s: &str| !s.is_empty() && !s.chars().any(|c| c.is_whitespace() || "&|<>^()%!\"".contains(c));
    if plain(exe) {
        return exe.to_string();
    }
    if let Some(short) = short_path(exe).filter(|s| plain(s)) {
        return short;
    }
    format!("\"{exe}\"")
}

#[cfg(windows)]
fn short_path(p: &str) -> Option<String> {
    use std::os::windows::ffi::{OsStrExt, OsStringExt};
    #[link(name = "kernel32")]
    extern "system" {
        fn GetShortPathNameW(long: *const u16, short: *mut u16, len: u32) -> u32;
    }
    let wide: Vec<u16> = std::ffi::OsStr::new(p).encode_wide().chain(std::iter::once(0)).collect();
    let mut buf = vec![0u16; 1024];
    // SAFETY: both buffers are valid for the lengths given; the input is NUL-terminated.
    let n = unsafe { GetShortPathNameW(wide.as_ptr(), buf.as_mut_ptr(), buf.len() as u32) } as usize;
    if n == 0 || n >= buf.len() {
        return None;
    }
    Some(std::ffi::OsString::from_wide(&buf[..n]).to_string_lossy().to_string())
}

#[cfg(not(windows))]
fn short_path(_p: &str) -> Option<String> {
    None
}

/// This program's path, for a tab to run it again.
pub(crate) fn self_exe() -> String {
    std::env::current_exe().map(|p| p.to_string_lossy().to_string()).unwrap_or_else(|_| "cctabs".to_string())
}

/// The line a tab runs to start Codex. `extra_flags` `None` takes `codex.flags` from the config (the TS
/// `{ extraFlags: loadConfig().codex.flags, ...opts }`); `platform` is Node's spelling (`darwin`, `win32`, …).
///
/// cmd expands %, ! and metacharacters even inside several quoting forms. Keep all user argv out of its parser: on
/// Windows the tab runs cctabs' own [`LAUNCH_ARG`] with the argv base64-encoded, and cctabs starts Codex with an argv
/// array, no shell. The payload contains only base64 characters; newlines stay in JSON.
pub fn codex_launch_body(opts: &CodexArgs, extra_flags: Option<Vec<String>>, posix: bool, platform: &str) -> Result<String> {
    codex_launch_body_with(opts, extra_flags, posix, platform, &self_exe())
}

pub(crate) fn codex_launch_body_with(
    opts: &CodexArgs,
    extra_flags: Option<Vec<String>>,
    posix: bool,
    platform: &str,
    exe: &str,
) -> Result<String> {
    let args = codex_args(&CodexArgs { extra_flags: extra_flags.unwrap_or_else(|| load_config().codex.flags), ..opts.clone() })?;
    if posix && platform != "win32" {
        return Ok(std::iter::once("codex".to_string()).chain(args.iter().map(|a| shell_quote_arg(a))).collect::<Vec<_>>().join(" "));
    }
    // Git Bash also crosses the Windows command-line boundary: literal CRLF and trailing backslashes in its -c script
    // were changed before Codex saw them. Keep user data encoded for BOTH Windows shell paths.
    let payload = encode_payload(&LaunchPayload { cwd: opts.cwd.clone().filter(|c| !c.is_empty()), args });
    // Git Bash gets the path single-quoted; cmd a word with no quotes in it where that can be had (see cmd_exe_word).
    let exe = if posix { shell_quote_arg(exe) } else { cmd_exe_word(exe) };
    Ok(format!("{exe} {LAUNCH_ARG} {payload}"))
}

/// The first non-empty line of `where.exe`'s answer.
pub(crate) fn first_path(stdout: &str) -> Option<String> {
    stdout.split('\n').map(|p| p.trim()).find(|p| !p.is_empty()).map(str::to_string)
}

/// `where.exe <name>`, first hit.
fn where_exe(name: &str) -> Option<String> {
    let out = Command::new("where.exe").arg(name).stderr(Stdio::null()).output().ok()?;
    first_path(&String::from_utf8_lossy(&out.stdout))
}

/// Windows `path.dirname` + `path.join`, on any host (only ever run on Windows; tested everywhere).
fn win_join(file: &str, parts: &[&str]) -> String {
    let dir = match file.rfind(['\\', '/']) {
        Some(i) => &file[..i],
        None => ".",
    };
    std::iter::once(dir).chain(parts.iter().copied()).collect::<Vec<_>>().join("\\")
}

/// How to start Codex: the npm package's JS entry under Node where Codex came from npm (its `codex.cmd` shim would put
/// the argv through cmd again), else a native `codex.exe`. `None` when neither is on PATH.
pub(crate) fn resolve_codex(find: &dyn Fn(&str) -> Option<String>, exists: &dyn Fn(&str) -> bool) -> Option<(String, Vec<String>)> {
    if let Some(shim) = find("codex.cmd") {
        let entry = win_join(&shim, &["node_modules", "@openai", "codex", "bin", "codex.js"]);
        if exists(&entry) {
            // The TS ran the entry with its own Node (`process.execPath`). Node is on PATH where npm installed Codex;
            // nvm-style installs keep it beside the shim.
            let beside = win_join(&shim, &["node.exe"]);
            let node = find("node.exe").or_else(|| exists(&beside).then_some(beside));
            if let Some(node) = node {
                return Some((node, vec![entry]));
            }
        }
    }
    find("codex.exe").map(|native| (native, Vec::new()))
}

/// Start Codex as the payload says, with `stdin` as its input, and return its exit code (1 when it has none).
pub(crate) fn launch_codex(p: &LaunchPayload, stdin: Stdio) -> i32 {
    if let Some(cwd) = p.cwd.as_deref() {
        if let Err(e) = std::env::set_current_dir(cwd) {
            eprintln!("{e}");
            return 1;
        }
    }
    let Some((program, prefix)) = resolve_codex(&where_exe, &|f| Path::new(f).exists()) else {
        eprintln!("Codex was not found on PATH. Install it with npm i -g @openai/codex");
        return 1;
    };
    match Command::new(&program).args(prefix).args(&p.args).stdin(stdin).stdout(Stdio::inherit()).stderr(Stdio::inherit()).status() {
        Ok(s) => s.code().unwrap_or(1),
        Err(e) => {
            eprintln!("{e}");
            1
        }
    }
}

/// `cctabs __cctabs-codex-launch <payload>`: what a Windows Codex tab runs. Returns the exit code.
pub fn run_launch(args: &[String]) -> i32 {
    let payload: LaunchPayload = match args.first().map(|a| decode_payload(a)) {
        Some(Ok(p)) => p,
        _ => {
            eprintln!("cctabs: {LAUNCH_ARG} needs its encoded launch data");
            return 1;
        }
    };
    launch_codex(&payload, Stdio::inherit())
}

#[cfg(test)]
mod tests {
    use super::*;

    const EXE: &str = r"C:\cctabs\cctabs.exe";

    fn body(prompt: &str, posix: bool, platform: &str) -> String {
        let o = CodexArgs { prompt: Some(prompt.into()), ..Default::default() };
        codex_launch_body_with(&o, Some(vec![]), posix, platform, EXE).unwrap()
    }
    fn payload_of(body: &str) -> LaunchPayload {
        let word = body.rsplit(' ').next().unwrap();
        decode_payload(word).unwrap()
    }

    #[test]
    fn windows_launch_keeps_hostile_argv_out_of_cmd_and_round_trips() {
        let prompt = "quotes \" and ' %PATH% ^ & | ! bang\nsecond\r\nline \\ trailing\\";
        let b = body(prompt, false, "win32");
        assert!(!b.contains(prompt));
        // Real Tabby on Windows preserves embedded double quotes on the command line; cmd does not understand them.
        assert!(!b.contains('"'));
        assert_eq!(b, format!("{EXE} {LAUNCH_ARG} {}", b.rsplit(' ').next().unwrap()));
        let p = payload_of(&b);
        let find = |name: &str| match name {
            "codex.cmd" => first_path("C:\\npm\\codex.cmd\r\nC:\\other\\codex.cmd\r\n"),
            "node.exe" => Some("C:\\node\\node.exe".to_string()),
            _ => None,
        };
        let exists = |f: &str| {
            assert!(f == r"C:\npm\node_modules\@openai\codex\bin\codex.js" || f.ends_with("node.exe"));
            true
        };
        let (program, prefix) = resolve_codex(&find, &exists).unwrap();
        assert_eq!(program, r"C:\node\node.exe");
        assert_eq!(prefix, [r"C:\npm\node_modules\@openai\codex\bin\codex.js"]);
        assert_eq!(p.args.last().unwrap(), prompt);
    }

    #[test]
    fn windows_git_bash_keeps_prompt_data_out_and_supports_a_native_codex_exe() {
        let prompt = "quotes \" and ' %PATH% ^ & | !\r\ntrailing \\\\";
        let b = body(prompt, true, "win32");
        assert!(!b.contains(prompt));
        assert!(!b.contains('"'));
        assert!(b.starts_with(&format!("{} {LAUNCH_ARG} ", shell_quote_arg(EXE))));
        let p = payload_of(&b);
        let find = |name: &str| if name == "codex.exe" { first_path("C:\\native path\\codex.exe\r\n") } else { first_path("") };
        let (program, prefix) = resolve_codex(&find, &|_| false).unwrap();
        assert_eq!(program, r"C:\native path\codex.exe");
        let argv: Vec<String> = prefix.into_iter().chain(p.args).collect();
        assert_eq!(argv, [prompt]);
    }

    #[test]
    fn macos_posix_launches_keep_using_the_installed_codex_command() {
        assert_eq!(body("hello", true, "darwin"), "codex 'hello'");
    }

    #[test]
    fn launch_payload_carries_the_directory() {
        let o = CodexArgs { cwd: Some(r"C:\work dir".into()), resume_id: Some("abc".into()), ..Default::default() };
        let b = codex_launch_body_with(&o, Some(vec![]), false, "win32", EXE).unwrap();
        assert_eq!(payload_of(&b), LaunchPayload { cwd: Some(r"C:\work dir".into()), args: vec!["resume".into(), "-C".into(), r"C:\work dir".into(), "abc".into()] });
    }

    #[test]
    fn neither_npm_nor_native_codex_is_none() {
        assert_eq!(resolve_codex(&|_| None, &|_| true), None);
    }

    #[test]
    fn cmd_exe_word_quotes_only_when_it_must() {
        assert_eq!(cmd_exe_word(EXE), EXE);
        if !cfg!(windows) {
            assert_eq!(cmd_exe_word(r"C:\Program Files\cctabs.exe"), r#""C:\Program Files\cctabs.exe""#);
        }
    }
}
