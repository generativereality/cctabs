//! Port of `src/commands/scrollback.ts`: show the last painted lines of a tab or block.

use std::io::Write;

use crate::cli::{Arg, Command, Ctx};
use crate::core::adapter::require_adapter;
use crate::core::input_draft::mark_suggestion;
use crate::core::tab_target::{resolve_tab_target, TabTargetResult};
use crate::log;

pub const COMMAND: Command = Command {
    name: "scrollback",
    description: "Show terminal output for a tab or block (default: last 50 lines). This is the last PAINTED FRAME — a tab mid-turn shows a spinner and little else, so use `cctabs transcript` to read what it has actually said. Claude's dim prompt suggestion in an empty input box is shown as `⟨suggestion: …⟩`: it is not a typed draft.",
    args: &[
        Arg::positional("target", "Tab name, tab ID prefix, or block ID prefix"),
        // No `default` here on purpose: a default fills the value in unconditionally, which would make the `[n]`
        // positional below unreachable.
        Arg::number("lines", "Number of lines to show (default: 50)"),
    ],
    run,
};

/// JS `Number(s)` for the `[n]` positional: `None` for NaN / ±Infinity (missing counts as NaN).
fn js_number(s: Option<&str>) -> Option<f64> {
    let t = s?.trim();
    if t.is_empty() {
        return Some(0.0);
    }
    t.parse::<f64>().ok().filter(|n| n.is_finite())
}

/// `--lines`, else a bare positive `[n]`, else 50.
fn line_count(lines_opt: Option<f64>, positional: Option<&str>) -> f64 {
    lines_opt.unwrap_or_else(|| js_number(positional).filter(|n| *n > 0.0).unwrap_or(50.0))
}

fn run(ctx: &Ctx) -> anyhow::Result<()> {
    let query = ctx.pos(1).unwrap_or("");
    // `[n]` as a bare second positional, matching the shape the skill documents (`cctabs scrollback <tab> [n]`),
    // which --lines alone never supported.
    let lines = line_count(ctx.num("lines"), ctx.pos(2));
    if query.is_empty() {
        log::fail("Tab name or block ID is required");
    }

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

    let block_id = &target.block_id;
    let text = adapter.scrollback(block_id, lines.max(0.0) as usize);
    // A prompt suggestion is dim ghost text, but the stream has no dimness, so ask the screen what is really in the
    // box and mark it (input_draft.rs).
    let out = match adapter.input_draft(block_id) {
        Some(state) => mark_suggestion(&text, &state),
        None => text,
    };
    let mut so = std::io::stdout().lock();
    so.write_all(out.as_bytes())?;
    so.flush()?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn lines_from_option_positional_or_default() {
        assert_eq!(line_count(Some(10.0), Some("5")), 10.0);
        assert_eq!(line_count(None, Some("5")), 5.0);
        assert_eq!(line_count(None, None), 50.0);
        assert_eq!(line_count(None, Some("abc")), 50.0);
        assert_eq!(line_count(None, Some("0")), 50.0);
        assert_eq!(line_count(None, Some("-3")), 50.0);
    }
}
