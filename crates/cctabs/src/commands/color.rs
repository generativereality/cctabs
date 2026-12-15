//! Port of `src/commands/color.ts`: set or clear a tab's colour.

use crate::cli::{Arg, Command, Ctx};
use crate::core::adapter::require_adapter;
use crate::core::colors::{apply_tab_color, resolve_tab_color, tab_color_names, TAB_COLORS};
use crate::log;

/// Palette name for a resolved colour, so output names what the user typed.
fn describe_color(color: Option<&str>) -> String {
    let Some(color) = color else { return "none".into() };
    match TAB_COLORS.iter().find(|(_, hex)| *hex == color) {
        Some((name, _)) => format!("{name} ({color})"),
        None => color.to_string(),
    }
}

/// `TAB_COLOR_NAMES.join(', ')` baked into the description (a test keeps them in step).
const COLOR_DESCRIPTION: &str = "Colour: blue, green, orange, purple, red, yellow, none or a hex value like \"#0275d8\"";

pub const COMMAND: Command = Command {
    name: "color",
    description: "Set or clear a tab's colour",
    args: &[Arg::positional("tab", "Tab name or ID prefix"), Arg::positional("color", COLOR_DESCRIPTION)],
    run,
};

fn short8(s: &str) -> String {
    s.chars().take(8).collect()
}

fn run(ctx: &Ctx) -> anyhow::Result<()> {
    let query = ctx.pos(1).unwrap_or("");
    let Some(color_input) = ctx.pos(2).filter(|_| !query.is_empty()) else {
        log::fail(format!("Usage: cctabs color <tab> <{}|#rrggbb>", tab_color_names().join("|")));
    };

    // Validate before touching the terminal, so a typo costs nothing.
    let color = match resolve_tab_color(color_input) {
        Ok(c) => c,
        Err(e) => log::fail(e.to_string()),
    };

    let adapter = require_adapter();
    let data = adapter.get_all_data()?;
    let matches = adapter.resolve_tab(query, &data.tab_order, &data.tab_names, false)?;
    if matches.is_empty() {
        log::fail(format!("No tab matching '{query}'"));
    }
    if matches.len() > 1 {
        log::error(format!("Multiple tabs match '{query}':"));
        for tid in &matches {
            let name = data.tab_names.get(tid).map(String::as_str).unwrap_or("undefined");
            log::log(format!("  \"{name}\"  [{}]", short8(tid)));
        }
        std::process::exit(1);
    }

    let tab_id = &matches[0];
    let tab_name = data.tab_names.get(tab_id).cloned().unwrap_or_else(|| short8(tab_id));
    // Reported only by plugins that advertise `tab-color`; `None` means "unknown", which is why it's only mentioned
    // when we actually have it.
    let previous: Option<Option<String>> =
        data.tabs_by_id.get(tab_id).and_then(|blocks| blocks.iter().find(|b| b.view == "term")).and_then(|b| b.color.clone());

    let applied = apply_tab_color(adapter.as_ref(), tab_id, color.as_deref())?;
    adapter.close_socket();

    if !applied {
        // supports_tab_color() has already explained why. Exit non-zero: unlike a spawn, colouring *is* the whole job
        // here, so silently succeeding would be a lie.
        std::process::exit(1);
    }

    let from = match &previous {
        Some(p) if *p != color => format!("{} → ", describe_color(p.as_deref())),
        _ => String::new(),
    };
    log::success(format!("Tab \"{tab_name}\" colour: {from}{}", describe_color(color.as_deref())));
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn description_lists_the_palette() {
        assert_eq!(COLOR_DESCRIPTION, format!("Colour: {} or a hex value like \"#0275d8\"", tab_color_names().join(", ")));
    }

    #[test]
    fn describes_palette_and_hex() {
        assert_eq!(describe_color(None), "none");
        assert_eq!(describe_color(Some("#0275d8")), "blue (#0275d8)");
        assert_eq!(describe_color(Some("#123456")), "#123456");
    }
}
