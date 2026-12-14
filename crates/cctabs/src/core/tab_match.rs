//! Port of `src/core/tab-match.ts`: shared tab-name matching used by every adapter's `resolveTab`.
//!
//! Lives here rather than being copy-pasted per adapter so the matching rules — especially the exact-only mode below,
//! which restore/resume depend on for correctness — can't drift between adapters.
//!
//! `tab_names` is any map of tab id → name. The TS iterated a `Map` in insertion order; [`tabs_named`] takes the
//! pairs in the caller's order, so pass them in tab order (`AllData.tab_order`) where the order shows.

use std::collections::HashMap;
use std::sync::OnceLock;

use regex::Regex;

/// A leading status glyph written by the running process, e.g. Claude Code's `✳ my-tab` while it is working. Kept
/// deliberately narrow: a short run of symbol characters, a space, then the real name.
fn status_marker() -> &'static Regex {
    static R: OnceLock<Regex> = OnceLock::new();
    // TS: /^[^\p{L}\p{N}\s]{1,3}\s+(?=\S)/u — the lookahead becomes a capture of what is stripped.
    R.get_or_init(|| Regex::new(r"^([^\p{L}\p{N}\s]{1,3}\s+)\S").unwrap())
}

/// Strip a transient status glyph from a tab title.
///
/// A Tabby tab with no `customTitle` shows whatever OSC title its process sets, and Claude Code prefixes that title
/// with a spinner glyph while it is busy — so the tab's *identity* flickers between `career-strategy` and
/// `✳ career-strategy` depending on when you look. Everything that matches a tab to a session by name (restore,
/// resume, sort, sessions) silently missed such a tab: `cctabs restore` reported "no session found, skipping" and
/// left it dead.
pub fn normalize_tab_name(raw: &str) -> String {
    let stripped = match status_marker().captures(raw) {
        Some(c) => &raw[c.get(1).unwrap().end()..],
        None => raw,
    };
    stripped.trim().to_string()
}

/// Resolve `query` against the given tab ids. Exact name matches always win — case-sensitive first, then
/// case-insensitive; otherwise, unless `exact` is set, fall back to id-prefix and name-prefix matches.
///
/// `exact`: match by exact name (or exact id) only, with no prefix fallback. The prefix fallback is a convenience for
/// hand-typed queries (`cctabs send gapm …`), but it is actively wrong when the question being asked is "does a tab
/// for THIS session already exist?". A live tab named `gapminder-login` prefix-matches the query `gapminder`, so
/// `cctabs resume gapminder` saw "already running" and refused to resume a session whose tab wasn't open at all.
/// Callers deciding attach-vs-spawn must pass `exact: true`; callers resolving a user-typed target should not.
pub fn match_tabs_by_name(query: &str, tab_ids: &[String], tab_names: &HashMap<String, String>, exact: bool) -> Vec<String> {
    let q = query.to_lowercase();
    let name = |tid: &String| tab_names.get(tid).map(|s| s.as_str()).unwrap_or("");

    // The name exactly as typed wins over its case-only twins: `dal` and `DAL` are two tabs, and `close dal` must not
    // call that ambiguous (2026-10-10).
    let exact_case: Vec<String> = tab_ids.iter().filter(|t| tab_names.get(*t).map(|n| n == query).unwrap_or(false)).cloned().collect();
    if !exact_case.is_empty() {
        return exact_case;
    }

    let exact_any: Vec<String> = tab_ids.iter().filter(|t| name(t).to_lowercase() == q).cloned().collect();
    if !exact_any.is_empty() {
        return exact_any;
    }

    // A full tab id is an exact match too — keep it working in exact mode so ids stay usable as unambiguous handles.
    if exact {
        return tab_ids.iter().filter(|t| *t == query).cloned().collect();
    }

    tab_ids.iter().filter(|t| t.starts_with(query) || name(t).to_lowercase().starts_with(&q)).cloned().collect()
}

/// Other tabs already carrying `name`, ignoring case. Two tabs with one name — or names differing only in case — make
/// every later name-based command (close, send, restore) ambiguous, so `new` and `rename` warn when they are about to
/// create one. A warning, not a refusal: a deliberate twin is allowed.
pub fn tabs_named<'a>(name: &str, tab_names: impl IntoIterator<Item = (&'a String, &'a String)>, except_tab_id: Option<&str>) -> Vec<String> {
    let q = normalize_tab_name(name).to_lowercase();
    tab_names
        .into_iter()
        .filter(|(tid, n)| Some(tid.as_str()) != except_tab_id && normalize_tab_name(n).to_lowercase() == q)
        .map(|(tid, _)| tid.clone())
        .collect()
}

/// The warning for [`tabs_named`]'s result, or `None` when there's no clash.
pub fn name_clash_warning(name: &str, clashes: &[String], tab_names: &HashMap<String, String>) -> Option<String> {
    if clashes.is_empty() {
        return None;
    }
    let list = clashes
        .iter()
        .map(|tid| {
            let n = tab_names.get(tid).map(|s| s.as_str()).unwrap_or("undefined");
            format!("\"{n}\" [{}]", tid.chars().take(8).collect::<String>())
        })
        .collect::<Vec<_>>()
        .join(", ");
    Some(format!(
        "Another tab is already named like \"{name}\": {list}. Name-based commands (close, send, restore) will need the tab id to tell them apart."
    ))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn map(pairs: &[(&str, &str)]) -> HashMap<String, String> {
        pairs.iter().map(|(a, b)| (a.to_string(), b.to_string())).collect()
    }
    fn ids(v: &[&str]) -> Vec<String> {
        v.iter().map(|s| s.to_string()).collect()
    }
    fn tabs() -> (Vec<String>, HashMap<String, String>) {
        let p = [("aaaaaaaa-1111", "gapminder"), ("bbbbbbbb-2222", "gapminder-login"), ("cccccccc-3333", "Portfolio")];
        (p.iter().map(|x| x.0.to_string()).collect(), map(&p))
    }

    #[test]
    fn prefers_an_exact_name_match_over_a_longer_prefix_match() {
        let (i, t) = tabs();
        assert_eq!(match_tabs_by_name("gapminder", &i, &t, false), ids(&["aaaaaaaa-1111"]));
    }
    #[test]
    fn matches_names_case_insensitively() {
        let (i, t) = tabs();
        assert_eq!(match_tabs_by_name("portfolio", &i, &t, false), ids(&["cccccccc-3333"]));
    }
    #[test]
    fn lets_an_exact_case_match_win_over_a_case_only_twin() {
        // `dal` and `DAL` are two tabs; `close dal` used to call that ambiguous.
        let names = map(&[("d1", "dal"), ("d2", "DAL")]);
        assert_eq!(match_tabs_by_name("dal", &ids(&["d1", "d2"]), &names, false), ids(&["d1"]));
        assert_eq!(match_tabs_by_name("DAL", &ids(&["d1", "d2"]), &names, true), ids(&["d2"]));
    }
    #[test]
    fn stays_ambiguous_when_no_candidate_matches_the_case_exactly() {
        let names = map(&[("d1", "dal"), ("d2", "DAL")]);
        assert_eq!(match_tabs_by_name("Dal", &ids(&["d1", "d2"]), &names, false), ids(&["d1", "d2"]));
    }
    #[test]
    fn falls_back_to_name_prefixes_when_nothing_matches_exactly() {
        let (i, t) = tabs();
        assert_eq!(match_tabs_by_name("gapm", &i, &t, false), ids(&["aaaaaaaa-1111", "bbbbbbbb-2222"]));
    }
    #[test]
    fn falls_back_to_id_prefixes() {
        let (i, t) = tabs();
        assert_eq!(match_tabs_by_name("cccccccc", &i, &t, false), ids(&["cccccccc-3333"]));
    }

    #[test]
    fn exact_mode_still_returns_the_exact_name_match() {
        let (i, t) = tabs();
        assert_eq!(match_tabs_by_name("gapminder", &i, &t, true), ids(&["aaaaaaaa-1111"]));
    }
    // The regression: resuming "gapminder" prefix-matched the unrelated live "gapminder-login" tab, so restore/resume
    // concluded the session was already running and skipped it.
    #[test]
    fn exact_mode_does_not_match_a_longer_named_tab_by_prefix() {
        let stale = map(&[("bbbbbbbb-2222", "gapminder-login")]);
        assert_eq!(match_tabs_by_name("gapminder", &ids(&["bbbbbbbb-2222"]), &stale, true), Vec::<String>::new());
    }
    #[test]
    fn exact_mode_does_not_match_a_name_prefix() {
        let (i, t) = tabs();
        assert_eq!(match_tabs_by_name("gapm", &i, &t, true), Vec::<String>::new());
    }
    #[test]
    fn exact_mode_does_not_match_an_id_prefix_but_does_match_a_full_id() {
        let (i, t) = tabs();
        assert_eq!(match_tabs_by_name("cccccccc", &i, &t, true), Vec::<String>::new());
        assert_eq!(match_tabs_by_name("cccccccc-3333", &i, &t, true), ids(&["cccccccc-3333"]));
    }

    #[test]
    fn returns_every_tab_sharing_an_exact_name() {
        let dupes = map(&[("t1", "notes"), ("t2", "notes"), ("t3", "other")]);
        assert_eq!(match_tabs_by_name("notes", &ids(&["t1", "t2", "t3"]), &dupes, true), ids(&["t1", "t2"]));
    }

    #[test]
    fn strips_claude_codes_working_glyph_so_a_busy_tab_keeps_its_identity() {
        assert_eq!(normalize_tab_name("✳ career-strategy"), "career-strategy");
        assert_eq!(normalize_tab_name("✻ career-strategy"), "career-strategy");
    }
    #[test]
    fn leaves_an_ordinary_title_untouched() {
        assert_eq!(normalize_tab_name("career-strategy"), "career-strategy");
        assert_eq!(normalize_tab_name("OS default"), "OS default");
    }
    #[test]
    fn keeps_punctuation_that_is_part_of_the_name_not_a_status_marker() {
        // No space after the leading run, so it is not a marker.
        assert_eq!(normalize_tab_name("~/Remember This"), "~/Remember This");
        assert_eq!(normalize_tab_name("@scope/pkg — build"), "@scope/pkg — build");
    }
    #[test]
    fn does_not_eat_a_long_symbol_run_or_an_all_symbol_title() {
        assert_eq!(normalize_tab_name(">>>> deploy"), ">>>> deploy");
        assert_eq!(normalize_tab_name("✳"), "✳");
    }

    fn named() -> Vec<(String, String)> {
        [("t1", "dal"), ("t2", "✳ naf-release"), ("t3", "other")].iter().map(|(a, b)| (a.to_string(), b.to_string())).collect()
    }
    fn pairs(v: &[(String, String)]) -> impl Iterator<Item = (&String, &String)> {
        v.iter().map(|(a, b)| (a, b))
    }

    #[test]
    fn tabs_named_finds_case_only_twins() {
        let n = named();
        assert_eq!(tabs_named("DAL", pairs(&n), None), ids(&["t1"]));
    }
    #[test]
    fn tabs_named_sees_through_a_status_glyph() {
        let n = named();
        assert_eq!(tabs_named("naf-release", pairs(&n), None), ids(&["t2"]));
    }
    #[test]
    fn tabs_named_does_not_count_the_tab_being_renamed() {
        let n = named();
        assert_eq!(tabs_named("dal", pairs(&n), Some("t1")), Vec::<String>::new());
    }
    #[test]
    fn warns_only_on_a_clash() {
        let m: HashMap<String, String> = named().into_iter().collect();
        assert_eq!(name_clash_warning("x", &[], &m), None);
        assert!(name_clash_warning("DAL", &ids(&["t1"]), &m).unwrap().contains("[t1]"));
        // A HashMap works directly where order does not matter.
        assert_eq!(tabs_named("dal", &m, None), ids(&["t1"]));
    }
}
