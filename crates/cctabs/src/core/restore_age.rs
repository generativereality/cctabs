//! Port of `src/core/restore-age.ts`: `restore --suspend-older-than <age>`, one run that brings recent sessions back
//! running and older ones back suspended.
//!
//! It exists because the alternative was two runs — a full restore of the recent batch, then a `--suspended` one of
//! the rest — and two runs means two decisions about the bar, which is how a suspended batch once ended up in front
//! of the active one. With the split made per entry, the manifest's order is the bar's order. Pure: the activity
//! lookup is injected.

use std::sync::LazyLock;

use chrono::{DateTime, Local, NaiveDateTime, TimeZone};
use regex::Regex;
use serde_json::Value;

use crate::core::restore_plan::RestoreEntry;

fn unit_ms(u: &str) -> f64 {
    match u {
        "m" => 60_000.0,
        "h" => 3_600_000.0,
        "d" => 86_400_000.0,
        _ => 7.0 * 86_400_000.0, // w
    }
}

static REL: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"(?i)^(\d+)\s*([mhdw])$").unwrap());
static DATE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"^\d{4}-\d{2}-\d{2}([T ]\d{2}:\d{2}(:\d{2})?)?$").unwrap());

/// A local wall-clock time (`2026-10-10T18:00`, `…:30`) in epoch ms, as JS `new Date(s)` reads a string with no zone.
fn local_ms(s: &str) -> Option<i64> {
    let ndt = NaiveDateTime::parse_from_str(s, "%Y-%m-%dT%H:%M:%S")
        .or_else(|_| NaiveDateTime::parse_from_str(s, "%Y-%m-%dT%H:%M"))
        .ok()?;
    let t = Local.from_local_datetime(&ndt);
    t.earliest().or_else(|| t.latest()).map(|d| d.timestamp_millis())
}

/// JS `Date.parse` for the timestamps cctabs reads: RFC 3339 / ISO 8601 with a zone (`2026-10-01T09:00:05.000Z`,
/// `…+02:00`), or a date-time without one, read as local time. `None` where JS gives `NaN`.
pub(crate) fn js_date_parse(s: &str) -> Option<i64> {
    let s = s.trim();
    if let Ok(d) = DateTime::parse_from_rfc3339(s) {
        return Some(d.timestamp_millis());
    }
    // ISO with a zone but no seconds (`2026-10-01T09:00Z`).
    for fmt in ["%Y-%m-%dT%H:%M%#z", "%Y-%m-%dT%H:%M:%S%.f%#z"] {
        if let Ok(d) = DateTime::parse_from_str(&s.replace('Z', "+00:00"), fmt) {
            return Some(d.timestamp_millis());
        }
    }
    // A date alone is UTC midnight in JS.
    if let Ok(d) = chrono::NaiveDate::parse_from_str(s, "%Y-%m-%d") {
        return d.and_hms_opt(0, 0, 0).map(|n| n.and_utc().timestamp_millis());
    }
    if let Ok(ndt) = NaiveDateTime::parse_from_str(s, "%Y-%m-%dT%H:%M:%S%.f") {
        let t = Local.from_local_datetime(&ndt);
        return t.earliest().or_else(|| t.latest()).map(|d| d.timestamp_millis());
    }
    local_ms(s)
}

/// The cutoff, in epoch ms, that an age argument names: a duration before `now` (`90m`, `12h`, `3d`, `2w`), or a
/// date / date-time (`2026-10-10`, `2026-10-10T18:00`), read as local time like everything else a user types.
pub fn parse_age_cutoff(input: &str, now: i64) -> anyhow::Result<i64> {
    let trimmed = input.trim();
    if let Some(rel) = REL.captures(trimmed) {
        let n: f64 = rel[1].parse().unwrap_or(f64::INFINITY);
        return Ok((now as f64 - n * unit_ms(&rel[2].to_lowercase())) as i64);
    }
    if DATE.is_match(trimmed) {
        // Date-only strings parse as UTC midnight; a person means their own midnight.
        let local = if trimmed.len() == 10 { format!("{trimmed}T00:00") } else { trimmed.replacen(' ', "T", 1) };
        if let Some(t) = local_ms(&local) {
            return Ok(t);
        }
    }
    anyhow::bail!("--suspend-older-than: \"{input}\" is neither an age (90m, 12h, 3d, 2w) nor a date (2026-10-10)")
}

/// `Date.now()`.
pub fn now_ms() -> i64 {
    chrono::Utc::now().timestamp_millis()
}

#[derive(Debug, Clone, PartialEq)]
pub struct AgeSplit {
    pub entries: Vec<RestoreEntry>,
    /// Entries newly marked suspended.
    pub suspended: usize,
    /// Entries with a session whose last activity could not be read — left as they were.
    pub unknown: Vec<String>,
}

/// Mark every entry whose session was last active before `cutoff` as suspended.
///
/// An entry already marked suspended stays so, and one without a session id is left alone (a fresh Claude has
/// nothing to suspend). An entry whose activity can't be read is left running and named, rather than guessed at
/// either way.
pub fn suspend_older_than(
    entries: &[RestoreEntry],
    cutoff: i64,
    last_activity: impl Fn(&str) -> Option<i64>,
) -> AgeSplit {
    let mut suspended = 0;
    let mut unknown = Vec::new();
    let out = entries
        .iter()
        .map(|e| {
            let Some(id) = e.session_id.as_deref().filter(|s| !s.is_empty()) else { return e.clone() };
            if e.suspended == Some(true) {
                return e.clone();
            }
            let Some(at) = last_activity(id) else {
                unknown.push(e.name.clone());
                return e.clone();
            };
            if at >= cutoff {
                return e.clone();
            }
            suspended += 1;
            RestoreEntry { suspended: Some(true), ..e.clone() }
        })
        .collect();
    AgeSplit { entries: out, suspended, unknown }
}

/// When a transcript last had a real message: the timestamp of its last `user` or `assistant` entry, in epoch ms.
/// Pure — given the tail of the file.
///
/// Not the file's mtime. A closing Claude appends a metadata trailer (`custom-title`, `agent-name`, `last-prompt`…)
/// on its way out, so closing a fleet stamps every transcript with the time of the close. Measured 2026-10-15: after
/// a fleet close, `--suspend-older-than 3d` by mtime found 0 of 96 sessions idle — and would have started all 96 at
/// once.
pub fn last_message_at(jsonl_tail: &str) -> Option<i64> {
    for line in jsonl_tail.split('\n').rev() {
        if !line.contains("\"timestamp\"") {
            continue;
        }
        // A torn line — the first one of a tail chunk, usually — fails to parse and is skipped.
        let Ok(e) = serde_json::from_str::<Value>(line) else { continue };
        let ty = e.get("type").and_then(Value::as_str);
        let payload = e.get("payload");
        let codex_message = ty == Some("response_item")
            && payload.and_then(|p| p.get("type")).and_then(Value::as_str) == Some("message")
            && matches!(payload.and_then(|p| p.get("role")).and_then(Value::as_str), Some("user") | Some("assistant"));
        if ty == Some("user") || ty == Some("assistant") || codex_message {
            if let Some(ts) = e.get("timestamp").and_then(Value::as_str).filter(|s| !s.is_empty()) {
                if let Some(t) = js_date_parse(ts) {
                    return Some(t);
                }
            }
        }
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn local(y: i32, mo: u32, d: u32, h: u32, mi: u32) -> i64 {
        Local.with_ymd_and_hms(y, mo, d, h, mi, 0).earliest().unwrap().timestamp_millis()
    }
    fn now() -> i64 {
        local(2026, 10, 13, 12, 0)
    }
    const H: i64 = 3_600_000;

    #[test]
    fn reads_durations_back_from_now() {
        let n = now();
        assert_eq!(parse_age_cutoff("90m", n).unwrap(), n - 90 * 60_000);
        assert_eq!(parse_age_cutoff("12h", n).unwrap(), n - 12 * H);
        assert_eq!(parse_age_cutoff("3d", n).unwrap(), n - 72 * H);
        assert_eq!(parse_age_cutoff("2w", n).unwrap(), n - 14 * 24 * H);
    }

    #[test]
    fn reads_a_bare_date_as_local_midnight_not_utc() {
        assert_eq!(parse_age_cutoff("2026-10-10", now()).unwrap(), local(2026, 10, 10, 0, 0));
        assert_eq!(parse_age_cutoff("2026-10-10 18:30", now()).unwrap(), local(2026, 10, 10, 18, 30));
    }

    #[test]
    fn refuses_anything_else_naming_the_accepted_shapes() {
        assert!(parse_age_cutoff("yesterday", now()).unwrap_err().to_string().contains("3d"));
        assert!(parse_age_cutoff("3", now()).is_err());
    }

    fn e(name: &str, session_id: Option<&str>) -> RestoreEntry {
        RestoreEntry {
            name: name.into(),
            dir: Some("/w".into()),
            session_id: session_id.map(String::from),
            ..Default::default()
        }
    }
    fn activity(id: &str) -> Option<i64> {
        match id {
            "recent" => Some(now() - H),
            "old" => Some(now() - 100 * H),
            _ => None,
        }
    }

    #[test]
    fn suspends_what_went_quiet_before_the_cutoff_and_keeps_the_rest_running_in_manifest_order() {
        let r = suspend_older_than(&[e("a", Some("recent")), e("b", Some("old"))], now() - 24 * H, activity);
        let got: Vec<_> = r.entries.iter().map(|x| (x.name.as_str(), x.suspended == Some(true))).collect();
        assert_eq!(got, vec![("a", false), ("b", true)]);
        assert_eq!(r.suspended, 1);
    }

    #[test]
    fn leaves_an_entry_already_marked_suspended_and_one_with_no_session_as_they_are() {
        let s = RestoreEntry { suspended: Some(true), ..e("s", Some("recent")) };
        let r = suspend_older_than(&[s, e("fresh", None)], now() - 24 * H, activity);
        assert_eq!(r.entries[0].suspended, Some(true));
        assert_eq!(r.entries[1].suspended, None);
        assert_eq!(r.suspended, 0);
    }

    #[test]
    fn does_not_guess_when_activity_cannot_be_read() {
        let r = suspend_older_than(&[e("x", Some("missing"))], now() - 24 * H, |_| None);
        assert_eq!(r.entries[0].suspended, None);
        assert_eq!(r.unknown, vec!["x".to_string()]);
    }

    fn j(v: serde_json::Value) -> String {
        v.to_string()
    }

    #[test]
    fn takes_the_last_user_assistant_message_not_the_trailer_a_close_writes_after_it() {
        let tail = [
            j(json!({ "type": "user", "timestamp": "2026-10-01T09:00:00.000Z" })),
            j(json!({ "type": "assistant", "timestamp": "2026-10-01T09:00:05.000Z" })),
            j(json!({ "type": "system", "subtype": "away_summary", "timestamp": "2026-10-15T13:00:00.000Z" })),
            j(json!({ "type": "last-prompt" })),
            j(json!({ "type": "custom-title", "customTitle": "x" })),
            String::new(),
        ]
        .join("\n");
        assert_eq!(last_message_at(&tail), js_date_parse("2026-10-01T09:00:05.000Z"));
        assert_eq!(js_date_parse("2026-10-01T09:00:05.000Z"), Some(1_790_845_205_000));
    }

    #[test]
    fn skips_the_torn_first_line_of_a_tail_chunk() {
        let tail = format!("stamp\":\"2026-10-15T00:00:00Z\"}}\n{}", j(json!({ "type": "user", "timestamp": "2026-10-02T00:00:00.000Z" })));
        assert_eq!(last_message_at(&tail), js_date_parse("2026-10-02T00:00:00.000Z"));
    }

    #[test]
    fn is_none_for_a_transcript_with_no_messages() {
        assert_eq!(last_message_at(&j(json!({ "type": "custom-title", "customTitle": "x" }))), None);
    }

    #[test]
    fn dates_codex_activity_by_message_records_rather_than_close_events() {
        let tail = j(json!({ "type": "response_item", "timestamp": "2026-10-01T12:00:00Z", "payload": { "type": "message", "role": "assistant" } }))
            + "\n"
            + &j(json!({ "type": "event_msg", "timestamp": "2026-10-16T00:00:00Z", "payload": { "type": "shutdown" } }));
        assert_eq!(last_message_at(&tail), js_date_parse("2026-10-01T12:00:00Z"));
    }
}
