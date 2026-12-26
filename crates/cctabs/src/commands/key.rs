//! Port of `src/commands/key.ts`.
//!
//! `cctabs key <tab> <option> --question <text>` — answer the menu a tab is showing (a question, a permission prompt,
//! a plan approval) with one option.
//!
//! `send` is the wrong tool for a menu: typed text goes nowhere useful while a menu has the keyboard, and a bare Enter
//! picks whatever the cursor happens to be on. This presses one named option, and only when the menu on screen asks
//! the question the caller expects — so an answer chosen for one question can never land on a different one that
//! appeared in the meantime.
//!
//! Like the trust dialog (open_session.rs), Enter is pressed only once the cursor has been SEEN on the chosen option:
//! move by the difference, re-read, then confirm. An unreadable cursor means nothing is pressed.

use std::thread::sleep;
use std::time::Duration;

use crate::cli::{Arg, Command, Ctx};
use crate::core::adapter::require_adapter;
use crate::core::claude_procs::read_process_table;
use crate::core::menu::{pick_option, read_menu, Menu};
use crate::core::open_session::read_tab;
use crate::core::tab_gone::gone_tabs;
use crate::core::tab_target::{resolve_tab_target, TabTargetResult};
use crate::log;

pub const COMMAND: Command = Command {
    name: "key",
    description: "Answer the menu a tab is showing (a question, a permission prompt) with one option, by number or label. Presses it only when the menu asks the --question you expect, and only once the cursor is seen on that option.",
    args: &[
        Arg::positional("target", "Tab name, tab ID prefix, or block ID prefix"),
        Arg::string("question", "Text the menu's question must contain (spaces and case in it don't matter). Required: it is what stops an answer meant for one question landing on another.").short('q'),
        Arg::boolean("dry", "Show the menu as read and the option that would be pressed, and press nothing"),
    ],
    run,
};

fn ms(n: u64) {
    sleep(Duration::from_millis(n));
}

fn take(s: &str, n: usize) -> String {
    s.chars().take(n).collect()
}

fn run(ctx: &Ctx) -> anyhow::Result<()> {
    let query = ctx.pos(1).unwrap_or("");
    let choice = ctx.pos(2).unwrap_or("");
    let question = ctx.str("question");
    if query.is_empty() || choice.is_empty() {
        log::fail("Usage: cctabs key <tab> <option> --question \"<text of the question>\"");
    }
    let Some(question) = question.filter(|q| !q.trim().is_empty()) else {
        log::fail("--question is required: the text the menu's question must contain.");
    };

    let adapter = require_adapter();
    let data = adapter.get_all_data()?;
    let target = match resolve_tab_target(adapter.as_ref(), query, &data.tabs_by_id, &data.tab_order, &data.tab_names)? {
        TabTargetResult::Ok(t) => t,
        TabTargetResult::Err { message, lines } => {
            log::error(message);
            for line in lines.unwrap_or_default() {
                log::log(line);
            }
            std::process::exit(1);
        }
    };
    let block_id = target.block_id.clone();
    let tab = target.name.clone().unwrap_or_else(|| take(&block_id, 8));
    let read = || -> Option<Menu> { read_menu(&read_tab(adapter.as_ref(), &block_id, 80), question) };

    if let Some(tid) = target.tab_id.as_deref() {
        if gone_tabs(adapter.as_ref(), &data, read_process_table().as_deref()).gone.contains(tid) {
            log::fail(format!("\"{tab}\" only shows its last screen: its program has ended. Nothing pressed. Bring it back with `cctabs resume {tab} <dir>`."));
        }
    }

    let Some(menu) = read() else {
        log::error(format!("\"{tab}\" shows no menu asking \"{question}\". Nothing pressed. Check with: cctabs scrollback {tab}"));
        std::process::exit(2);
    };
    let n = match pick_option(&menu, choice) {
        Ok(n) => n,
        Err(why) => {
            log::error(format!("Not pressed: {why}."));
            std::process::exit(3);
        }
    };
    let label = menu.options.iter().find(|o| o.n == n).map(|o| take(&o.text, 60)).unwrap_or_default();

    if ctx.flag("dry") {
        for o in &menu.options {
            let mark = if Some(o.n) == menu.cursor { "❯" } else { " " };
            log::log(format!("{mark} {}. {}", o.n, take(&o.text, 70)));
        }
        log::info(format!("Would press option {n} ({label}). Nothing pressed (--dry)."));
        return Ok(());
    }

    for attempt in 0..4 {
        let now = if attempt == 0 { Some(menu.clone()) } else { read() };
        let Some(now) = now else { break };
        let Some(cursor) = now.cursor else {
            ms(500);
            continue;
        };
        let delta = n as i64 - cursor as i64;
        for _ in 0..delta.unsigned_abs() {
            adapter.send_input(&block_id, if delta > 0 { "\x1b[B" } else { "\x1b[A" })?;
            ms(150);
        }
        if delta != 0 {
            ms(400);
        }
        match read() {
            Some(after) if after.cursor == Some(n) => {}
            _ => continue,
        }

        adapter.send_input(&block_id, "\r")?;
        for _ in 0..12 {
            ms(500);
            if read().is_none() {
                log::success(format!("Answered \"{tab}\": {n}. {label}"));
                return Ok(());
            }
        }
        log::warn(format!("Pressed Enter on option {n} in \"{tab}\", but the menu is still on screen. Check with: cctabs scrollback {tab}"));
        std::process::exit(4);
    }
    log::error(format!("Could not see the cursor reach option {n} in \"{tab}\", so Enter was not pressed. Check with: cctabs scrollback {tab}"));
    std::process::exit(4);
}
