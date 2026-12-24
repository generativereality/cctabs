//! Port of `src/core/shell.ts`: the shell a spawned tab runs, and the line that starts a program in it.

use std::path::{Path, PathBuf};
use std::process::Command;

/// POSIX single-quote escape one argv token. Several commands join the configured `claude.flags` into a raw shell
/// string and send it as terminal input, so any value with shell metacharacters must be quoted or the shell mangles it
/// before `claude` sees it — e.g. a `--model opus[1m]` flag glob-expands under zsh ("no matches found: opus[1m]") and
/// the launch silently falls back to the default model. Single quotes are inert in every POSIX shell; embedded single
/// quotes are closed, escaped, and reopened ('\'').
pub fn shell_quote_arg(arg: &str) -> String {
    format!("'{}'", arg.replace('\'', "'\\''"))
}

/// The shell a spawned tab should run, and whether it speaks POSIX.
///
/// `process.env.SHELL ?? '/bin/zsh'` is right on macOS and Linux and wrong on Windows in both directions, which is
/// why this exists (all measured on Windows 11 ARM64, 2026-09-17):
///
///   - Inside a Tabby tab, `SHELL` is NOT set, so the fallback asks Windows to spawn `/bin/zsh`.
///   - Over SSH it IS set — Windows OpenSSH exports it as `…\WindowsPowerShell\v1.0\powershell.exe` — so the POSIX
///     launch line is handed to PowerShell, which answers `-l : The term '-l' is not recognized…` and
///     `exec : The term 'exec' is not recognized…`. The tab opens, `cctabs new` prints `√ Tab "x" → claude` and exits
///     0, and Claude was never started. A success report over an empty tab is the worst of the available failures.
///
/// So on Windows, look for a POSIX shell that can actually run the launch line (Git Bash is the realistic one, and
/// `git` is already a cctabs dependency for worktrees), and fall back to `cmd.exe` with a cmd-shaped launch rather
/// than emitting POSIX syntax into a shell that cannot parse it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TabShell {
    /// Executable to spawn.
    pub command: String,
    /// True when `command` understands `-l -i -c` and POSIX syntax.
    pub posix: bool,
}

fn looks_posix(command: &str) -> bool {
    let base = command.rsplit(['\\', '/']).next().unwrap_or("").to_lowercase();
    let base = base.strip_suffix(".exe").unwrap_or(&base);
    matches!(base, "zsh" | "bash" | "sh" | "dash" | "ash" | "ksh" | "mksh" | "fish")
}

/// Git Bash, derived from whatever `git` is on PATH so a custom install works.
///
/// Public because `cctabs doctor` needs the same answer for a different question: cctabs can run without `bash` on
/// PATH, but Claude Code's Bash tool cannot, and the doctor can only name the directory to add if it knows where Git
/// Bash actually is.
pub fn find_git_bash() -> Option<String> {
    let out = Command::new("where").arg("git.exe").output().ok();
    let stdout = out.map(|o| String::from_utf8_lossy(&o.stdout).into_owned()).unwrap_or_default();
    if let Some(git_exe) = stdout.lines().map(str::trim).find(|l| l.ends_with("git.exe")) {
        // The installer puts <root>\cmd on PATH, so git.exe resolves while bash.exe (<root>\bin) does not. Derive the
        // sibling rather than requiring the user to add it.
        let root = Path::new(git_exe).parent().and_then(Path::parent);
        if let Some(root) = root {
            let candidate: PathBuf = root.join("bin").join("bash.exe");
            if candidate.exists() {
                return Some(candidate.to_string_lossy().into_owned());
            }
        }
    }
    ["C:\\Program Files\\Git\\bin\\bash.exe", "C:\\Program Files (x86)\\Git\\bin\\bash.exe"]
        .into_iter()
        .find(|p| Path::new(p).exists())
        .map(String::from)
}

/// The platform name as Node's `process.platform` spells it: `darwin`, `linux`, `win32`, …
pub fn platform_name() -> &'static str {
    match std::env::consts::OS {
        "macos" => "darwin",
        "windows" => "win32",
        other => other,
    }
}

fn env_trimmed(key: &str) -> Option<String> {
    std::env::var(key).ok().map(|v| v.trim().to_string()).filter(|v| !v.is_empty())
}

/// [`resolve_tab_shell_for`] on this platform.
pub fn resolve_tab_shell() -> TabShell {
    resolve_tab_shell_for(platform_name())
}

pub fn resolve_tab_shell_for(platform_name: &str) -> TabShell {
    // Explicit override always wins - the escape hatch for an unusual setup.
    if let Some(o) = env_trimmed("CCTABS_SHELL") {
        let posix = looks_posix(&o);
        return TabShell { command: o, posix };
    }

    if platform_name != "win32" {
        let command = std::env::var("SHELL").unwrap_or_else(|_| "/bin/zsh".to_string());
        return TabShell { command, posix: true };
    }

    if let Some(from_env) = env_trimmed("SHELL").filter(|s| looks_posix(s)) {
        return TabShell { command: from_env, posix: true };
    }

    if let Some(bash) = find_git_bash() {
        return TabShell { command: bash, posix: true };
    }

    let command = std::env::var("COMSPEC").unwrap_or_else(|_| "C:\\Windows\\System32\\cmd.exe".to_string());
    TabShell { command, posix: false }
}

/// The args that start `body` in a tab and leave the shell alive afterwards, so the tab does not vanish when Claude
/// exits.
///
/// ⛔ The POSIX form quotes the shell path. It did not, and on Windows the default Git install
/// (`C:\Program Files\Git\bin\bash.exe`) made bash split the trailing `exec` on the space:
/// `bash: exec: C:Program: not found`, visible in the tab while the CLI reported success.
pub fn tab_launch_argv(shell: &TabShell, body: &str) -> Vec<String> {
    if shell.posix {
        return vec!["-l".into(), "-i".into(), "-c".into(), format!("{body}; exec {} -l -i", shell_quote_arg(&shell.command))];
    }
    // cmd.exe: /k runs the command and keeps the shell. No `exec`, and the POSIX `VAR=value cmd` prefix is not cmd
    // syntax - callers build `set` statements for the non-POSIX case instead.
    vec!["/k".into(), body.into()]
}

/// What "the default account" takes: Claude Code run WITHOUT `CLAUDE_CONFIG_DIR`. Neither an empty value nor `~/.claude`
/// is that (with the second, Claude looks for its settings file inside the folder). An empty `CLAUDE_CONFIG_DIR` in a
/// launch env means this. Orca's two go with it: its `claude` shell function puts the selected account back otherwise.
const DEFAULT_ACCOUNT_UNSETS: [&str; 3] = ["CLAUDE_CONFIG_DIR", "ORCA_CLAUDE_PROFILE_POINTER", "ORCA_CLAUDE_INJECTED_CONFIG_DIR"];

fn is_default_account(k: &str, v: &str) -> bool {
    k == "CLAUDE_CONFIG_DIR" && v.is_empty()
}

/// The `KEY=value ` prefix of a line for a POSIX shell, values quoted by `quote`. Entries in the given order.
pub fn posix_env_prefix(shell_command: &str, env: &[(String, String)], quote: &dyn Fn(&str) -> String) -> String {
    let mut out = String::new();
    if env.iter().any(|(k, v)| is_default_account(k, v)) {
        if shell_command.rsplit('/').next() == Some("fish") {
            out += &format!("set -e {}; ", DEFAULT_ACCOUNT_UNSETS.join(" "));
        } else {
            out += &format!("unset {} && ", DEFAULT_ACCOUNT_UNSETS.join(" "));
        }
    }
    for (k, v) in env.iter().filter(|(k, v)| !is_default_account(k, v)) {
        out += &format!("{k}={} ", quote(v));
    }
    out
}

/// `KEY="value" ` prefix (POSIX) or `set "KEY=value" && ` (cmd). Entries in the given order.
pub fn env_prefix_for(shell: &TabShell, env: &[(String, String)]) -> String {
    if shell.posix {
        return posix_env_prefix(&shell.command, env, &|v| serde_json::to_string(v).unwrap_or_default());
    }
    let mut out = String::new();
    if env.iter().any(|(k, v)| is_default_account(k, v)) {
        // `&`, not `&&`: cmd reports an error for clearing a variable that was not set.
        out += &DEFAULT_ACCOUNT_UNSETS.map(|k| format!("set \"{k}=\" & ")).concat();
    }
    for (k, v) in env.iter().filter(|(k, v)| !is_default_account(k, v)) {
        out += &format!("set \"{k}={v}\" && ");
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::{Mutex, MutexGuard};

    static ENV: Mutex<()> = Mutex::new(());

    /// Saves and restores SHELL and CCTABS_SHELL, and clears CCTABS_SHELL, like the TS beforeEach/afterEach.
    struct Saved {
        shell: Option<String>,
        cctabs: Option<String>,
        _lock: MutexGuard<'static, ()>,
    }
    impl Saved {
        fn new() -> Saved {
            let lock = ENV.lock().unwrap_or_else(|e| e.into_inner());
            let s = Saved { shell: std::env::var("SHELL").ok(), cctabs: std::env::var("CCTABS_SHELL").ok(), _lock: lock };
            std::env::remove_var("CCTABS_SHELL");
            s
        }
    }
    impl Drop for Saved {
        fn drop(&mut self) {
            match &self.shell {
                Some(v) => std::env::set_var("SHELL", v),
                None => std::env::remove_var("SHELL"),
            }
            match &self.cctabs {
                Some(v) => std::env::set_var("CCTABS_SHELL", v),
                None => std::env::remove_var("CCTABS_SHELL"),
            }
        }
    }

    fn ts(command: &str, posix: bool) -> TabShell {
        TabShell { command: command.into(), posix }
    }

    #[test]
    fn uses_shell_on_posix_and_falls_back_to_zsh() {
        let _s = Saved::new();
        std::env::set_var("SHELL", "/bin/bash");
        assert_eq!(resolve_tab_shell_for("darwin"), ts("/bin/bash", true));
        std::env::remove_var("SHELL");
        assert_eq!(resolve_tab_shell_for("linux"), ts("/bin/zsh", true));
    }

    #[test]
    fn does_not_hand_a_posix_launch_line_to_powershell() {
        // Windows OpenSSH exports SHELL as powershell.exe, so the old `process.env.SHELL ?? '/bin/zsh'` produced
        // `powershell -l -i -c '<posix>'`. The tab opened, PowerShell answered "The term '-l' is not recognized", and
        // `cctabs new` still exited 0.
        let _s = Saved::new();
        std::env::set_var("SHELL", "c:\\windows\\system32\\windowspowershell\\v1.0\\powershell.exe");
        assert!(!resolve_tab_shell_for("win32").command.to_lowercase().contains("powershell"));
    }

    #[test]
    fn never_falls_back_to_bin_zsh_on_win32() {
        let _s = Saved::new();
        std::env::remove_var("SHELL");
        assert_ne!(resolve_tab_shell_for("win32").command, "/bin/zsh");
    }

    #[test]
    fn honours_cctabs_shell_and_classifies_it_by_basename() {
        let _s = Saved::new();
        std::env::set_var("CCTABS_SHELL", "C:\\Program Files\\Git\\bin\\bash.exe");
        assert_eq!(resolve_tab_shell_for("win32"), ts("C:\\Program Files\\Git\\bin\\bash.exe", true));
        std::env::set_var("CCTABS_SHELL", "C:\\Windows\\System32\\cmd.exe");
        assert!(!resolve_tab_shell_for("win32").posix);
    }

    #[test]
    fn quotes_the_shell_path_in_the_trailing_exec() {
        // Unquoted, the default Git for Windows path split on its space and the tab showed
        // `bash: exec: C:Program: not found` while the CLI reported success.
        let shell = ts("C:\\Program Files\\Git\\bin\\bash.exe", true);
        let argv = tab_launch_argv(&shell, "claude --name \"x\"");
        assert!(argv[3].contains(&format!("exec {}", shell_quote_arg(&shell.command))));
        assert!(!argv[3].contains("exec C:\\Program Files"));
    }

    #[test]
    fn keeps_the_posix_shape_for_a_posix_shell() {
        let argv = tab_launch_argv(&ts("/bin/zsh", true), "claude");
        assert_eq!(&argv[..3], &["-l", "-i", "-c"]);
        assert_eq!(argv[3], "claude; exec '/bin/zsh' -l -i");
    }

    #[test]
    fn uses_cmd_k_rather_than_emitting_posix_syntax_into_cmd() {
        let argv = tab_launch_argv(&ts("C:\\Windows\\System32\\cmd.exe", false), "claude");
        assert_eq!(argv, vec!["/k", "claude"]);
        assert!(!argv.join(" ").contains("exec"));
    }

    fn env(pairs: &[(&str, &str)]) -> Vec<(String, String)> {
        pairs.iter().map(|(a, b)| (a.to_string(), b.to_string())).collect()
    }

    #[test]
    fn env_prefix_is_empty_when_there_is_nothing_to_set() {
        assert_eq!(env_prefix_for(&ts("/bin/zsh", true), &[]), "");
    }

    #[test]
    fn env_prefix_writes_a_posix_prefix_for_a_posix_shell() {
        assert_eq!(env_prefix_for(&ts("/bin/zsh", true), &env(&[("A", "b")])), "A=\"b\" ");
    }

    #[test]
    fn env_prefix_writes_cmd_set_statements_for_cmd() {
        // `A=b claude` is not cmd syntax; cmd would try to run a program called `A=b`.
        assert_eq!(env_prefix_for(&ts("cmd.exe", false), &env(&[("A", "b"), ("C", "d")])), "set \"A=b\" && set \"C=d\" && ");
    }

    #[test]
    fn shell_quote_escapes_embedded_single_quotes() {
        assert_eq!(shell_quote_arg("it's"), "'it'\\''s'");
    }

    #[test]
    fn an_empty_config_dir_unsets_it_instead_of_setting_it_empty() {
        let e = env(&[("CLAUDE_CONFIG_DIR", ""), ("A", "b")]);
        let u = "CLAUDE_CONFIG_DIR ORCA_CLAUDE_PROFILE_POINTER ORCA_CLAUDE_INJECTED_CONFIG_DIR";
        assert_eq!(env_prefix_for(&ts("/bin/zsh", true), &e), format!("unset {u} && A=\"b\" "));
        assert_eq!(env_prefix_for(&ts("/usr/bin/fish", true), &e), format!("set -e {u}; A=\"b\" "));
        assert_eq!(
            env_prefix_for(&ts("cmd.exe", false), &e),
            "set \"CLAUDE_CONFIG_DIR=\" & set \"ORCA_CLAUDE_PROFILE_POINTER=\" & set \"ORCA_CLAUDE_INJECTED_CONFIG_DIR=\" & set \"A=b\" && "
        );
        assert_eq!(env_prefix_for(&ts("/bin/zsh", true), &env(&[("OTHER", "")])), "OTHER=\"\" ");
    }
}
