//! `/loop` timers across a restart.
//!
//! A `/loop` that paces itself waits on a timer Claude Code holds in memory (its ScheduleWakeup tool). `claude
//! --resume` brings the conversation back and not the timer, so after a restart the loop never ran again and nothing
//! said so: two of four loops were lost that way on 26 Dec 2026. Jobs made with CronCreate do come back.
//!
//! The transcript records each timer with the time it is due. It is read before the restart, and afterwards the
//! session is asked to set the same timer again, since only the session itself can.

use std::fs;

use chrono::{Local, TimeZone};
use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::core::config_dirs::ConfigDirScope;
use crate::core::restore_age::js_date_parse;
use crate::core::session::rfind_line;
use crate::core::transcript::locate_transcript_file;

/// How far back a transcript is read for a timer. Claude Code sets one at most an hour ahead.
const LOOK_BACK_MS: i64 = 3 * 3600 * 1000;
/// The shortest and longest delay ScheduleWakeup takes, in seconds.
const MIN_DELAY_S: i64 = 60;
const MAX_DELAY_S: i64 = 3600;

/// A timer a session is waiting on.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct WaitingLoop {
    /// The tab's name.
    pub name: String,
    pub session_id: String,
    /// When it goes off, in epoch ms.
    pub due_at: i64,
    /// When the session set it, in epoch ms.
    pub set_at: i64,
    /// What the timer sends the session when it goes off.
    pub prompt: String,
}

impl WaitingLoop {
    /// `gm-watcher (12:57)`, in local time.
    pub fn label(&self) -> String {
        format!("{} ({})", self.name, clock(self.due_at))
    }
}

pub fn clock(ms: i64) -> String {
    Local.timestamp_millis_opt(ms).single().map(|t| t.format("%H:%M").to_string()).unwrap_or_default()
}

pub fn labels(loops: &[WaitingLoop]) -> String {
    loops.iter().map(WaitingLoop::label).collect::<Vec<_>>().join(", ")
}

/// The fields every transcript line has, read without building the rest of it.
#[derive(Deserialize)]
struct Line {
    #[serde(rename = "type")]
    kind: Option<String>,
    timestamp: Option<String>,
}

/// The newest timer `file` records, whether or not it is still waiting: `(due_at, set_at, tool_use_id)`.
fn newest_timer(file: &mut fs::File, now: i64) -> Option<(i64, i64, String)> {
    // `Some(None)` ends the search: everything further up is older than any timer still waiting.
    rfind_line(file, b"\"timestamp\"", |line| {
        let head: Line = serde_json::from_str(line).ok()?;
        let at = js_date_parse(head.timestamp.as_deref()?)?;
        if at < now - LOOK_BACK_MS {
            return Some(None);
        }
        if head.kind.as_deref() != Some("user") || !line.contains("\"scheduledFor\"") {
            return None;
        }
        let entry: Value = serde_json::from_str(line).ok()?;
        // A stopped loop records 0.
        let due = entry.get("toolUseResult")?.get("scheduledFor")?.as_f64()? as i64;
        let content = entry.get("message")?.get("content")?.as_array()?;
        let id = content.iter().find_map(|b| b.get("tool_use_id")?.as_str())?;
        Some(Some((due, at, id.to_string())))
    })
    .ok()??
}

/// The timer a transcript says its session is waiting on at `now`.
pub fn waiting_loop_in(path: &str, name: &str, session_id: &str, now: i64) -> Option<WaitingLoop> {
    let mut file = fs::File::open(path).ok()?;
    let (due_at, set_at, call) = newest_timer(&mut file, now)?;
    if due_at <= now {
        return None;
    }
    let prompt = rfind_line(&mut file, call.as_bytes(), |line| {
        let entry: Value = serde_json::from_str(line).ok()?;
        if entry.get("type")?.as_str()? != "assistant" {
            return None;
        }
        let content = entry.get("message")?.get("content")?.as_array()?;
        let block = content.iter().find(|b| b.get("id").and_then(Value::as_str) == Some(call.as_str()))?;
        block.get("input")?.get("prompt")?.as_str().map(str::to_string)
    })
    .ok()??;
    Some(WaitingLoop { name: name.into(), session_id: session_id.into(), due_at, set_at, prompt })
}

/// The timer a session on this computer is waiting on at `now`.
pub fn waiting_loop(name: &str, session_id: &str, now: i64) -> Option<WaitingLoop> {
    let file = locate_transcript_file(session_id, &ConfigDirScope::All).ok().flatten()?.file;
    waiting_loop_in(&file, name, session_id, now)
}

/// What the resumed session is asked. One line, so that nothing in it can submit half of it.
pub fn request(l: &WaitingLoop, now: i64) -> String {
    let left = (l.due_at - now + 999) / 1000;
    let delay = left.clamp(MIN_DELAY_S, MAX_DELAY_S);
    let when = if left > 0 { "due" } else { "due while it was closed, at" };
    format!(
        "Message from cctabs: this session was closed and resumed, which cleared the timer its loop was waiting on \
         ({when} {}). Set the same timer again now and do nothing else this turn: call ScheduleWakeup with delaySeconds {delay} \
         and exactly this prompt (a JSON string): {}. If you have already set it again, leave it as it is.",
        clock(l.due_at),
        Value::String(l.prompt.clone())
    )
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum LoopOutcome {
    /// The session's transcript shows a new timer, due then.
    Set(i64),
    /// The session got the request, and no new timer was seen in time.
    NotSeen,
    NotSent(String),
}

/// How the requests reach the sessions, and how the answer is read back.
pub struct LoopDeps<'a> {
    pub send: &'a dyn Fn(&str, &str) -> Result<(), String>,
    pub waiting: &'a dyn Fn(&WaitingLoop) -> Option<WaitingLoop>,
    pub now: &'a dyn Fn() -> i64,
    pub sleep: &'a dyn Fn(u64),
}

/// Ask each session to set its timer again, then look for the new timers for up to `wait_ms`.
pub fn set_again(loops: &[WaitingLoop], deps: &LoopDeps, wait_ms: i64) -> Vec<LoopOutcome> {
    let mut out: Vec<Option<LoopOutcome>> = loops
        .iter()
        .map(|l| (deps.send)(&l.name, &request(l, (deps.now)())).err().map(LoopOutcome::NotSent))
        .collect();
    let deadline = (deps.now)() + wait_ms;
    loop {
        for (l, o) in loops.iter().zip(out.iter_mut()).filter(|(_, o)| o.is_none()) {
            // A newer one than was saved: set by the request, or by the session on its own.
            *o = (deps.waiting)(l).filter(|n| n.set_at > l.set_at).map(|n| LoopOutcome::Set(n.due_at));
        }
        if out.iter().all(Option::is_some) || (deps.now)() >= deadline {
            return out.into_iter().map(|o| o.unwrap_or(LoopOutcome::NotSeen)).collect();
        }
        (deps.sleep)(2000);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::core::session::pjoin;
    use crate::core::session::test_support::tmp;
    use serde_json::json;
    use std::cell::{Cell, RefCell};

    const NOW: i64 = 1_798_280_000_000;
    const MIN: i64 = 60_000;

    fn iso(ms: i64) -> String {
        chrono::Utc.timestamp_millis_opt(ms).unwrap().format("%Y-%m-%dT%H:%M:%S%.3fZ").to_string()
    }
    /// The two lines Claude Code 2.1.358 writes for one ScheduleWakeup.
    fn timer(id: &str, at: i64, due: i64, prompt: &str) -> Vec<String> {
        let input = if due == 0 { json!({ "stop": true }) } else { json!({ "delaySeconds": 3600, "reason": "hourly", "prompt": prompt }) };
        vec![
            json!({ "type": "assistant", "timestamp": iso(at), "message": { "role": "assistant", "content": [
                { "type": "tool_use", "id": id, "name": "ScheduleWakeup", "input": input }] } }).to_string(),
            json!({ "type": "user", "timestamp": iso(at + 20), "toolUseResult": { "scheduledFor": due, "clampedDelaySeconds": 3600 },
                "message": { "role": "user", "content": [{ "tool_use_id": id, "type": "tool_result", "content": "Next wakeup scheduled" }] } }).to_string(),
        ]
    }
    fn said(at: i64, text: &str) -> Vec<String> {
        vec![json!({ "type": "user", "timestamp": iso(at), "message": { "role": "user", "content": text } }).to_string()]
    }
    fn read(lines: &[Vec<String>]) -> Option<WaitingLoop> {
        let (_g, dir) = tmp("cctabs-loop-");
        let file = pjoin(&dir, "s.jsonl");
        fs::write(&file, lines.concat().join("\n") + "\n").unwrap();
        waiting_loop_in(&file, "gm-watcher", "s1", NOW)
    }

    #[test]
    fn reads_the_newest_timer_with_its_prompt() {
        let l = read(&[
            timer("t1", NOW - 90 * MIN, NOW - 30 * MIN, "/loop old"),
            timer("t2", NOW - 20 * MIN, NOW + 40 * MIN, "/loop /gm-watcher"),
            said(NOW - MIN, "a line that only talks about \"scheduledFor\""),
        ])
        .unwrap();
        assert_eq!((l.due_at, l.set_at, l.prompt.as_str()), (NOW + 40 * MIN, NOW - 20 * MIN + 20, "/loop /gm-watcher"));
    }

    #[test]
    fn a_timer_that_went_off_or_was_stopped_is_not_waiting() {
        assert_eq!(read(&[timer("t1", NOW - 90 * MIN, NOW - 30 * MIN, "/loop x")]), None);
        assert_eq!(read(&[timer("t1", NOW - 20 * MIN, NOW + 40 * MIN, "/loop x"), timer("t2", NOW - 10 * MIN, 0, "")]), None);
        assert_eq!(read(&[said(NOW - MIN, "hello")]), None);
    }

    #[test]
    fn stops_reading_at_what_is_too_old_to_matter() {
        // An impossible timer far up the file is never reached.
        assert_eq!(read(&[timer("t1", NOW - 600 * MIN, NOW + 40 * MIN, "/loop x"), said(NOW - 500 * MIN, "hi"), said(NOW - MIN, "yo")]), None);
    }

    fn waiting(name: &str, due_at: i64) -> WaitingLoop {
        WaitingLoop { name: name.into(), session_id: name.into(), due_at, set_at: NOW - MIN, prompt: "/loop a\n\"b\"".into() }
    }

    #[test]
    fn the_request_is_one_line_with_the_time_that_is_left() {
        let text = request(&waiting("a", NOW + 28 * MIN), NOW);
        assert!(!text.contains('\n') && text.contains("delaySeconds 1680 "), "{text}");
        assert!(text.contains(r#"/loop a\n\"b\""#), "{text}");
        // Overdue: as soon as the tool allows.
        assert!(request(&waiting("a", NOW - 28 * MIN), NOW).contains("delaySeconds 60 "));
    }

    #[test]
    fn says_what_each_session_did_with_the_request() {
        let loops = [waiting("set", NOW + MIN), waiting("silent", NOW + MIN), waiting("shut", NOW + MIN)];
        let clock = Cell::new(NOW);
        let sent = RefCell::new(Vec::new());
        let out = set_again(
            &loops,
            &LoopDeps {
                send: &|name, _| {
                    sent.borrow_mut().push(name.to_string());
                    if name == "shut" { Err("no such tab".into()) } else { Ok(()) }
                },
                // The transcript still holds the old timer until the session sets a new one.
                waiting: &|l| {
                    let fresh = l.name == "set" && clock.get() > NOW + 3000;
                    Some(WaitingLoop { set_at: if fresh { NOW + 1 } else { l.set_at }, due_at: NOW + 2 * MIN, ..l.clone() })
                },
                now: &|| clock.get(),
                sleep: &|ms| clock.set(clock.get() + ms as i64),
            },
            10_000,
        );
        assert_eq!(*sent.borrow(), ["set", "silent", "shut"]);
        assert_eq!(out, [LoopOutcome::Set(NOW + 2 * MIN), LoopOutcome::NotSeen, LoopOutcome::NotSent("no such tab".into())]);
    }
}
