//! Port of `src/commands/account.ts`: add another Claude account as a backend preset, or list them.
//!
//! No TS test file exists for this command; the pure parts are tested in `core/account.rs`.

use std::io::{IsTerminal, Read};
use std::process::{Command as Proc, Stdio};
use std::time::{Duration, Instant};

use crate::cli::{Arg, Command, Ctx};
use crate::commands::backends::pad_end;
use crate::core::account::{
    account_name_problem, default_account_config_dir, is_account_preset, parse_auth_status, write_account_preset, AuthStatus,
};
use crate::core::adapter::{require_adapter, AdapterMethod, OpenTabOpts};
use crate::core::backends::{list_backend_specs, resolve_backend};
use crate::core::config::{config_path, home_dir};
use crate::core::shell::{resolve_tab_shell, shell_quote_arg, tab_launch_argv};
use crate::log;

type EnvVars = Vec<(String, String)>;

/// `claude auth status` for one environment (20 s timeout, as the TS `spawnSync` had). CLAUDE_CODE_OAUTH_TOKEN is
/// dropped for the person's own login, so an inherited account token can't answer for it.
fn auth_status(env: &EnvVars) -> Option<AuthStatus> {
    let mut child = Proc::new("claude")
        .args(["auth", "status", "--json"])
        .env_clear()
        .envs(env.iter().cloned())
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .ok()?;
    let mut stdout = child.stdout.take()?;
    let reader = std::thread::spawn(move || {
        let mut s = String::new();
        let _ = stdout.read_to_string(&mut s);
        s
    });
    let deadline = Instant::now() + Duration::from_millis(20_000);
    let status = loop {
        match child.try_wait() {
            Ok(Some(st)) => break Some(st),
            Ok(None) if Instant::now() < deadline => std::thread::sleep(Duration::from_millis(50)),
            _ => {
                let _ = child.kill();
                let _ = child.wait();
                break None;
            }
        }
    };
    let out = reader.join().unwrap_or_default();
    if status?.code() == Some(0) {
        parse_auth_status(&out)
    } else {
        None
    }
}

fn own_env() -> EnvVars {
    std::env::vars()
        .filter(|(k, _)| !matches!(k.as_str(), "CLAUDE_CODE_OAUTH_TOKEN" | "CLAUDE_CONFIG_DIR" | "CCTABS_ACTIVE_BACKEND"))
        .collect()
}

/// The sign-in has to be a person at a keyboard (OAuth in a browser). So from an agent's Bash tool, which has no
/// terminal, the command opens a tab and runs itself there, where the person can sign in.
fn open_in_tab(name: &str, config_dir: &str) -> anyhow::Result<()> {
    let adapter = require_adapter();
    if !adapter.implements(AdapterMethod::OpenTabDirect) {
        log::fail("`cctabs account add` needs a terminal to sign in from. Run it yourself in a terminal tab.");
    }
    let shell = resolve_tab_shell();
    let exe = std::env::current_exe()?.to_string_lossy().into_owned();
    let me: Vec<String> =
        [exe.as_str(), "account", "add", name, "--config-dir", config_dir].iter().map(|s| s.to_string()).collect();
    let body = if shell.posix {
        me.iter().map(|s| shell_quote_arg(s)).collect::<Vec<_>>().join(" ")
    } else {
        me.iter().map(|s| format!("\"{s}\"")).collect::<Vec<_>>().join(" ")
    };
    let opts = OpenTabOpts {
        cwd: home_dir().to_string_lossy().into_owned(),
        title: format!("account: {name}"),
        command: shell.command.clone(),
        args: tab_launch_argv(&shell, &body),
        after_active: true,
        ..Default::default()
    };
    let opened = match adapter.open_tab_direct(&opts) {
        Some(r) => r?,
        None => log::fail("`cctabs account add` needs a terminal to sign in from. Run it yourself in a terminal tab."),
    };
    adapter.close_socket();
    let short: String = opened.tab_id.chars().take(8).collect();
    log::success(format!(
        "Opened tab \"account: {name}\" [{short}]. Sign in as {name}'s account there; the tab says when the preset is saved."
    ));
    log::info(format!("Then: cctabs new <tab> <dir> -b {name}"));
    Ok(())
}

fn add_account(name: &str, config_dir: &str) -> anyhow::Result<()> {
    log::info(format!("Adding the Claude account \"{name}\" (its own config dir: {config_dir})."));
    log::info("A browser opens next. Sign in as the account you are adding, not as yourself.");
    let mut env = own_env();
    env.push(("CLAUDE_CONFIG_DIR".into(), config_dir.into()));

    let login = Proc::new("claude").args(["auth", "login"]).env_clear().envs(env.iter().cloned()).status();
    let code = login.ok().and_then(|s| s.code());
    if code != Some(0) {
        let shown = code.map(|c| c.to_string()).unwrap_or_else(|| "abnormally".into());
        log::fail(format!("`claude auth login` exited {shown}; nothing was saved."));
    }

    let theirs = auth_status(&env);
    let mine = auth_status(&own_env());
    if let (Some(t), Some(m)) = (&theirs, &mine) {
        if t.logged_in && m.email.is_some() && t.email == m.email {
            log::warn(format!(
                "That signed in as {}, your own account. Sign in as the other account: `CLAUDE_CONFIG_DIR={config_dir} claude auth login`.",
                m.email.as_deref().unwrap_or("")
            ));
        }
    }

    if let Err(e) = write_account_preset(name, config_dir, None) {
        log::fail(e.to_string());
    }
    let runs_as = match &theirs {
        Some(t) if t.logged_in => format!(" -b {name} runs as {}.", t.email.as_deref().unwrap_or("the new account")),
        _ => String::new(),
    };
    log::success(format!("Saved [backends.{name}] in {}.{runs_as}", config_path().display()));
    log::info(format!("Use it: cctabs new <tab> <dir> -b {name}"));
    Ok(())
}

/// `--config-dir` with a leading `~` (alone or before `/`) expanded to the home folder.
fn expand_tilde(dir: &str, home: &str) -> String {
    if dir == "~" {
        return home.to_string();
    }
    match dir.strip_prefix("~/") {
        Some(rest) => format!("{home}/{rest}"),
        None => dir.to_string(),
    }
}

pub const COMMAND: Command = Command {
    name: "account",
    description: "Add another Claude account (a client's, an org's) as a backend preset: `cctabs account add <name>` opens a tab where YOU sign in as that account, in its own config dir; no token is stored. `cctabs account list` shows the accounts. Then `cctabs new <tab> <dir> -b <name>`.",
    args: &[
        Arg::positional("action", "add | list"),
        Arg::string("config-dir", "The account's Claude config dir (default ~/.claude-<name>)"),
    ],
    run,
};

fn run(ctx: &Ctx) -> anyhow::Result<()> {
    let action = ctx.pos(1);
    let name = ctx.pos(2);

    if action == Some("list") {
        let accounts: Vec<_> = list_backend_specs().into_iter().filter(|(_, spec)| is_account_preset(&spec.env)).collect();
        if accounts.is_empty() {
            log::info("No other Claude accounts yet. Add one: cctabs account add <name>");
            return Ok(());
        }
        for (n, spec) in &accounts {
            let dir = cctabs_core::backends::env_get(&spec.env, "CLAUDE_CONFIG_DIR").unwrap_or("(default config dir)");
            log::log(format!("  {} {dir}", pad_end(n, 22)));
        }
        return Ok(());
    }
    if action != Some("add") {
        log::fail("Usage: cctabs account add <name>  |  cctabs account list");
    }

    if let Some(problem) = account_name_problem(name) {
        log::fail(problem);
    }
    let name = name.unwrap_or("");
    if resolve_backend(name).is_some() {
        log::fail(format!(
            "A backend preset \"{name}\" already exists (`cctabs backends`). Pick another name, or remove [backends.{name}] from {} first.",
            config_path().display()
        ));
    }

    let config_dir = match ctx.str("config-dir") {
        Some(d) => expand_tilde(d, &home_dir().to_string_lossy()),
        None => default_account_config_dir(name).to_string_lossy().into_owned(),
    };
    if !std::io::stdin().is_terminal() {
        return open_in_tab(name, &config_dir);
    }
    add_account(name, &config_dir)
}

#[cfg(test)]
mod tests {
    use super::expand_tilde;

    #[test]
    fn tilde_expands_only_alone_or_before_a_slash() {
        assert_eq!(expand_tilde("~", "/h"), "/h");
        assert_eq!(expand_tilde("~/x", "/h"), "/h/x");
        assert_eq!(expand_tilde("~x/y", "/h"), "~x/y");
        assert_eq!(expand_tilde("/abs", "/h"), "/abs");
    }
}
