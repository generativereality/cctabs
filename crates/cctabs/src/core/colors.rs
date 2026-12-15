//! Port of `src/core/colors.ts`: tab colours, and degrading quietly against a backend that can't show them.

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::OnceLock;

use anyhow::{bail, Result};
use regex::Regex;

use crate::core::adapter::{AdapterMethod, TerminalAdapter};

/// Capability token advertised by tabby-cctabs. Colour support is a plugin-side feature, so it has to be probed: a
/// plugin predating it ignores an unknown `color` field on `POST /api/tabs/new` without complaint, and 404s the
/// `PUT /api/tabs/:uuid/color` route. Neither is distinguishable from "the colour was applied and simply didn't
/// render", so we ask first and say so when the answer is no.
pub const CAP_TAB_COLOR: &str = "tab-color";

/// Tabby's own tab palette, from `TAB_COLORS` in tabby-core/src/utils.ts, in the order Tabby lists them.
///
/// The hex values matter, not just the names: Tabby's right-click → Color menu renders its radio state by comparing
/// `tab.color === color.value` against exactly these strings. Mapping "blue" to any other blue would colour the tab
/// correctly but leave that menu showing no selection — so a cctabs-set colour would look subtly unlike a hand-set
/// one. Keep these in step with upstream.
pub const TAB_COLORS: [(&str, &str); 6] = [
    ("blue", "#0275d8"),
    ("green", "#5cb85c"),
    ("orange", "#f0ad4e"),
    ("purple", "#613d7c"),
    ("red", "#d9534f"),
    ("yellow", "#ffd500"),
];

/// The hex for a palette name.
pub fn tab_color(name: &str) -> Option<&'static str> {
    TAB_COLORS.iter().find(|(n, _)| *n == name).map(|(_, h)| *h)
}

/// Names accepted by `--color`, in the order Tabby lists them, plus `none`.
pub fn tab_color_names() -> Vec<&'static str> {
    TAB_COLORS.iter().map(|(n, _)| *n).chain(std::iter::once("none")).collect()
}

fn hex_re() -> &'static Regex {
    static R: OnceLock<Regex> = OnceLock::new();
    R.get_or_init(|| Regex::new(r"(?i)^#(?:[0-9a-f]{3}|[0-9a-f]{6}|[0-9a-f]{8})$").unwrap())
}

/// Turn a user-supplied `--color` value into what `BaseTabComponent.color` wants: a CSS colour string, or `None` to
/// clear the colour.
///
/// Accepts a palette name (`blue`), a hex literal (`#0275d8`, `#08d`, `#0275d8ff`), or `none` to clear. Anything else
/// is an error — Tabby applies the value straight to a `[style.background-color]` binding, so an unrecognised colour
/// would just quietly fail to render, and a flag that does nothing is worse than one that says why.
pub fn resolve_tab_color(input: &str) -> Result<Option<String>> {
    let value = input.trim();
    if value.is_empty() {
        return Ok(None);
    }
    let lower = value.to_lowercase();
    if lower == "none" || lower == "no-color" || lower == "default" {
        return Ok(None);
    }
    if let Some(hex) = tab_color(&lower) {
        return Ok(Some(hex.to_string()));
    }
    if hex_re().is_match(value) {
        return Ok(Some(lower));
    }
    bail!(
        "Unknown color \"{input}\". Use one of {}, or a hex value like \"#0275d8\".",
        tab_color_names().join(", ")
    )
}

/// The colour a freshly-minted tab should get, in precedence order:
///
///   1. an explicit `--color`
///   2. `[backends.<name>] color` for the preset being launched
///   3. `[defaults] color`
///
/// Returns `None` when no colour is configured at any level — distinct from `Some(None)`, which is an explicit "clear
/// it". Callers must not call the plugin at all for `None`, or every uncoloured tab would cost a capability probe.
pub fn resolve_color_preference(explicit: Option<&str>, backend_color: Option<&str>, default_color: Option<&str>) -> Result<Option<Option<String>>> {
    let candidate = [explicit, backend_color, default_color].into_iter().flatten().find(|s| !s.is_empty());
    match candidate {
        None => Ok(None),
        Some(c) => Ok(Some(resolve_tab_color(c)?)),
    }
}

static WARNED_UNSUPPORTED: AtomicBool = AtomicBool::new(false);

/// Whether the connected plugin can colour tabs, warning once per process when it can't.
///
/// Degrade, never fail: a user whose plugin is older than their CLI still wants the tab — losing the spawn (and
/// whatever was going to run in it) over a cosmetic field is much the worse outcome. cctabs commands are one-shot, so
/// a process-wide flag is enough to keep the warning to one line per invocation.
pub fn supports_tab_color(adapter: &dyn TerminalAdapter) -> bool {
    let caps = adapter.backend_capabilities().unwrap_or_default();
    if caps.iter().any(|c| c == CAP_TAB_COLOR) {
        return true;
    }
    if !WARNED_UNSUPPORTED.swap(true, Ordering::SeqCst) {
        // A backend with no colour route at all (Orca's CLI has none) is not an outdated plugin, and must not be told
        // to update one.
        crate::log::warn(if adapter.implements(AdapterMethod::SetTabColor) {
            "This tabby-cctabs build cannot colour tabs — ignoring the requested colour. Update the plugin via Tabby → Settings → Plugins, then restart Tabby."
        } else {
            "This terminal has no way for cctabs to colour tabs — ignoring the requested colour."
        });
    }
    false
}

/// Reset the warn-once latch. For tests, which run many cases in one process.
pub fn reset_tab_color_warning() {
    WARNED_UNSUPPORTED.store(false, Ordering::SeqCst);
}

/// Colour an existing tab, no-op'ing (with one warning) against a plugin that can't. Returns whether the colour was
/// actually applied.
pub fn apply_tab_color(adapter: &dyn TerminalAdapter, tab_id: &str, color: Option<&str>) -> Result<bool> {
    if !adapter.implements(AdapterMethod::SetTabColor) {
        return Ok(false);
    }
    if !supports_tab_color(adapter) {
        return Ok(false);
    }
    match adapter.set_tab_color(tab_id, color) {
        Some(r) => r.map(|_| true),
        None => Ok(false),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::core::adapter::required_stubs;
    use std::sync::Mutex;

    fn hex(name: &str) -> Option<String> {
        tab_color(name).map(String::from)
    }
    fn err(r: Result<impl std::fmt::Debug>) -> String {
        r.unwrap_err().to_string()
    }

    // resolveTabColor
    #[test]
    fn maps_a_palette_name_to_the_exact_hex_tabby_uses() {
        // Not just "a blue": Tabby's right-click → Color menu ticks its radio by comparing tab.color against these
        // literals, so any other blue would make a cctabs-set colour look unlike a hand-set one.
        assert_eq!(resolve_tab_color("blue").unwrap().as_deref(), Some("#0275d8"));
        assert_eq!(resolve_tab_color("green").unwrap().as_deref(), Some("#5cb85c"));
        assert_eq!(resolve_tab_color("orange").unwrap().as_deref(), Some("#f0ad4e"));
        assert_eq!(resolve_tab_color("purple").unwrap().as_deref(), Some("#613d7c"));
        assert_eq!(resolve_tab_color("red").unwrap().as_deref(), Some("#d9534f"));
        assert_eq!(resolve_tab_color("yellow").unwrap().as_deref(), Some("#ffd500"));
    }

    #[test]
    fn is_case_and_whitespace_insensitive_on_names() {
        assert_eq!(resolve_tab_color("  BLUE ").unwrap().as_deref(), Some("#0275d8"));
    }

    #[test]
    fn accepts_3_6_and_8_digit_hex_normalised_to_lowercase() {
        assert_eq!(resolve_tab_color("#08D").unwrap().as_deref(), Some("#08d"));
        assert_eq!(resolve_tab_color("#0275D8").unwrap().as_deref(), Some("#0275d8"));
        assert_eq!(resolve_tab_color("#0275d8FF").unwrap().as_deref(), Some("#0275d8ff"));
    }

    #[test]
    fn treats_none_default_empty_as_clear_the_colour() {
        assert_eq!(resolve_tab_color("none").unwrap(), None);
        assert_eq!(resolve_tab_color("no-color").unwrap(), None);
        assert_eq!(resolve_tab_color("default").unwrap(), None);
        assert_eq!(resolve_tab_color("").unwrap(), None);
    }

    #[test]
    fn rejects_an_unknown_colour_rather_than_silently_doing_nothing() {
        // Tabby binds the value straight into [style.background-color], so a bogus colour would just fail to render
        // with no error anywhere.
        assert!(err(resolve_tab_color("chartreuse")).contains("Unknown color \"chartreuse\""));
        assert!(err(resolve_tab_color("#12345")).contains("Unknown color"));
        assert!(err(resolve_tab_color("rgb(1,2,3)")).contains("Unknown color"));
    }

    #[test]
    fn names_every_palette_entry_in_the_error_message() {
        assert!(err(resolve_tab_color("nope")).contains("blue, green, orange, purple, red, yellow, none"));
    }

    // resolveColorPreference
    #[test]
    fn prefers_an_explicit_color_over_both_defaults() {
        assert_eq!(resolve_color_preference(Some("red"), Some("blue"), Some("green")).unwrap(), Some(hex("red")));
    }

    #[test]
    fn falls_back_to_the_backend_preset_colour() {
        assert_eq!(resolve_color_preference(None, Some("blue"), Some("green")).unwrap(), Some(hex("blue")));
    }

    #[test]
    fn falls_back_to_defaults_color_last() {
        assert_eq!(resolve_color_preference(None, None, Some("green")).unwrap(), Some(hex("green")));
    }

    #[test]
    fn returns_undefined_when_nothing_is_configured_so_no_colour_call_is_made() {
        // None ("don't touch") must stay distinct from Some(None) ("clear it") — otherwise every uncoloured tab would
        // cost a capability probe and would clear colours a user set by hand.
        assert_eq!(resolve_color_preference(None, None, None).unwrap(), None);
        assert_eq!(resolve_color_preference(None, None, Some("")).unwrap(), None);
    }

    #[test]
    fn lets_an_explicit_none_clear_a_configured_default() {
        assert_eq!(resolve_color_preference(Some("none"), Some("blue"), Some("green")).unwrap(), Some(None));
    }

    #[test]
    fn propagates_the_validation_error_from_the_config_supplied_value() {
        assert!(err(resolve_color_preference(None, None, Some("puce"))).contains("Unknown color \"puce\""));
    }

    /// Minimal adapter double — only the members apply_tab_color touches. `caps: None` is an adapter with no notion
    /// of colours at all.
    struct Fake {
        caps: Option<Vec<String>>,
        sink: Mutex<Vec<Option<String>>>,
    }
    impl TerminalAdapter for Fake {
        fn implements(&self, m: AdapterMethod) -> bool {
            self.caps.is_some() && matches!(m, AdapterMethod::SetTabColor | AdapterMethod::BackendCapabilities)
        }
        fn backend_capabilities(&self) -> Option<Vec<String>> {
            self.caps.clone()
        }
        fn set_tab_color(&self, _tab_id: &str, color: Option<&str>) -> Option<Result<()>> {
            self.caps.as_ref()?;
            self.sink.lock().unwrap().push(color.map(String::from));
            Some(Ok(()))
        }
        fn blocks_list(&self) -> Result<Vec<crate::types::Block>> {
            unimplemented!()
        }
        fn send_input(&self, _: &str, _: &str) -> Result<serde_json::Value> {
            unimplemented!()
        }
        required_stubs!();
    }
    fn fake(caps: &[&str]) -> Fake {
        Fake { caps: Some(caps.iter().map(|s| s.to_string()).collect()), sink: Mutex::new(vec![]) }
    }

    // applyTabColor (beforeEach(resetTabColorWarning): each case resets the latch itself)
    #[test]
    fn applies_the_colour_when_the_plugin_advertises_tab_color() {
        reset_tab_color_warning();
        let a = fake(&[CAP_TAB_COLOR]);
        assert!(apply_tab_color(&a, "uuid-1", Some("#0275d8")).unwrap());
        assert_eq!(*a.sink.lock().unwrap(), vec![Some("#0275d8".to_string())]);
    }

    #[test]
    fn degrades_instead_of_throwing_against_a_plugin_without_the_capability() {
        // A user's installed plugin is routinely older than their CLI. Losing the spawn over a cosmetic field would be
        // much the worse outcome.
        reset_tab_color_warning();
        let a = fake(&["spawn-waits-for-pty"]);
        assert!(!apply_tab_color(&a, "uuid-1", Some("#0275d8")).unwrap());
        assert!(a.sink.lock().unwrap().is_empty());
    }

    #[test]
    fn degrades_when_the_adapter_has_no_notion_of_colours_at_all() {
        reset_tab_color_warning();
        let a = Fake { caps: None, sink: Mutex::new(vec![]) };
        assert!(!apply_tab_color(&a, "uuid-1", Some("#0275d8")).unwrap());
    }

    #[test]
    fn passes_null_through_to_clear_a_colour() {
        reset_tab_color_warning();
        let a = fake(&[CAP_TAB_COLOR]);
        apply_tab_color(&a, "uuid-1", None).unwrap();
        assert_eq!(*a.sink.lock().unwrap(), vec![None]);
    }
}
