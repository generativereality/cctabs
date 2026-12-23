//! Telling the terminal how to bring a tab's conversation back after a restart: OSC 7577, which herdr-core reads
//! (docs: `hc run --keep`). A program in the terminal reports a command line for a process it names; when that process
//! is lost with the machine or the core, the terminal runs the command in its place.
//!
//! Claude Code doesn't report one itself, so a tab cctabs opens in such a terminal starts a small watcher beside
//! Claude: this program again, hidden behind [`WATCH_ARG`]. It finds the Claude under the tab's shell, reads which
//! conversation it is on from Claude Code's own registry of live processes, and reports `claude --resume <that>` with
//! the flags and environment of the tab, the account's CLAUDE_CONFIG_DIR among them. `/clear` and `/resume` move a
//! Claude to another conversation; the watcher sees that and reports again. It ends with its Claude.
//!
//! The report names the watcher as its owner. Quit Claude and the watcher ends, and the report with it, so a tab left
//! at a shell comes back as a shell. It is not Claude's own process, because herdr-core won't bring a tab back while
//! the owner still runs: a core restarted at once finds a Claude that takes a second to shut down, and leaves a bare
//! shell. The watcher ends the moment its terminal is gone, and the returning tab waits for the old Claude instead. A
//! suspended tab reports its waiting shell, and comes back asleep.

use std::io::{IsTerminal, Write};
use std::sync::LazyLock;
use std::time::{Duration, Instant};

use base64::Engine as _;
use regex::Regex;
use sha2::{Digest, Sha256};

use crate::core::adapter::TerminalAdapter;
use crate::core::claude_procs::{claude_procs_of, descendants_of, read_process_table, registered_session_of, rows_or_unknown};
use crate::core::config_dirs::ConfigDirScope;
use crate::core::herdr_app::CAP_RESUME_REPORT;
use crate::core::shell::{resolve_tab_shell, shell_quote_arg, tab_launch_argv, TabShell};
use crate::core::tab_exit::pid_alive;
use crate::core::transcript::locate_transcript_file;

/// `cctabs __resume-watch <shell pid> <shell> <claude line>`: the watcher. Hidden, never listed in help.
pub const WATCH_ARG: &str = "__resume-watch";
/// `cctabs __resume-after <pid>`: wait for a Claude that is still shutting down. Hidden.
pub const AFTER_ARG: &str = "__resume-after";
/// `cctabs __resume-asleep <shell pid> <session id>`: one report for a suspended tab.
pub const ASLEEP_ARG: &str = "__resume-asleep";
/// `cctabs __resume-clear <shell pid>`: take a report back.
pub const CLEAR_ARG: &str = "__resume-clear";
/// `cctabs __sleep <session id>`: what a suspended tab comes back as.
pub const SLEEP_ARG: &str = "__sleep";

const TOKEN: &str = "OSC7577_TOKEN";
/// The terminal drops a longer report.
const MAX_REPORT: usize = 8192;

/// Whether tabs opened in this terminal report how to resume them. Unix only: the watcher writes to the tab's tty.
pub fn reports_resume(adapter: &dyn TerminalAdapter) -> bool {
    cfg!(unix) && adapter.backend_capabilities().is_some_and(|c| c.iter().any(|t| t == CAP_RESUME_REPORT))
}

/// This program's path, for a command line that runs later.
pub fn self_exe() -> String {
    std::env::current_exe().map(|p| p.to_string_lossy().into_owned()).unwrap_or_else(|_| "cctabs".into())
}

/// `line` with the watcher started ahead of it: a child of the tab's shell, which the terminal requires of an owner.
/// Job control is off for just that, so an interactive shell doesn't announce it.
pub fn watched_line(exe: &str, shell: &TabShell, line: &str) -> String {
    let q = shell_quote_arg;
    format!("set +m; {{ {} {WATCH_ARG} $$ {} {} </dev/null >/dev/null 2>&1 & }} 2>/dev/null; set -m; {line}", q(exe), q(&shell.command), q(line))
}

/// A resume that is typed into a shell the tab already has: watched as well, where the terminal takes reports.
pub fn typed_line(adapter: &dyn TerminalAdapter, line: &str) -> String {
    let shell = resolve_tab_shell();
    if shell.posix && reports_resume(adapter) {
        watched_line(&self_exe(), &shell, line)
    } else {
        line.to_string()
    }
}

/// The part a suspended tab's body runs while it waits.
pub fn asleep_line(exe: &str, session_id: &str) -> String {
    format!("( {} {ASLEEP_ARG} $$ {session_id} </dev/null >/dev/null 2>&1 & )", shell_quote_arg(exe))
}

/// The part a suspended tab's body runs once woken.
pub fn clear_line(exe: &str) -> String {
    format!("{} {CLEAR_ARG} $$ </dev/null >/dev/null 2>&1", shell_quote_arg(exe))
}

static WHICH: LazyLock<Regex> = LazyLock::new(|| {
    // What chooses the conversation, and the name: a resumed one keeps its own, which may have changed since.
    Regex::new(r#"\s(?:(?:--resume|-r|--session-id|--name|-n)(?:[ =](?:"(?:[^"\\]|\\.)*"|(?:'[^']*'|\\')+|[^\s"'-][^\s]*))?|--fork-session|--continue|-c)(?:\s|$)"#).unwrap()
});
static RESUMED: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"--resume[ =]([0-9a-fA-F-]{36})(?:\s|$)").unwrap());

/// The tab's Claude line, made to resume `session_id`. Pure.
fn line_resuming(line: &str, session_id: &str) -> String {
    let mut s = line.to_string();
    // One at a time: two options in a row share the space between them.
    while let Some(m) = WHICH.find(&s) {
        s.replace_range(m.range(), " ");
    }
    format!("{} --resume {session_id}", s.trim_end())
}

/// The conversation the line was launched on, unless it forks off it.
fn session_in_line(line: &str) -> Option<String> {
    if line.contains("--fork-session") {
        return None;
    }
    RESUMED.captures(line).map(|c| c[1].to_lowercase())
}

/// One report: `fields` for process `pid`, signed with the terminal's token. Pure.
fn report(pid: u32, time: u64, fields: &str, token: &str) -> String {
    let body = format!("pid={pid}:time={time}:{fields}");
    let mac: String = Sha256::digest(format!("{body}:{token}")).iter().map(|b| format!("{b:02x}")).collect();
    format!("\x1b]7577;{body}:mac={mac}\x1b\\")
}

fn argv_field(argv: &[String]) -> String {
    let b64 = base64::engine::general_purpose::STANDARD;
    format!("argv={}", argv.iter().map(|a| b64.encode(a)).collect::<Vec<_>>().join(","))
}

fn send(pid: u32, fields: &str) -> bool {
    let Some(token) = std::env::var(TOKEN).ok().filter(|t| !t.is_empty()) else { return false };
    let now = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|d| d.as_secs()).unwrap_or(0);
    let r = report(pid, now, fields, &token);
    if r.len() > MAX_REPORT {
        return false;
    }
    // One write, so it can't land inside something the program is drawing.
    std::fs::OpenOptions::new().write(true).open("/dev/tty").and_then(|mut t| t.write_all(r.as_bytes())).is_ok()
}

fn sleep(ms: u64) {
    std::thread::sleep(Duration::from_millis(ms));
}

/// How often the watcher looks whether its terminal and its Claude are still there. Less than a core takes to restart.
const LOOK_MS: u64 = 200;

fn wait_gone(pid: u32) {
    let deadline = Instant::now() + Duration::from_secs(15);
    // After a reboot the number can belong to anything; only a Claude is waited for. Unreadable is not gone.
    while Instant::now() < deadline
        && pid_alive(pid)
        && rows_or_unknown(read_process_table()).is_none_or(|rows| claude_procs_of(&rows).iter().any(|c| c.pid == pid))
    {
        sleep(200);
    }
}

fn watch(shell_pid: u32, shell: &TabShell, line: &str) {
    let Ok(tty) = std::fs::OpenOptions::new().write(true).open("/dev/tty") else { return };
    // The Claude beneath this tab's shell. A loaded machine can take a while to start one.
    let deadline = Instant::now() + Duration::from_secs(180);
    let claude = loop {
        if !tty.is_terminal() || !pid_alive(shell_pid) || Instant::now() > deadline {
            return;
        }
        let rows = read_process_table().unwrap_or_default();
        let under = descendants_of(shell_pid, &rows);
        if let Some(c) = under.iter().find_map(|r| claude_procs_of(std::slice::from_ref(r)).into_iter().next()) {
            break c.pid;
        }
        sleep(500);
    };
    let launched = session_in_line(line);
    let started = Instant::now();
    let mut said: Option<(String, Instant, bool)> = None;
    let mut looked: Option<Instant> = None;
    while tty.is_terminal() && pid_alive(claude) {
        let every = Duration::from_millis(if said.is_some() { 2000 } else { 500 });
        if looked.is_some_and(|at| at.elapsed() < every) {
            sleep(LOOK_MS);
            continue;
        }
        looked = Some(Instant::now());
        let on = registered_session_of(claude, None)
            // A conversation with nothing in it yet can't be resumed; until it can, the last one stands.
            .filter(|id| said.as_ref().is_some_and(|(s, ..)| s == id) || has_transcript(id))
            .or_else(|| launched.clone().filter(|_| said.is_none() && started.elapsed() > Duration::from_secs(10)));
        if let Some(id) = on {
            let due = match &said {
                Some((s, at, twice)) if *s == id => !twice && at.elapsed() > Duration::from_secs(15),
                _ => true,
            };
            if due {
                let again = said.as_ref().is_some_and(|(s, ..)| *s == id);
                let exe = self_exe();
                let back = format!("{} {AFTER_ARG} {claude}; {}", shell_quote_arg(&exe), watched_line(&exe, shell, &line_resuming(line, &id)));
                let argv: Vec<String> = std::iter::once(shell.command.clone()).chain(tab_launch_argv(shell, &back)).collect();
                if send(std::process::id(), &argv_field(&argv)) {
                    said = Some((id, Instant::now(), again));
                }
            }
        }
    }
}

fn has_transcript(id: &str) -> bool {
    locate_transcript_file(id, &ConfigDirScope::All).ok().flatten().is_some()
}

/// Run one of the hidden arguments. `None` when `argv` is not one.
pub fn run_hidden(argv: &[String]) -> Option<i32> {
    let arg = |n: usize| argv.get(n).map(String::as_str).unwrap_or("");
    let pid = arg(1).parse::<u32>().ok();
    match (arg(0), pid) {
        (WATCH_ARG, Some(pid)) => watch(pid, &TabShell { command: arg(2).into(), posix: true }, arg(3)),
        (AFTER_ARG, Some(pid)) => wait_gone(pid),
        (ASLEEP_ARG, Some(pid)) => {
            send(pid, &argv_field(&[self_exe(), SLEEP_ARG.into(), arg(2).into()]));
        }
        (CLEAR_ARG, Some(pid)) => {
            send(pid, "clear=1");
        }
        (SLEEP_ARG, _) => return Some(crate::core::suspend_ops::run_sleep(arg(1))),
        (WATCH_ARG | AFTER_ARG | ASLEEP_ARG | CLEAR_ARG, None) => return Some(2),
        _ => return None,
    }
    Some(0)
}

#[cfg(test)]
mod tests {
    use super::*;

    const ID: &str = "1b2c3d4e-0000-4000-8000-000000000001";

    #[test]
    fn signs_as_the_terminal_expects() {
        // herdr-core's own published examples.
        let token = "dummy-token-replace-me";
        assert_eq!(
            report(74877, 1795543200, "clear=1", token),
            "\x1b]7577;pid=74877:time=1795543200:clear=1:mac=c30603369f98fef581a4098be889175b0c74f0641e49f8b25f4326cb38f97c93\x1b\\"
        );
        let argv = ["nvim", "-S", "/home/user/.local/state/nvim/sessions/8f2c1d.vim"].map(String::from);
        assert!(report(74877, 1795543200, &argv_field(&argv), token).ends_with(":mac=9dbb99bfb856749a87563839d7ce9062818d78cf25909db93f309e0cd3b1909b\x1b\\"));
    }

    #[test]
    fn a_fresh_tab_comes_back_on_its_conversation() {
        assert_eq!(
            line_resuming(r#"CLAUDE_CONFIG_DIR="/u/.claude-work" claude '--permission-mode' 'auto' --name "my \"api\" tab" --model "opus""#, ID),
            format!(r#"CLAUDE_CONFIG_DIR="/u/.claude-work" claude '--permission-mode' 'auto' --model "opus" --resume {ID}"#)
        );
        assert_eq!(line_resuming("claude", ID), format!("claude --resume {ID}"));
    }

    #[test]
    fn a_resumed_or_forked_tab_follows_the_conversation_it_is_on_now() {
        let old = "aaaaaaaa-0000-4000-8000-000000000002";
        assert_eq!(line_resuming(&format!("claude --resume {old} --fork-session --name \"x\""), ID), format!("claude --resume {ID}"));
        assert_eq!(line_resuming(&format!("claude '-c' --resume {old} --name 'it'\\''s' --permission-mode plan"), ID), format!("claude '-c' --permission-mode plan --resume {ID}"));
        assert_eq!(session_in_line(&format!("claude --resume {old} --name \"x\"")).as_deref(), Some(old));
        assert_eq!(session_in_line(&format!("claude --resume {old} --fork-session")), None);
        assert_eq!(session_in_line("claude --name \"x\""), None);
    }

    #[test]
    fn what_comes_back_reports_again() {
        let sh = TabShell { command: "/bin/zsh".into(), posix: true };
        let line = watched_line("/opt/my tools/cctabs", &sh, "claude --name \"it's\"");
        assert_eq!(
            line,
            r#"set +m; { '/opt/my tools/cctabs' __resume-watch $$ '/bin/zsh' 'claude --name "it'\''s"' </dev/null >/dev/null 2>&1 & } 2>/dev/null; set -m; claude --name "it's""#
        );
    }
}
