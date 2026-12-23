//! Port of `src/core/open-harness.ts`: open a tab running opencode, opencode 2, pi, oh-my-pi, Hermes or Grok Build.
//!
//! The `harnessLaunchBody` / `harnessMissing` cases of `harness.test.ts` live in the tests below.

use std::time::Duration;

use anyhow::{bail, Result};
use base64::Engine as _;
use regex::RegexBuilder;

use crate::core::adapter::{require_adapter, AdapterMethod, OpenTabOpts};
use crate::core::config::home_dir;
use crate::core::config_dirs::resolve_path;
use crate::core::harness::{harness_args, Harness, HarnessOpts};
use crate::core::open_session::read_tab;
use crate::core::orca::real_or;
use crate::core::shell::{platform_name, resolve_tab_shell, shell_quote_arg, tab_launch_argv};

/// What `open_harness_session` opens.
#[derive(Debug, Clone)]
pub struct OpenHarnessOptions {
    pub engine: Harness,
    pub tab_name: String,
    pub dir: String,
    /// The first turn, on argv: each harness runs it as the first turn of its TUI.
    pub prompt: Option<String>,
    pub resume_id: Option<String>,
    pub model: Option<String>,
    pub after_active: bool,
    /// `None` = leave the colour alone; `Some(None)` = clear it.
    pub color: Option<Option<String>>,
    pub background: bool,
}

/// What a shell prints when the program is not installed.
pub fn harness_missing(screen: &str, engine: Harness) -> bool {
    let word = regex::escape(engine.bin());
    let label = engine.label();
    // The TS interpolates the label unescaped; no label holds a regex metacharacter.
    let pattern =
        format!(r"(command not found: {word}\b|\b{word}: command not found|'{word}' is not recognized|{label} was not found on PATH)");
    RegexBuilder::new(&pattern).case_insensitive(true).build().map(|r| r.is_match(screen)).unwrap_or(false)
}

/// Open a tab running opencode, opencode 2, pi, Hermes or Grok Build.
///
/// Like Codex, the prompt rides on argv, so nothing is typed into the TUI and there is no paste to confirm. None of
/// the three documents what its ready screen says, so cctabs does not wait for one; it watches the first seconds only
/// for the shell saying the program is not installed.
pub fn open_harness_session(opts: &OpenHarnessOptions) -> Result<String> {
    // `resolve(dir.replace(/^~/, homedir()))`: any leading `~`, as the TS has it.
    let requested_dir = match opts.dir.strip_prefix('~') {
        Some(rest) => resolve_path(&format!("{}{rest}", home_dir().to_string_lossy())),
        None => resolve_path(&opts.dir),
    };
    if !std::path::Path::new(&requested_dir).exists() {
        bail!("Directory does not exist: {requested_dir}");
    }
    let dir = real_or(&requested_dir);
    let adapter = require_adapter();
    let label = opts.engine.label();
    if !adapter.implements(AdapterMethod::OpenTabDirect) {
        bail!("{label} tabs need a backend that opens a tab with a command (Tabby with its plugin, or Orca).");
    }

    let shell = resolve_tab_shell();
    let args = harness_args(
        opts.engine,
        &HarnessOpts {
            prompt: opts.prompt.clone(),
            resume_id: opts.resume_id.clone(),
            model: opts.model.clone(),
            name: Some(opts.tab_name.clone()),
        },
    );
    let open = adapter.open_tab_direct(&OpenTabOpts {
        cwd: dir,
        title: opts.tab_name.clone(),
        command: shell.command.clone(),
        args: tab_launch_argv(&shell, &harness_launch_body(opts.engine, &args, shell.posix, platform_name())),
        after_active: opts.after_active,
        color: opts.color.clone(),
        background: opts.background,
        workspace: None,
    });
    let Some(open) = open else {
        bail!("{label} tabs need a backend that opens a tab with a command (Tabby with its plugin, or Orca).");
    };
    let nb = open?;

    for _ in 0..6 {
        std::thread::sleep(Duration::from_millis(700));
        let screen = read_tab(adapter.as_ref(), &nb.block_id, 40);
        if harness_missing(&screen, opts.engine) {
            bail!("{label} is not installed in the tab's shell. Install it with: {}", opts.engine.install());
        }
    }
    Ok(nb.tab_id)
}

fn json<T: serde::Serialize + ?Sized>(v: &T) -> String {
    serde_json::to_string(v).unwrap_or_default()
}

/// The shell line that starts the harness. On POSIX every word is quoted. On Windows no user text reaches cmd or Git
/// Bash (see `codex_launch_body` for the failures that taught this): an encoded Node bootstrap finds the program and
/// starts it with an argv array and shell:false — a native `.exe` directly, an npm `.cmd` shim through the script the
/// shim points at, since a `.cmd` cannot be spawned without a shell.
///
/// `posix` is the tab shell's; `platform` is spelled as Node's `process.platform` (see `shell::platform_name`).
pub fn harness_launch_body(engine: Harness, args: &[String], posix: bool, platform: &str) -> String {
    let bin = engine.bin();
    if posix && platform != "win32" {
        return std::iter::once(bin.to_string()).chain(args.iter().map(|a| shell_quote_arg(a))).collect::<Vec<_>>().join(" ");
    }
    let script = format!(
        r#"const {{spawnSync}}=require('node:child_process');
const {{join,dirname}}=require('node:path');
const {{existsSync,readFileSync}}=require('node:fs');
const args={args};
const find=(name)=>(spawnSync('where.exe',[name],{{encoding:'utf8'}}).stdout||'').split(/\r?\n/).map(p=>p.trim()).find(Boolean);
let cmd=find({exe}),pre=[];
if(!cmd){{const shim=find({shim});const m=shim&&[...readFileSync(shim,'utf8').matchAll(/"%~?dp0%?\\([^"]+)"/g)].pop();const entry=m&&join(dirname(shim),m[1]);if(entry&&existsSync(entry)){{cmd=process.execPath;pre=[entry]}}}}
if(!cmd){{console.error({missing});process.exit(1)}}
const child=spawnSync(cmd,[...pre,...args],{{stdio:'inherit',shell:false}});
process.exit(child.status??1);"#,
        args = json(args),
        exe = json(&format!("{bin}.exe")),
        shim = json(&format!("{bin}.cmd")),
        missing = json(&format!("{} was not found on PATH. Install it with: {}", engine.label(), engine.install())),
    );
    let encoded = base64::engine::general_purpose::STANDARD.encode(script.as_bytes());
    if posix {
        let expression = format!("eval(Buffer.from(`{encoded}`,`base64`).toString())");
        format!("node -e {}", shell_quote_arg(&expression))
    } else {
        format!("node -e eval(Buffer.from('{encoded}','base64').toString())")
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use regex::Regex;

    fn decode(body: &str) -> String {
        let encoded = Regex::new(r"[A-Za-z0-9+/=]{40,}").unwrap().find(body).unwrap().as_str().to_string();
        String::from_utf8(base64::engine::general_purpose::STANDARD.decode(encoded).unwrap()).unwrap()
    }

    #[test]
    fn posix_launch_line_quotes_every_word() {
        assert_eq!(
            harness_launch_body(Harness::Pi, &["--".into(), "it's done; rm -rf /".into()], true, "darwin"),
            r"pi '--' 'it'\''s done; rm -rf /'"
        );
    }

    #[test]
    fn windows_launch_line_carries_no_user_text_for_cmd_or_git_bash_to_parse() {
        let prompt = "echo %PATH% & del /q * \"quoted\" !bang!\r\nline 2\\";
        for posix in [false, true] {
            let arg = format!("--prompt={prompt}");
            let body = harness_launch_body(Harness::Opencode, std::slice::from_ref(&arg), posix, "win32");
            assert!(body.starts_with("node -e "));
            for bad in ["%PATH%", "&", "\"quoted\"", "!bang!", "line 2"] {
                assert!(!body.contains(bad), "{bad} in {body}");
            }
            let script = decode(&body);
            assert!(script.contains(&serde_json::to_string(&vec![arg.clone()]).unwrap()));
            assert!(script.contains("shell:false"));
        }
    }

    #[test]
    fn opencode_2_runs_the_opencode_binary_and_its_missing_install_message_names_it() {
        assert_eq!(harness_launch_body(Harness::Opencode2, &["--prompt=hi".into()], true, "darwin"), "opencode '--prompt=hi'");
        assert!(harness_missing("zsh: command not found: opencode", Harness::Opencode2));
        assert!(harness_missing("zsh: command not found: grok", Harness::Grok));
        let win = harness_launch_body(Harness::Opencode2, &[], false, "win32");
        let script = decode(&win);
        assert!(script.contains("\"opencode.exe\""));
        assert!(!script.contains("opencode2.exe"));
    }

    /// The bootstrap is byte-for-byte the TS template (trimmed), so a Windows tab runs the same script.
    #[test]
    fn windows_bootstrap_matches_the_ts_template() {
        let script = decode(&harness_launch_body(Harness::Pi, &["a".into()], false, "win32"));
        assert!(script.starts_with("const {spawnSync}=require('node:child_process');\n"));
        assert!(script.contains("const args=[\"a\"];\n"));
        assert!(script.contains(".split(/\\r?\\n/)"));
        assert!(script.contains(r#"matchAll(/"%~?dp0%?\\([^"]+)"/g)"#));
        assert!(script.contains("{cmd=process.execPath;pre=[entry]}}\n"));
        assert!(script.ends_with("process.exit(child.status??1);"));
    }
}
