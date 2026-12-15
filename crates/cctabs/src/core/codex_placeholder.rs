//! Port of `src/core/codex-placeholder.ts`: the suspended-tab placeholder for a cmd.exe tab (Codex only; Claude
//! placeholders need Git Bash, see `suspend.rs`).
//!
//! Not 1:1, on purpose: the TS placeholder was a Node script run as `node -e eval(…)`. cctabs needs no Node any more,
//! so the placeholder is cctabs itself — the tab runs the hidden internal subcommand [`PLACEHOLDER_ARG`], and
//! [`run_placeholder`] does what the script did: show the marker, wait for a line (Enter, or the wake nonce), delete
//! the registry record, echo the nonce, and run the Codex TUI with the console as its input. The command line still
//! ends in `cctabs-suspended <id>`, which is how `ps` finds a placeholder (`suspend::placeholder_sessions`). The TS
//! tests that decoded the Node script are ported as tests of the encoded payload and of the console device.

use std::io::{BufRead, Write};
use std::process::Stdio;

use anyhow::{bail, Result};
use serde::{Deserialize, Serialize};

use crate::core::codex::{codex_args, CodexArgs, Engine};
use crate::core::open_codex::{cmd_exe_word, decode_payload, encode_payload, launch_codex, self_exe, LaunchPayload};
use crate::core::session_status::SUSPEND_MARKER;
use crate::core::suspend::{PlaceholderSpec, PLACEHOLDER_TAG};

/// The hidden subcommand a cmd.exe placeholder runs: `cctabs __cctabs-codex-placeholder <payload> cctabs-suspended
/// <id>`. Never listed in help.
pub const PLACEHOLDER_ARG: &str = "__cctabs-codex-placeholder";

/// The explicit Windows console input device the TUI is given — never a cwd-relative filename.
pub const CONSOLE_INPUT: &str = r"\\.\CONIN$";

/// What [`PLACEHOLDER_ARG`] carries. JSON, then base64, so cmd sees no user data.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct PlaceholderPayload {
    pub name: String,
    pub record_file: String,
    pub launch: LaunchPayload,
}

/// The cmd.exe placeholder line for `spec`. cmd sees only this program's path, a fixed word, base64 and the session
/// id; the placeholder reads the wake nonce itself.
pub fn cmd_codex_placeholder(spec: &PlaceholderSpec) -> Result<String> {
    cmd_codex_placeholder_with(spec, &self_exe())
}

pub(crate) fn cmd_codex_placeholder_with(spec: &PlaceholderSpec, exe: &str) -> Result<String> {
    if spec.engine != Some(Engine::Codex) {
        bail!("cmd.exe placeholders currently support Codex; use Git Bash for Claude");
    }
    let args = codex_args(&CodexArgs {
        resume_id: Some(spec.session_id.clone()),
        cwd: Some(spec.dir.clone()),
        extra_flags: spec.extra_flags.clone(),
        read_claude_md: spec.read_claude_md,
        ..Default::default()
    })?;
    let payload = PlaceholderPayload {
        name: spec.name.clone(),
        record_file: spec.record_file.clone(),
        launch: LaunchPayload { cwd: Some(spec.dir.clone()).filter(|d| !d.is_empty()), args },
    };
    Ok(format!("{} {PLACEHOLDER_ARG} {} {PLACEHOLDER_TAG} {}", cmd_exe_word(exe), encode_payload(&payload), spec.session_id))
}

/// The wake nonce out of the line read: what follows the last Ctrl-U (readline cleared the line on it; the Windows
/// console passes it through as a character), without the line ending.
pub(crate) fn nonce_of(line: &str) -> String {
    let line = line.trim_end_matches(['\r', '\n']);
    line.rsplit('\x15').next().unwrap_or("").to_string()
}

#[cfg(windows)]
mod console {
    type Handle = *mut core::ffi::c_void;
    #[link(name = "kernel32")]
    extern "system" {
        fn GetStdHandle(which: u32) -> Handle;
        fn GetConsoleMode(h: Handle, mode: *mut u32) -> i32;
        fn SetConsoleMode(h: Handle, mode: u32) -> i32;
        fn SetConsoleCtrlHandler(handler: Option<unsafe extern "system" fn(u32) -> i32>, add: i32) -> i32;
    }
    const STD_OUTPUT_HANDLE: u32 = -11i32 as u32;
    const ENABLE_VIRTUAL_TERMINAL_PROCESSING: u32 = 0x0004;

    unsafe extern "system" fn swallow(ctrl: u32) -> i32 {
        // CTRL_C_EVENT 0, CTRL_BREAK_EVENT 1: handled (ignored). Anything else (close, logoff) takes its default.
        (ctrl <= 1) as i32
    }

    /// Escape sequences on, and Ctrl-C at the prompt ignored. A handler rather than `SetConsoleCtrlHandler(NULL,
    /// TRUE)`: the ignore flag is inherited by child processes, and Codex must still get its own Ctrl-C.
    pub fn prepare() {
        // SAFETY: plain Win32 calls on this process's own standard handle.
        unsafe {
            let out = GetStdHandle(STD_OUTPUT_HANDLE);
            let mut mode = 0u32;
            if GetConsoleMode(out, &mut mode) != 0 {
                SetConsoleMode(out, mode | ENABLE_VIRTUAL_TERMINAL_PROCESSING);
            }
            SetConsoleCtrlHandler(Some(swallow), 1);
        }
    }

    /// A fresh handle on the console input, for the TUI.
    pub fn input() -> std::io::Result<std::fs::File> {
        std::fs::OpenOptions::new()
            .read(true)
            .write(true)
            .open(super::CONSOLE_INPUT)
            .or_else(|_| std::fs::File::open(super::CONSOLE_INPUT))
    }
}

/// `cctabs __cctabs-codex-placeholder <payload> cctabs-suspended <id>`: the placeholder a cmd.exe tab runs. Returns
/// the exit code: Codex's, or 0 when the input closed before a line came.
///
/// The TS closed Node's readline console handle BEFORE spawning the TUI, then reopened the explicit Windows device
/// `\\.\CONIN$`: a pending Windows ReadConsole otherwise steals the TUI's input while the parent blocks in spawnSync —
/// the TUI looks ready, but every send disappears. Here the line is read with one blocking read that has returned
/// before Codex starts, so no read is pending; the TUI still gets a fresh handle on the console device, as before.
pub fn run_placeholder(args: &[String]) -> i32 {
    let payload: PlaceholderPayload = match args.first().map(|a| decode_payload(a)) {
        Some(Ok(p)) => p,
        _ => {
            eprintln!("cctabs: {PLACEHOLDER_ARG} needs its encoded placeholder data");
            return 1;
        }
    };
    #[cfg(windows)]
    console::prepare();
    let mut out = std::io::stdout();
    let _ = writeln!(out, "\x1b[H\x1b[2J\n  {SUSPEND_MARKER} — {}\n    press Enter to resume", payload.name);
    let _ = out.flush();

    let mut line = String::new();
    match std::io::stdin().lock().read_line(&mut line) {
        // The input closed with nothing typed: nothing to wake.
        Ok(0) => return 0,
        Ok(_) => {}
        Err(e) => {
            eprintln!("{e}");
            return 1;
        }
    }
    let nonce = nonce_of(&line);
    let _ = std::fs::remove_file(&payload.record_file);
    let _ = writeln!(out, "\n▶ cctabs: resuming {} ({nonce})", payload.name);
    let _ = out.flush();

    #[cfg(windows)]
    let stdin = match console::input() {
        Ok(f) => Stdio::from(f),
        Err(e) => {
            eprintln!("{e}");
            return 1;
        }
    };
    #[cfg(not(windows))]
    let stdin = Stdio::inherit();
    launch_codex(&payload.launch, stdin)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::core::claude_procs::ProcRow;
    use crate::core::suspend::placeholder_sessions;

    const A: &str = "11111111-1111-1111-1111-111111111111";
    const EXE: &str = r"C:\cctabs\cctabs.exe";

    fn spec(name: &str) -> PlaceholderSpec {
        PlaceholderSpec {
            engine: Some(Engine::Codex),
            session_id: A.into(),
            name: name.into(),
            dir: r"C:\work".into(),
            record_file: r"C:\r.json".into(),
            ..Default::default()
        }
    }
    fn row(pid: u32, ppid: u32, command: &str) -> ProcRow {
        ProcRow { pid, ppid, command: command.into(), ..Default::default() }
    }

    // From codex-parity.test.ts.
    #[test]
    fn cmd_placeholder_keeps_hostile_names_encoded_and_exposes_its_identity_on_argv() {
        let body = cmd_codex_placeholder_with(&spec("%PATH% & \"x\""), EXE).unwrap();
        assert!(!body.contains("%PATH%"));
        assert!(!body.contains('"'));
        assert!(body.ends_with(&format!("cctabs-suspended {A}")));
        assert!(!placeholder_sessions(&[row(10, 1, &body)])[A].woken);
        assert!(placeholder_sessions(&[row(10, 1, &body), row(11, 10, "codex.exe")])[A].woken);
        // And as the tab's cmd sees it.
        assert!(!placeholder_sessions(&[row(9, 1, &format!("cmd.exe /k {body}"))])[A].woken);
    }

    #[test]
    fn cmd_wake_reopens_the_explicit_windows_console_device() {
        assert_eq!(CONSOLE_INPUT, format!("{}{}", ['\\', '\\', '.', '\\'].iter().collect::<String>(), "CONIN$"));
    }

    #[test]
    fn the_payload_resumes_the_session_in_its_directory() {
        let body = cmd_codex_placeholder_with(&spec("x"), EXE).unwrap();
        let words: Vec<&str> = body.split(' ').collect();
        assert_eq!(&words[..2], [EXE, PLACEHOLDER_ARG]);
        let p: PlaceholderPayload = decode_payload(words[2]).unwrap();
        assert_eq!(p.name, "x");
        assert_eq!(p.record_file, r"C:\r.json");
        assert_eq!(p.launch, LaunchPayload { cwd: Some(r"C:\work".into()), args: vec!["resume".into(), "-C".into(), r"C:\work".into(), A.into()] });
    }

    #[test]
    fn claude_is_refused() {
        let s = PlaceholderSpec { engine: None, ..spec("x") };
        assert_eq!(cmd_codex_placeholder_with(&s, EXE).unwrap_err().to_string(), "cmd.exe placeholders currently support Codex; use Git Bash for Claude");
    }

    #[test]
    fn the_nonce_is_what_follows_ctrl_u() {
        assert_eq!(nonce_of("\x15w1234abcd\r\n"), "w1234abcd");
        assert_eq!(nonce_of("junk\x15w1\n"), "w1");
        assert_eq!(nonce_of("\r\n"), "");
    }
}
