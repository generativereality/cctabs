//! Port of `src/core/harness.ts`: other agent harnesses as the program in a tab: opencode (1.x and 2.x), pi,
//! oh-my-pi, Hermes and Grok Build. Pure.
//!
//! Launch-only for now: `cctabs new --engine <harness>` opens a named tab that starts the harness's interactive TUI,
//! with the first turn, the model and a session to resume passed on argv. Status, fork, suspend and restore still
//! know only Claude and Codex; those tabs read as plain tabs until they do.
//!
//! Flags are from each project's own docs (read 2026-11-04):
//!
//! ```text
//!   opencode  https://opencode.ai/docs/cli/
//!             `opencode [project]` starts the TUI; `--prompt` "Prompt to use",
//!             `-m/--model` provider/model, `-s/--session` "Session ID to continue".
//!             (`opencode run` is the non-interactive mode, not used here.)
//!   pi        https://github.com/earendil-works/pi/blob/main/packages/coding-agent/docs/cli.md
//!             `pi [options] [--] [messages...]`: a message is "an initial prompt"
//!             and the TUI stays open (`-p/--print` is the one-shot mode);
//!             `--model <pattern>`, `--session <path|id>`, `-n/--name <name>`.
//!   omp       oh-my-pi, the pi fork (@oh-my-pi/pi-coding-agent 18.18.0, src/cli/args.ts
//!             and src/cli/flag-tables.ts, read 2026-11-07): `omp [options] [--] [messages...]`
//!             like pi, with `--model`, `--resume/--session <id|path>`; no `--name`.
//!             Runs on Bun (>= 1.4.4), so its process reads `bun …/omp`.
//!   hermes    https://hermes-agent.nousresearch.com/docs/reference/cli-commands
//!             `hermes chat -q/--query`: "On a real TTY the prompt is submitted
//!             literally as the first turn of a normal interactive session … and
//!             the session stays open"; `-m/--model`, `-r/--resume <session>`.
//!   opencode2 https://opencode.ai/v2/docs/cli and the root command's flags in
//!             anomalyco/opencode packages/cli/src/commands/commands.ts (dev @ ffe6fed,
//!             read 2026-11-04): `opencode [directory]` with `--prompt` "Prompt to
//!             use", `-s/--session` "Session ID to continue, or to create if it does
//!             not exist", `-c/--continue`. No `--model` on the root command (only
//!             `mini` and `run` take one), so cctabs refuses `-m` for it. The TUI
//!             auto-submits `--prompt` once it is ready (packages/tui/src/routes/home.tsx).
//!             Same binary name as 1.x: `opencode`.
//!   grok      https://docs.x.ai/build/cli/reference: "Running `grok` with no
//!             arguments starts the interactive TUI"; `-m/--model <MODEL>`,
//!             `-r/--resume [<ID>]`. The only documented prompt is headless
//!             (`grok -p`, https://docs.x.ai/build/cli/headless-scripting), so
//!             cctabs refuses `--prompt` for Grok rather than guess a TUI flag.
//! ```
//!
//! The `harnessLaunchBody` / `harnessMissing` cases in `harness.test.ts` test `open-harness.ts` and move with it.

use std::sync::LazyLock;

use regex::Regex;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Harness {
    Opencode,
    Opencode2,
    Pi,
    Omp,
    Hermes,
    Grok,
}

pub const HARNESSES: [Harness; 6] =
    [Harness::Opencode, Harness::Opencode2, Harness::Pi, Harness::Omp, Harness::Hermes, Harness::Grok];

impl Harness {
    pub fn as_str(&self) -> &'static str {
        match self {
            Harness::Opencode => "opencode",
            Harness::Opencode2 => "opencode2",
            Harness::Pi => "pi",
            Harness::Omp => "omp",
            Harness::Hermes => "hermes",
            Harness::Grok => "grok",
        }
    }

    /// `HARNESS_LABEL`.
    pub fn label(&self) -> &'static str {
        match self {
            Harness::Opencode => "opencode",
            Harness::Opencode2 => "opencode 2",
            Harness::Pi => "pi",
            Harness::Omp => "oh-my-pi",
            Harness::Hermes => "Hermes",
            Harness::Grok => "Grok Build",
        }
    }

    /// `HARNESS_BIN`: the program each harness runs; opencode 2 kept 1.x's binary name.
    pub fn bin(&self) -> &'static str {
        match self {
            Harness::Opencode | Harness::Opencode2 => "opencode",
            Harness::Pi => "pi",
            Harness::Omp => "omp",
            Harness::Hermes => "hermes",
            Harness::Grok => "grok",
        }
    }

    /// `HARNESS_INSTALL`.
    pub fn install(&self) -> &'static str {
        match self {
            Harness::Opencode => "npm install -g opencode-ai (or https://opencode.ai/docs/)",
            Harness::Opencode2 => "npm install -g @opencode/cli (or https://opencode.ai/v2/docs/)",
            Harness::Pi => "npm install -g --ignore-scripts @earendil-works/pi-coding-agent (or https://pi.dev)",
            Harness::Omp => "bun add -g @oh-my-pi/pi-coding-agent (needs Bun 1.4.4 or later; or https://omp.sh)",
            Harness::Hermes => "curl -fsSL https://hermes-agent.nousresearch.com/install.sh | bash",
            Harness::Grok => "see https://docs.x.ai/build/cli/reference",
        }
    }
}

pub fn parse_harness(v: Option<&str>) -> Option<Harness> {
    let v = v?;
    HARNESSES.into_iter().find(|h| h.as_str() == v)
}

/// What goes on a harness's launch line. `model`, `resume_id` and `name` count only when non-empty (TS truthiness);
/// `prompt` whenever it is `Some`.
#[derive(Debug, Clone, Default)]
pub struct HarnessOpts {
    pub prompt: Option<String>,
    pub resume_id: Option<String>,
    pub model: Option<String>,
    pub name: Option<String>,
}

fn set(v: &Option<String>) -> Option<&str> {
    v.as_deref().filter(|s| !s.is_empty())
}

/// Why this harness cannot take what was asked on its launch line, or `None`. Pure.
/// Refusing beats guessing a flag the harness would reject or misread.
pub fn harness_unsupported(engine: Harness, prompt: Option<&str>, model: Option<&str>) -> Option<&'static str> {
    if engine == Harness::Opencode2 && model.is_some_and(|m| !m.is_empty()) {
        return Some("opencode 2 has no --model on its launch line (only `opencode mini` and `opencode run` take one). Open the tab without -m and pick the model in its TUI.");
    }
    if engine == Harness::Grok && prompt.is_some() {
        return Some("Grok Build documents no way to start its TUI with a first prompt (only headless `grok -p`). Open the tab without --prompt/--file and send the prompt with `cctabs send`.");
    }
    None
}

/// The words after the harness's binary on the launch line. Pure.
///
/// A prompt is joined to its flag (`--prompt=…`, `--query=…`) or put after `--` (pi), so a prompt that starts with
/// `-` is never read as a flag.
pub fn harness_args(engine: Harness, o: &HarnessOpts) -> Vec<String> {
    let mut out: Vec<String> = Vec::new();
    let mut push = |a: &str, b: &str| {
        out.push(a.to_string());
        out.push(b.to_string());
    };
    match engine {
        Harness::Opencode => {
            if let Some(m) = set(&o.model) {
                push("--model", m);
            }
            if let Some(r) = set(&o.resume_id) {
                push("--session", r);
            }
            if let Some(p) = &o.prompt {
                out.push(format!("--prompt={p}"));
            }
        }
        Harness::Opencode2 => {
            if let Some(r) = set(&o.resume_id) {
                push("--session", r);
            }
            if let Some(p) = &o.prompt {
                out.push(format!("--prompt={p}"));
            }
        }
        Harness::Grok => {
            if let Some(m) = set(&o.model) {
                push("--model", m);
            }
            if let Some(r) = set(&o.resume_id) {
                push("--resume", r);
            }
        }
        Harness::Pi => {
            if let Some(m) = set(&o.model) {
                push("--model", m);
            }
            if let Some(r) = set(&o.resume_id) {
                push("--session", r);
            }
            if let (Some(n), None) = (set(&o.name), set(&o.resume_id)) {
                push("--name", n);
            }
            if let Some(p) = &o.prompt {
                push("--", p);
            }
        }
        Harness::Omp => {
            if let Some(m) = set(&o.model) {
                push("--model", m);
            }
            if let Some(r) = set(&o.resume_id) {
                push("--resume", r);
            }
            if let Some(p) = &o.prompt {
                push("--", p);
            }
        }
        Harness::Hermes => {
            out.push("chat".into());
            let mut push = |a: &str, b: &str| {
                out.push(a.to_string());
                out.push(b.to_string());
            };
            if let Some(m) = set(&o.model) {
                push("--model", m);
            }
            if let Some(r) = set(&o.resume_id) {
                push("--resume", r);
            }
            if let Some(p) = &o.prompt {
                out.push(format!("--query={p}"));
            }
        }
    }
    out
}

static EXT: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"(?i)\.(exe|cmd|js)$").unwrap());
static WORDS: LazyLock<Regex> = LazyLock::new(|| Regex::new(r#""[^"]*"|\S+"#).unwrap());

/// The program a command line runs, lower-cased, without its folder or extension. Pure.
fn program_base(word: &str) -> String {
    let w = word.strip_prefix('"').unwrap_or(word);
    let w = w.strip_suffix('"').unwrap_or(w);
    let last = w.rsplit(['\\', '/']).next().unwrap_or("");
    EXT.replace(last, "").to_lowercase()
}

/// Runtimes a harness's script runs under (oh-my-pi's process reads `bun …/omp`).
const RUNTIMES: [&str; 3] = ["bun", "node", "deno"];

/// Is this command line one of these harnesses (for telling a tab's program apart)?
pub fn harness_of_command(command: &str) -> Option<Harness> {
    let words: Vec<&str> = WORDS.find_iter(command.trim()).map(|m| m.as_str()).collect();
    let base = program_base(words.first().copied().unwrap_or(""));
    // opencode 1.x and 2.x share a binary; the command line cannot tell them apart.
    if !RUNTIMES.contains(&base.as_str()) {
        return parse_harness(Some(&base));
    }
    // `bun /opt/homebrew/bin/omp …`: the script is the first word that is not a runtime flag.
    let script = words.iter().skip(1).find(|w| !w.starts_with('-'))?;
    parse_harness(Some(&program_base(script)))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn s(v: &[&str]) -> Vec<String> {
        v.iter().map(|x| x.to_string()).collect()
    }
    fn o(prompt: Option<&str>, resume: Option<&str>, model: Option<&str>, name: Option<&str>) -> HarnessOpts {
        HarnessOpts {
            prompt: prompt.map(Into::into),
            resume_id: resume.map(Into::into),
            model: model.map(Into::into),
            name: name.map(Into::into),
        }
    }

    #[test]
    fn only_the_six_harnesses_parse() {
        assert_eq!(parse_harness(Some("opencode2")), Some(Harness::Opencode2));
        assert_eq!(parse_harness(Some("grok")), Some(Harness::Grok));
        assert_eq!(parse_harness(Some("opencode")), Some(Harness::Opencode));
        assert_eq!(parse_harness(Some("pi")), Some(Harness::Pi));
        assert_eq!(parse_harness(Some("hermes")), Some(Harness::Hermes));
        assert_eq!(parse_harness(Some("omp")), Some(Harness::Omp));
        assert_eq!(parse_harness(Some("codex")), None);
        assert_eq!(parse_harness(None), None);
    }

    #[test]
    fn opencode_tui_with_prompt_model_and_session() {
        assert_eq!(harness_args(Harness::Opencode, &HarnessOpts::default()), Vec::<String>::new());
        assert_eq!(
            harness_args(Harness::Opencode, &o(Some("fix the tests"), None, Some("anthropic/claude-sonnet-4"), None)),
            s(&["--model", "anthropic/claude-sonnet-4", "--prompt=fix the tests"])
        );
        assert_eq!(harness_args(Harness::Opencode, &o(None, Some("ses_1"), None, None)), s(&["--session", "ses_1"]));
    }

    #[test]
    fn pi_prompt_after_dashdash_and_tab_name_names_the_session() {
        assert_eq!(
            harness_args(Harness::Pi, &o(Some("-v is broken"), None, None, Some("review"))),
            s(&["--name", "review", "--", "-v is broken"])
        );
        assert_eq!(
            harness_args(Harness::Pi, &o(None, Some("abc"), Some("sonnet:high"), Some("review"))),
            s(&["--model", "sonnet:high", "--session", "abc"])
        );
        assert!(!harness_args(Harness::Pi, &o(Some("--print"), None, None, None)).contains(&"-p".to_string()));
    }

    #[test]
    fn omp_like_pi_with_resume_and_no_name() {
        assert_eq!(harness_args(Harness::Omp, &HarnessOpts::default()), Vec::<String>::new());
        assert_eq!(harness_args(Harness::Omp, &o(Some("-v is broken"), None, None, Some("review"))), s(&["--", "-v is broken"]));
        assert_eq!(
            harness_args(Harness::Omp, &o(None, Some("abc"), Some("gpt-5.6"), None)),
            s(&["--model", "gpt-5.6", "--resume", "abc"])
        );
    }

    #[test]
    fn hermes_interactive_chat_seeded_with_query() {
        assert_eq!(harness_args(Harness::Hermes, &HarnessOpts::default()), s(&["chat"]));
        assert_eq!(
            harness_args(Harness::Hermes, &o(Some("hi"), Some("latest"), Some("nous/hermes-4"), None)),
            s(&["chat", "--model", "nous/hermes-4", "--resume", "latest", "--query=hi"])
        );
    }

    #[test]
    fn recognised_from_its_command_line_whatever_its_install_path() {
        assert_eq!(harness_of_command("/opt/homebrew/bin/opencode --prompt=x"), Some(Harness::Opencode));
        assert_eq!(harness_of_command("\"C:\\Users\\a\\AppData\\Roaming\\npm\\pi.cmd\" -- hi"), Some(Harness::Pi));
        assert_eq!(harness_of_command("hermes.exe chat"), Some(Harness::Hermes));
        assert_eq!(harness_of_command("pip install x"), None);
    }

    #[test]
    fn recognised_by_its_script_when_run_by_a_runtime() {
        assert_eq!(harness_of_command("bun /opt/homebrew/bin/omp --session-dir=/s Read README.txt"), Some(Harness::Omp));
        assert_eq!(harness_of_command("/Users/a/.bun/bin/bun /Users/a/.bun/bin/omp"), Some(Harness::Omp));
        assert_eq!(harness_of_command("node /opt/homebrew/bin/pi -- hi"), Some(Harness::Pi));
        assert_eq!(harness_of_command("bun run dev"), None);
        assert_eq!(harness_of_command("node server.js"), None);
    }

    #[test]
    fn opencode2_prompt_and_session_and_no_model() {
        assert_eq!(harness_args(Harness::Opencode2, &HarnessOpts::default()), Vec::<String>::new());
        assert_eq!(
            harness_args(Harness::Opencode2, &o(Some("-x first"), Some("ses_2"), Some("ignored/model"), None)),
            s(&["--session", "ses_2", "--prompt=-x first"])
        );
        assert!(harness_unsupported(Harness::Opencode2, None, Some("anthropic/claude-sonnet-4"))
            .unwrap()
            .contains("no --model"));
        assert_eq!(harness_unsupported(Harness::Opencode2, Some("hi"), None), None);
    }

    #[test]
    fn grok_model_and_resume_and_a_first_prompt_is_refused() {
        assert_eq!(harness_args(Harness::Grok, &HarnessOpts::default()), Vec::<String>::new());
        assert_eq!(
            harness_args(Harness::Grok, &o(None, Some("abc"), Some("grok-code"), None)),
            s(&["--model", "grok-code", "--resume", "abc"])
        );
        assert!(!harness_args(Harness::Grok, &o(Some("hi"), None, None, None)).contains(&"-p".to_string()));
        assert!(harness_unsupported(Harness::Grok, Some("hi"), None).unwrap().contains("cctabs send"));
        assert_eq!(harness_unsupported(Harness::Grok, None, Some("grok-code")), None);
    }

    #[test]
    fn opencode2_runs_the_opencode_binary() {
        assert_eq!(Harness::Opencode2.bin(), "opencode");
    }
}
