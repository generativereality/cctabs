//! Port of `src/commands/sort.ts`: reorder tabs by Claude session activity, or pin a chosen set to the front.

use std::collections::HashMap;

use crate::cli::{Arg, Command, Ctx};
use crate::commands::backends::pad_end;
use crate::core::adapter::{require_adapter, AdapterMethod, TerminalAdapter};
use crate::core::config_dirs::ConfigDirScope;
use crate::core::session::build_title_activity_map;
use crate::log;
use crate::types::AllData;

fn rel_age(ms: f64) -> String {
    let s = (ms / 1000.0).floor() as i64;
    if s < 60 {
        return format!("{s}s ago");
    }
    let m = s / 60;
    if m < 60 {
        return format!("{m}m ago");
    }
    let h = m / 60;
    if h < 48 {
        return format!("{h}h ago");
    }
    format!("{}d ago", h / 24)
}

fn short8(s: &str) -> String {
    s.chars().take(8).collect()
}

#[derive(Debug, Clone, PartialEq)]
pub struct RankedTab {
    pub tid: String,
    pub name: String,
    /// mtime of the newest transcript titled `name`, or 0 when none matched.
    pub mtime: f64,
}

/// Rank tabs by the activity of the Claude session sharing their name.
///
/// Pure and separate from the command so the ordering rules — especially where session-less tabs land — are testable
/// without a terminal.
pub fn rank_tabs_by_activity(
    tab_ids: &[String],
    tab_names: &HashMap<String, String>,
    title_mtimes: &HashMap<String, f64>,
    reverse: bool,
) -> Vec<RankedTab> {
    let mut ranked: Vec<(RankedTab, usize)> = tab_ids
        .iter()
        .enumerate()
        .map(|(orig, tid)| {
            let name = tab_names.get(tid).cloned().unwrap_or_else(|| short8(tid));
            let mtime = title_mtimes.get(&name).copied().unwrap_or(0.0);
            (RankedTab { tid: tid.clone(), name, mtime }, orig)
        })
        .collect();

    ranked.sort_by(|(a, ai), (b, bi)| {
        let (az, bz) = (a.mtime == 0.0, b.mtime == 0.0);
        // Tabs with no matching session sink to the end, keeping original order.
        if az && bz {
            return ai.cmp(bi);
        }
        if az {
            return std::cmp::Ordering::Greater;
        }
        if bz {
            return std::cmp::Ordering::Less;
        }
        let o = if reverse { a.mtime.partial_cmp(&b.mtime) } else { b.mtime.partial_cmp(&a.mtime) };
        o.unwrap_or(std::cmp::Ordering::Equal)
    });

    ranked.into_iter().map(|(r, _)| r).collect()
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum UnresolvedReason {
    NotFound,
    Ambiguous,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Unresolved {
    pub query: String,
    pub reason: UnresolvedReason,
}

/// What a `--first` request resolved to, before anything is applied.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct PinnedPlan {
    /// Tab ids to place at the front, in the order the caller asked for.
    pub order: Vec<String>,
    /// The names those ids came from, parallel to `order`, for reporting.
    pub names: Vec<String>,
    /// Requested names that matched no tab — or matched more than one.
    pub unresolved: Vec<Unresolved>,
}

/// Resolve a `--first a,b,c` request into the tab order to POST.
///
/// Only the pinned ids go in the list, and that is deliberate rather than lazy: the backend's reorder contract is
/// that tabs absent from `order` keep their relative order and sort after the listed ones. So naming three tabs moves
/// exactly those three and disturbs nothing else — which is what pinning means, and why this doesn't need (or want)
/// the activity scan that `sort` otherwise pays ~7.7s of transcript reading for.
///
/// Duplicates in the request are collapsed to their first mention, so `--first a,b,a` is `a,b` rather than an order
/// that contradicts itself.
pub fn plan_pinned_order(queries: &[String], resolve: impl Fn(&str) -> Vec<String>) -> PinnedPlan {
    let mut plan = PinnedPlan::default();
    for query in queries {
        let matches = resolve(query);
        if matches.is_empty() {
            plan.unresolved.push(Unresolved { query: query.clone(), reason: UnresolvedReason::NotFound });
            continue;
        }
        if matches.len() > 1 {
            plan.unresolved.push(Unresolved { query: query.clone(), reason: UnresolvedReason::Ambiguous });
            continue;
        }
        if plan.order.contains(&matches[0]) {
            continue;
        }
        plan.order.push(matches[0].clone());
        plan.names.push(query.clone());
    }
    plan
}

/// Split a `--first` value on commas, dropping empties and surrounding space.
pub fn parse_first_list(raw: &str) -> Vec<String> {
    raw.split(',').map(|s| s.trim()).filter(|s| !s.is_empty()).map(String::from).collect()
}

pub const COMMAND: Command = Command {
    name: "sort",
    description: "Reorder tabs by Claude session activity (most-recent first), or pin a chosen set to the front with --first.",
    args: &[
        Arg::boolean("dry", "Show planned order without applying it").short('n'),
        Arg::boolean("dry-run", "Alias for --dry"),
        Arg::boolean("reverse", "Oldest first instead of newest").short('r'),
        Arg::string("first", "Pin these tabs to the front of the bar, in this order (comma-separated names or id prefixes). Everything else keeps its current relative order, and no activity ranking is done — use this when you want a chosen working set in reach, which is what activity order actively works against."),
    ],
    run,
};

fn reorder(adapter: &dyn TerminalAdapter, order: &[String]) -> anyhow::Result<()> {
    match adapter.reorder_tabs(order) {
        Some(r) => r,
        None => anyhow::bail!("reorderTabs is not supported"),
    }
}

fn run(ctx: &Ctx) -> anyhow::Result<()> {
    let dry_run = ctx.flag("dry") || ctx.flag("dry-run");
    let reverse = ctx.flag("reverse");
    let adapter = require_adapter();

    if !adapter.implements(AdapterMethod::ReorderTabs) {
        log::fail("Tab reordering is not supported by this terminal (Tabby only for now).");
    }

    let data = adapter.get_all_data()?;

    if let Some(first_raw) = ctx.str("first") {
        let failed = pin_to_front(adapter.as_ref(), first_raw, &data, dry_run)?;
        adapter.close_socket();
        if failed {
            std::process::exit(1);
        }
        return Ok(());
    }

    let title_mtimes = build_title_activity_map(&ConfigDirScope::All)?;
    // `process.exitCode = 1`: finish, then exit 1.
    let mut failed = false;
    let now = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|d| d.as_millis() as f64).unwrap_or(0.0);

    for wsp in &data.workspaces {
        let tab_ids: Vec<String> = wsp.workspacedata.tabids.iter().filter(|t| data.tabs_by_id.contains_key(*t)).cloned().collect();
        if tab_ids.is_empty() {
            continue;
        }

        let ranked = rank_tabs_by_activity(&tab_ids, &data.tab_names, &title_mtimes, reverse);

        log::info(format!("{} first:", if reverse { "Oldest" } else { "Newest" }));
        for r in &ranked {
            let age = if r.mtime != 0.0 { rel_age(now - r.mtime) } else { "(no session)".to_string() };
            log::log(format!("  {}  {age}", pad_end(&r.name, 32)));
        }

        // Already-sorted short-circuit: skip the round-trip if nothing moves.
        let desired: Vec<String> = ranked.iter().map(|r| r.tid.clone()).collect();
        if desired == tab_ids {
            log::info("Already in order.");
            continue;
        }

        if dry_run {
            log::info("Dry run — no changes applied.");
            continue;
        }

        match reorder(adapter.as_ref(), &desired) {
            Ok(()) => log::success(format!("Reordered {} tab(s).", desired.len())),
            Err(e) => {
                log::error(format!("Failed to reorder tabs: {e}"));
                failed = true;
            }
        }
    }

    adapter.close_socket();
    if failed {
        std::process::exit(1);
    }
    Ok(())
}

/// Apply a `--first` request: move the named tabs to the front of the bar. Returns whether it failed
/// (`process.exitCode = 1`).
///
/// Refuses as a whole if any name doesn't resolve. Pinning is something a driver does to get a working set in reach,
/// and half a working set in reach — with no indication which half — is worse than an error, because the tabs that
/// failed are exactly the ones that would then be looked for in the wrong place. Same reasoning as restore's
/// true-count reporting: don't claim what wasn't done.
fn pin_to_front(adapter: &dyn TerminalAdapter, first_raw: &str, data: &AllData, dry_run: bool) -> anyhow::Result<bool> {
    let queries = parse_first_list(first_raw);
    if queries.is_empty() {
        log::error("--first needs at least one tab name, e.g. --first auth,payments");
        return Ok(true);
    }

    // resolve_tab can fail; resolve up front so the planner stays pure.
    let mut resolved: HashMap<String, Vec<String>> = HashMap::new();
    for q in &queries {
        if !resolved.contains_key(q) {
            resolved.insert(q.clone(), adapter.resolve_tab(q, &data.tab_order, &data.tab_names, false)?);
        }
    }
    let plan = plan_pinned_order(&queries, |q| resolved.get(q).cloned().unwrap_or_default());

    if !plan.unresolved.is_empty() {
        log::error("Not pinning anything — these did not resolve to exactly one tab:");
        for u in &plan.unresolved {
            let why = match u.reason {
                UnresolvedReason::Ambiguous => "matches several tabs; use a longer name or an id prefix",
                UnresolvedReason::NotFound => "no such tab",
            };
            log::log(format!("  {} — {why}", u.query));
        }
        return Ok(true);
    }

    log::info(format!("Pinning {} tab(s) to the front:", plan.order.len()));
    for (i, name) in plan.names.iter().enumerate() {
        log::log(format!("  {}. {name}  [{}]", i + 1, short8(&plan.order[i])));
    }
    log::log("  … every other tab keeps its current relative order, after these.");

    if dry_run {
        log::info("Dry run — no changes applied.");
        return Ok(false);
    }

    match reorder(adapter, &plan.order) {
        Ok(()) => {
            log::success(format!("Pinned {} tab(s) to the front.", plan.order.len()));
            Ok(false)
        }
        Err(e) => {
            log::error(format!("Failed to reorder tabs: {e}"));
            Ok(true)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn names(m: &[(&str, &str)]) -> HashMap<String, String> {
        m.iter().map(|(k, v)| (k.to_string(), v.to_string())).collect()
    }
    fn times(m: &[(&str, f64)]) -> HashMap<String, f64> {
        m.iter().map(|(k, v)| (k.to_string(), *v)).collect()
    }
    fn ids(v: &[&str]) -> Vec<String> {
        v.iter().map(|s| s.to_string()).collect()
    }
    fn names_of(r: &[RankedTab]) -> Vec<&str> {
        r.iter().map(|t| t.name.as_str()).collect()
    }

    // rankTabsByActivity

    #[test]
    fn orders_by_session_activity_newest_first() {
        let ranked = rank_tabs_by_activity(
            &ids(&["t1", "t2", "t3"]),
            &names(&[("t1", "old"), ("t2", "newest"), ("t3", "middle")]),
            &times(&[("old", 100.0), ("newest", 300.0), ("middle", 200.0)]),
            false,
        );
        assert_eq!(names_of(&ranked), vec!["newest", "middle", "old"]);
    }

    #[test]
    fn reverse_puts_the_oldest_first() {
        let ranked = rank_tabs_by_activity(
            &ids(&["t1", "t2"]),
            &names(&[("t1", "newer"), ("t2", "older")]),
            &times(&[("newer", 300.0), ("older", 100.0)]),
            true,
        );
        assert_eq!(names_of(&ranked), vec!["older", "newer"]);
    }

    #[test]
    fn session_less_tabs_sink_to_the_end_in_their_original_order() {
        let ranked = rank_tabs_by_activity(
            &ids(&["plain-a", "has-session", "plain-b"]),
            &names(&[("plain-a", "shell"), ("has-session", "claude"), ("plain-b", "editor")]),
            &times(&[("claude", 500.0)]),
            false,
        );
        assert_eq!(ranked.iter().map(|r| r.tid.as_str()).collect::<Vec<_>>(), vec!["has-session", "plain-a", "plain-b"]);
    }

    #[test]
    fn a_tab_with_no_name_at_all_falls_back_to_its_short_id() {
        let ranked = rank_tabs_by_activity(&ids(&["abcdef1234"]), &HashMap::new(), &HashMap::new(), false);
        assert_eq!(ranked[0].name, "abcdef12");
        assert_eq!(ranked[0].mtime, 0.0);
    }

    // The names reaching this function are already normalized by the adapter, so a tab whose title carried Claude's
    // `✳` marker still scores. Guards the regression where such a tab sorted as "(no session)" while being the single
    // most recently active one on the bar.
    #[test]
    fn scores_a_tab_whose_glyph_prefixed_title_was_normalized_upstream() {
        let ranked = rank_tabs_by_activity(
            &ids(&["busy", "idle"]),
            &names(&[("busy", "career-strategy"), ("idle", "other")]),
            &times(&[("career-strategy", 900.0), ("other", 100.0)]),
            false,
        );
        assert_eq!(names_of(&ranked), vec!["career-strategy", "other"]);
    }

    // parseFirstList

    #[test]
    fn splits_on_commas_and_tolerates_spacing() {
        assert_eq!(parse_first_list("auth, payments ,billing"), ids(&["auth", "payments", "billing"]));
    }

    #[test]
    fn drops_empty_entries_from_stray_commas() {
        assert_eq!(parse_first_list("auth,,payments,"), ids(&["auth", "payments"]));
        assert_eq!(parse_first_list(""), Vec::<String>::new());
    }

    // planPinnedOrder

    /// The tab ids each name resolves to, standing in for adapter.resolve_tab.
    fn resolver(m: &[(&str, &[&str])]) -> impl Fn(&str) -> Vec<String> {
        let map: HashMap<String, Vec<String>> = m.iter().map(|(k, v)| (k.to_string(), ids(v))).collect();
        move |q| map.get(q).cloned().unwrap_or_default()
    }

    #[test]
    fn keeps_the_requested_order_not_the_bar_order() {
        let plan = plan_pinned_order(&ids(&["payments", "auth"]), resolver(&[("auth", &["t-auth"]), ("payments", &["t-pay"])]));
        assert_eq!(plan.order, ids(&["t-pay", "t-auth"]));
        assert_eq!(plan.names, ids(&["payments", "auth"]));
        assert_eq!(plan.unresolved, vec![]);
    }

    #[test]
    fn reports_a_name_that_matches_nothing() {
        let plan = plan_pinned_order(&ids(&["auth", "ghost"]), resolver(&[("auth", &["t-auth"])]));
        assert_eq!(plan.unresolved, vec![Unresolved { query: "ghost".into(), reason: UnresolvedReason::NotFound }]);
    }

    #[test]
    fn reports_an_ambiguous_name_rather_than_picking_one() {
        let plan = plan_pinned_order(&ids(&["gap"]), resolver(&[("gap", &["t-1", "t-2"])]));
        assert_eq!(plan.unresolved, vec![Unresolved { query: "gap".into(), reason: UnresolvedReason::Ambiguous }]);
        assert_eq!(plan.order, Vec::<String>::new());
    }

    // --first a,b,a can't mean both "a is first" and "a is third".
    #[test]
    fn collapses_a_repeated_name_to_its_first_mention() {
        let plan =
            plan_pinned_order(&ids(&["auth", "payments", "auth"]), resolver(&[("auth", &["t-auth"]), ("payments", &["t-pay"])]));
        assert_eq!(plan.order, ids(&["t-auth", "t-pay"]));
    }

    // Two names resolving to the same tab is the same contradiction, arriving via a name and an id prefix instead of
    // a repeat.
    #[test]
    fn collapses_two_names_that_resolve_to_the_same_tab() {
        let plan = plan_pinned_order(&ids(&["auth", "aabbccdd"]), resolver(&[("auth", &["t-auth"]), ("aabbccdd", &["t-auth"])]));
        assert_eq!(plan.order, ids(&["t-auth"]));
        assert_eq!(plan.names, ids(&["auth"]));
    }

    #[test]
    fn an_empty_request_pins_nothing() {
        assert_eq!(plan_pinned_order(&[], resolver(&[])), PinnedPlan::default());
    }

    #[test]
    fn rel_age_steps() {
        assert_eq!(rel_age(59_999.0), "59s ago");
        assert_eq!(rel_age(60_000.0), "1m ago");
        assert_eq!(rel_age(47.0 * 3_600_000.0), "47h ago");
        assert_eq!(rel_age(48.0 * 3_600_000.0), "2d ago");
    }
}
