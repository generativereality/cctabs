//! Port of `src/core/codex.ts`: OpenAI's Codex CLI as the program in a tab, instead of Claude Code. Pure.
//!
//! Everything here was read off a real tab (Codex CLI 0.162.1, macOS, through the plugin's `screen` endpoint,
//! 2026-10-15) or taken from the codex-support tab's measurements
//! (~/Remember This/Notes/coordination/requests/cctabs-codex-support-2026-10-15.md):
//!
//! ```text
//!   trust     Trust this folder? …                     shown first in a git folder,
//!             › 1. Trust and continue                  even with a prompt on argv;
//!               2. Back to Agent Command Center        the DEFAULT is trust (unlike
//!                                                      Claude, whose default exits)
//!   busy      • Working (2s • esc to interrupt)
//!   done      • ready
//!               Worked for 3s • 20:07
//!   ready     › Ask Codex to do anything               placeholder dim, like Claude's
//!             GPT-6.1-Sol default · <dir>
//!             ← for agents · ? for shortcuts
//! ```

use std::sync::LazyLock;

use regex::Regex;

use crate::types::SessionStatus;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Engine {
    Claude,
    Codex,
}

impl Engine {
    pub fn as_str(&self) -> &'static str {
        match self {
            Engine::Claude => "claude",
            Engine::Codex => "codex",
        }
    }
}

pub fn parse_engine(v: Option<&str>) -> Option<Engine> {
    match v {
        None | Some("") | Some("claude") => Some(Engine::Claude),
        Some("codex") => Some(Engine::Codex),
        _ => None,
    }
}

/// JS `s.replace(/\s+/g, '')`.
pub(crate) fn strip_ws(s: &str) -> String {
    s.chars().filter(|c| !c.is_whitespace() && *c != '\u{feff}').collect()
}

/// What goes on Codex's launch line; see [`codex_args`]. Empty strings count as unset, as in the TS (`if (o.model)`),
/// except `prompt`, which is passed whenever it is `Some`.
#[derive(Debug, Clone, Default)]
pub struct CodexArgs {
    pub prompt: Option<String>,
    pub resume_id: Option<String>,
    pub fork_id: Option<String>,
    pub cwd: Option<String>,
    pub model: Option<String>,
    pub read_claude_md: bool,
    pub extra_flags: Vec<String>,
}

fn set(v: &Option<String>) -> Option<&str> {
    v.as_deref().filter(|s| !s.is_empty())
}

/// Drop `short`/`long` (and its value) from flags, in every spelling: `-m x`, `--model x`, `--model=x`, `-mx`.
fn without(flags: &[String], short: &str, long: &str) -> Vec<String> {
    flags
        .iter()
        .enumerate()
        .filter(|(i, flag)| {
            if *i > 0 && (flags[i - 1] == short || flags[i - 1] == long) {
                return false;
            }
            flag.as_str() != short
                && flag.as_str() != long
                && !flag.starts_with(&format!("{long}="))
                && !(flag.starts_with(short) && !flag.starts_with("--") && flag.len() > short.len())
        })
        .map(|(_, f)| f.clone())
        .collect()
}

/// The words after `codex` on the launch line. Pure.
///
/// A prompt rides on argv — Codex runs it as the first turn — so nothing is typed into the TUI and there is no paste
/// to confirm. A repo that has a CLAUDE.md and no AGENTS.md gets Codex to read the CLAUDE.md, which it otherwise
/// ignores (Codex reads AGENTS.md only).
pub fn codex_args(o: &CodexArgs) -> anyhow::Result<Vec<String>> {
    let mut out: Vec<String> = o.extra_flags.clone();
    if set(&o.model).is_some() {
        out = without(&out, "-m", "--model");
    }
    if set(&o.cwd).is_some() {
        out = without(&out, "-C", "--cd");
    }
    if o.read_claude_md {
        out.push("-c".into());
        out.push(r#"project_doc_fallback_filenames=["CLAUDE.md"]"#.into());
    }
    if let Some(cwd) = set(&o.cwd) {
        out.push("-C".into());
        out.push(cwd.into());
    }
    if let Some(model) = set(&o.model) {
        out.push("-m".into());
        out.push(model.into());
    }
    if set(&o.resume_id).is_some() && set(&o.fork_id).is_some() {
        anyhow::bail!("Choose resume or fork, not both");
    }
    if let Some(fork) = set(&o.fork_id) {
        let mut v = vec!["fork".to_string()];
        v.extend(out);
        v.push(fork.into());
        return Ok(v);
    }
    if let Some(resume) = set(&o.resume_id) {
        let mut v = vec!["resume".to_string()];
        v.extend(out);
        v.push(resume.into());
        return Ok(v);
    }
    if let Some(p) = &o.prompt {
        out.push(p.clone());
    }
    Ok(out)
}

/// Codex's folder-trust prompt: whether it is on screen, and whether the cursor is on "Trust and continue".
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct CodexTrust {
    pub visible: bool,
    pub on_trust: bool,
}

static TRUST_Q: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"(?i)Trustthisfolder\?").unwrap());
static TRUST_OPT: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"(?i)Trustandcontinue").unwrap());
static ASK: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"(?i)AskCodextodoanything").unwrap());
static CODEX_SEEN: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"OpenAICodex|AskCodextodoanything|Workedfor[0-9]+[hms]•").unwrap());

/// Codex's folder-trust prompt is on screen, and which option the cursor is on.
pub fn codex_trust_dialog(screen: &str) -> CodexTrust {
    let c = strip_ws(screen);
    if !TRUST_Q.is_match(&c) || !TRUST_OPT.is_match(&c) {
        return CodexTrust { visible: false, on_trust: false };
    }
    CodexTrust { visible: true, on_trust: c.contains("›1.Trustandcontinue") }
}

/// Codex is at its input, ready for text (not mid-turn, not in a dialog).
pub fn codex_ready(screen: &str) -> bool {
    let c = strip_ws(screen);
    ASK.is_match(&c) && !codex_trust_dialog(screen).visible
}

/// Codex's status from a captured buffer (`Active` or `Idle`), or `None` when it isn't Codex.
/// The buffer is a log of redraws, so busy is "the last `• Working (` comes after the last `Worked for`" — an earlier
/// turn's busy line must not keep a finished tab looking busy.
pub fn codex_status(buffer: &str) -> Option<SessionStatus> {
    let c = strip_ws(buffer);
    if !CODEX_SEEN.is_match(&c) {
        return None;
    }
    let busy = match c.rfind("•Working(") {
        Some(at) => {
            let worked = c.rfind("Workedfor");
            worked.is_none_or(|w| at > w) && c[at..].contains("esctointerrupt")
        }
        None => false,
    };
    Some(if busy { SessionStatus::Active } else { SessionStatus::Idle })
}

static WORD: LazyLock<Regex> = LazyLock::new(|| Regex::new(r#""[^"\n]*"|'[^'\n]*'|[^\s]+"#).unwrap());

/// A command line split into words, a quoted word losing its quotes.
pub fn command_words(command: &str) -> Vec<String> {
    WORD.find_iter(command)
        .map(|m| {
            let w = m.as_str();
            if w.starts_with('"') || w.starts_with('\'') {
                // JS `w.slice(1, -1)`.
                let chars: Vec<char> = w.chars().collect();
                if chars.len() < 2 {
                    String::new()
                } else {
                    chars[1..chars.len() - 1].iter().collect()
                }
            } else {
                w.to_string()
            }
        })
        .collect()
}

fn base_name(w: Option<&String>) -> &str {
    let w = w.map(|s| s.as_str()).unwrap_or("");
    w.rsplit(['\\', '/']).next().unwrap_or("")
}

static CODEX_BIN: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"(?i)^codex(?:\.exe|\.js)?$").unwrap());
static NODE_BIN: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"(?i)^node(?:\.exe)?$").unwrap());

/// Is this command line a Codex TUI (not the shell that launched it, and not Codex's shared `app-server` daemon)?
/// The npm install runs as `node /opt/homebrew/bin/codex …`, which starts a native `…/bin/codex …`.
pub fn is_codex_command(command: &str) -> bool {
    let words = command_words(command);
    let is_codex = |w: Option<&String>| CODEX_BIN.is_match(base_name(w));
    let codex_at = if is_codex(words.first()) {
        0
    } else if NODE_BIN.is_match(base_name(words.first())) && is_codex(words.get(1)) {
        1
    } else {
        return false;
    };
    words.get(codex_at + 1).map(|s| s.as_str()) != Some("app-server")
}

/// A transient input frame can precede folder trust on Windows startup.
pub fn codex_startup_settled<S: AsRef<str>>(frames: &[S]) -> bool {
    frames.len() >= 3
        && frames[frames.len() - 3..].iter().all(|s| {
            let screen = s.as_ref();
            !codex_trust_dialog(screen).visible
                && (codex_ready(screen) || codex_status(screen) == Some(SessionStatus::Active))
        })
}

#[cfg(test)]
mod tests {
    use super::*;

    // Real screens, Codex CLI 0.162.1 on macOS via the plugin's `screen` endpoint.
    const TRUST: &str = "  Folder access
  /tmp/x
  Trust this folder? Codex can read, edit, and run files here, subject to your permission settings.
› 1. Trust and continue
  2. Back to Agent Command Center
  enter continue · esc back";
    const BUSY: &str = "  >_ OpenAI Codex (v0.162.1)
› reply with just: ready
• Working (2s • esc to interrupt)
› Ask Codex to do anything
  GPT-6.1-Sol default · /tmp/x
  ← for agents · ? for shortcuts";
    const DONE: &str = "  >_ OpenAI Codex (v0.162.1)
› reply with just: ready
• Working (2s • esc to interrupt)
• ready
  Worked for 3s • 20:07
› Ask Codex to do anything
  ← for agents · ? for shortcuts";

    fn s(v: &[&str]) -> Vec<String> {
        v.iter().map(|x| x.to_string()).collect()
    }

    #[test]
    fn parse_engine_defaults_to_claude_and_accepts_codex() {
        assert_eq!(parse_engine(None), Some(Engine::Claude));
        assert_eq!(parse_engine(Some("codex")), Some(Engine::Codex));
        assert_eq!(parse_engine(Some("gemini")), None);
    }

    #[test]
    fn codex_args_puts_the_prompt_on_argv() {
        let a = CodexArgs { prompt: Some("do the thing".into()), ..Default::default() };
        assert_eq!(codex_args(&a).unwrap(), s(&["do the thing"]));
    }

    #[test]
    fn codex_args_makes_codex_read_claude_md_when_asked() {
        let a = CodexArgs { prompt: Some("p".into()), read_claude_md: true, ..Default::default() };
        assert_eq!(codex_args(&a).unwrap(), s(&["-c", r#"project_doc_fallback_filenames=["CLAUDE.md"]"#, "p"]));
    }

    #[test]
    fn codex_args_resumes_by_id_with_flags_after_the_subcommand() {
        let a = CodexArgs { resume_id: Some("abc".into()), model: Some("gpt-x".into()), ..Default::default() };
        assert_eq!(codex_args(&a).unwrap(), s(&["resume", "-m", "gpt-x", "abc"]));
    }

    #[test]
    fn forks_the_exact_source_session_with_flags_after_the_subcommand() {
        let a = CodexArgs {
            fork_id: Some("source-id".into()),
            model: Some("test-model".into()),
            extra_flags: s(&["--no-alt-screen"]),
            ..Default::default()
        };
        assert_eq!(codex_args(&a).unwrap(), s(&["fork", "--no-alt-screen", "-m", "test-model", "source-id"]));
        let both = CodexArgs { fork_id: Some("a".into()), resume_id: Some("b".into()), ..Default::default() };
        assert!(codex_args(&both).is_err());
    }

    // codex-parity.test.ts: a chosen model and folder replace the configured ones in every spelling.
    #[test]
    fn chosen_model_and_cwd_replace_configured_flags() {
        let a = CodexArgs {
            model: Some("chosen".into()),
            cwd: Some("C:\\new".into()),
            extra_flags: s(&["-m", "old", "--cd=old", "--no-alt-screen"]),
            ..Default::default()
        };
        assert_eq!(codex_args(&a).unwrap(), s(&["--no-alt-screen", "-C", "C:\\new", "-m", "chosen"]));
        let a = "11111111-1111-1111-1111-111111111111";
        let f = CodexArgs {
            fork_id: Some(a.into()),
            model: Some("chosen".into()),
            extra_flags: s(&["--model=old"]),
            ..Default::default()
        };
        assert_eq!(codex_args(&f).unwrap(), s(&["fork", "-m", "chosen", a]));
    }

    #[test]
    fn sees_the_trust_prompt_with_the_cursor_on_trust() {
        assert_eq!(codex_trust_dialog(TRUST), CodexTrust { visible: true, on_trust: true });
        assert!(!codex_trust_dialog(BUSY).visible);
    }

    #[test]
    fn is_ready_only_at_the_input() {
        assert!(codex_ready(DONE));
        assert!(!codex_ready(TRUST));
    }

    #[test]
    fn reads_busy_and_idle() {
        assert_eq!(codex_status(BUSY), Some(SessionStatus::Active));
        assert_eq!(codex_status(DONE), Some(SessionStatus::Idle));
        assert_eq!(codex_status("motin@mbp ~ %"), None);
    }

    #[test]
    fn is_codex_command_matches_the_tui_not_its_daemon_or_a_shell() {
        assert!(is_codex_command("node /opt/homebrew/bin/codex reply with just: ready"));
        assert!(is_codex_command(
            "/opt/homebrew/lib/node_modules/@openai/codex/vendor/aarch64-apple-darwin/bin/codex reply"
        ));
        assert!(!is_codex_command(
            "/Users/x/.codex/packages/app-server-daemon/releases/0.162.1/bin/codex app-server --listen unix://"
        ));
        assert!(!is_codex_command("/bin/zsh -l -i -c codex 'reply'"));
        assert!(is_codex_command("C:\\Users\\dev\\AppData\\Roaming\\npm\\codex.exe resume abc"));
    }

    // codex-parity.test.ts: Windows command lines.
    #[test]
    fn is_codex_command_reads_quoted_windows_paths() {
        assert!(!is_codex_command("\"C:\\Program Files\\Codex\\codex.exe\" app-server"));
        assert!(is_codex_command("\"C:\\Program Files\\Codex\\codex.exe\" resume abc"));
    }

    #[test]
    fn waits_past_transient_startup_frames() {
        assert!(!codex_startup_settled(&[DONE]));
        assert!(!codex_startup_settled(&[DONE, TRUST, DONE]));
        assert!(!codex_startup_settled(&[TRUST, DONE, DONE]));
        assert!(codex_startup_settled(&[DONE, DONE, DONE]));
        assert!(codex_startup_settled(&[BUSY, BUSY, BUSY]));
    }
}
