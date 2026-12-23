//! cctabs: Claude Code and Codex CLI tab manager. Terminal tabs as the UI, no tmux.
//!
//! One program, no Node. Ported from the TypeScript cctabs (`src/`), one Rust file per TypeScript file.

mod cli;
mod commands;
mod core;
mod log;
mod types;

use cli::Parsed;

fn main() {
    // `cctabs sessions | head` closes the pipe early: end quietly like a C program (and Node) does, rather than
    // panicking on the next print.
    #[cfg(unix)]
    unsafe {
        libc::signal(libc::SIGPIPE, libc::SIG_DFL);
    }
    let argv: Vec<String> = std::env::args().skip(1).collect();
    std::process::exit(run(argv));
}

fn run(argv: Vec<String>) -> i32 {
    // The detached daily registry check `notify_if_outdated` starts: hidden, never listed in help.
    if argv.first().map(|s| s.as_str()) == Some(core::version_check::CHECK_ARG) {
        core::version_check::run_check();
        return 0;
    }
    // What a Windows tab runs in place of the old Node bootstraps: a Codex launch, and a cmd.exe suspended-tab
    // placeholder. Hidden, never listed in help, and no update check (their stdout is the tab).
    if argv.first().map(|s| s.as_str()) == Some(core::open_codex::LAUNCH_ARG) {
        return core::open_codex::run_launch(&argv[1..]);
    }
    if argv.first().map(|s| s.as_str()) == Some(core::codex_placeholder::PLACEHOLDER_ARG) {
        return core::codex_placeholder::run_placeholder(&argv[1..]);
    }
    // What a tab in the Herdr app runs beside Claude, so it comes back after a restart. Hidden too.
    if let Some(code) = core::resume_report::run_hidden(&argv) {
        return code;
    }
    let registry = commands::registry();
    // The update check: stderr only, never stdout (stdout is data for `--json` readers).
    core::version_check::notify_if_outdated();

    let first = argv.first().map(|s| s.as_str());
    match first {
        None => return dispatch("sessions", &registry, &["sessions".to_string()]),
        Some("-h") | Some("--help") => {
            print!("{}", cli::top_help(&registry));
            return 0;
        }
        Some("-v") | Some("--version") => {
            println!("{}", cli::VERSION);
            return 0;
        }
        _ => {}
    }
    let name = first.unwrap();
    if name.starts_with('-') {
        // Options with no command go to the default command, as gunshi did.
        let mut a = vec!["sessions".to_string()];
        a.extend(argv.iter().cloned());
        return dispatch("sessions", &registry, &a);
    }
    if !registry.iter().any(|(n, _)| *n == name) {
        // gunshi ran the default command for an unknown word; say so instead.
        log::error(format!("`{name}` is not a cctabs command. See `cctabs --help`."));
        return 1;
    }
    dispatch(name, &registry, &argv)
}

fn dispatch(name: &str, registry: &[(&'static str, cli::Command)], argv: &[String]) -> i32 {
    let Some((_, cmd)) = registry.iter().find(|(n, _)| *n == name) else {
        log::error(format!("`{name}` is not a cctabs command. See `cctabs --help`."));
        return 1;
    };
    match cli::parse(name, cmd.args, argv) {
        Parsed::Help => {
            print!("{}", cli::command_help(cmd));
            0
        }
        Parsed::Version => {
            println!("{}", cli::VERSION);
            0
        }
        Parsed::Invalid(m) => {
            println!("{m}");
            1
        }
        Parsed::Unknown(m) => {
            log::error(m);
            1
        }
        Parsed::Run(ctx) => match (cmd.run)(&ctx) {
            Ok(()) => 0,
            Err(e) => {
                eprintln!("{e:#}");
                1
            }
        },
    }
}
