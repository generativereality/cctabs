//! **How full a session's context is, and how much of its account's quota is left.**
//!
//! Claude Code hands its statusline command a JSON on every refresh (code.claude.com/docs/en/statusline):
//! `session_id`, `context_window.used_percentage`, and for a Pro/Max/Team subscriber `rate_limits.five_hour` /
//! `.seven_day`, each `{ used_percentage, resets_at }` (unix seconds), present only after the session's first answer
//! and dropped once its reset passes. Nothing else reports them before the limit is hit. Codex writes the same
//! numbers into its rollout as `token_count` events.
//!
//! Ported from the monorepo's `decisions/src/session_meter.rs` (`Window`, `Reading`, `reading`, `codex_reading`,
//! `account_quota`, `pane_line`). The screen words (`rows`, `banner`, `accounts`) use the monorepo's translations and
//! stay there. `account_of` lives in [`crate::accounts`].

use serde::{Deserialize, Serialize};

pub use crate::accounts::{account_of, DEFAULT_ACCOUNT};

/// The account name for `~/.codex` (signed in with ChatGPT); `~/.codex-<name>` is `codex-<name>`.
pub const CODEX: &str = "codex";

/// One rate-limit window: how much of it is used, and when it resets.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Window {
    /// 0–100.
    pub used_percentage: f64,
    /// Unix seconds.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub resets_at: Option<i64>,
}

/// What one statusline refresh (or one Codex `token_count`) said about a session.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Reading {
    pub session_id: String,
    /// When it was read, unix seconds.
    pub at: i64,
    /// [`DEFAULT_ACCOUNT`] or an account's name ([`account_of`]).
    pub account: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cwd: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub model: Option<String>,
    /// How full its context window is, 0–100.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub context_percentage: Option<f64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub five_hour: Option<Window>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub seven_day: Option<Window>,
}

/// **A statusline refresh as a [`Reading`]**: `input` is what Claude Code passed on stdin, `config_dir` the session's
/// `CLAUDE_CONFIG_DIR`. `None` without a session id.
pub fn reading(
    input: &serde_json::Value,
    config_dir: Option<&str>,
    home: &str,
    now: i64,
) -> Option<Reading> {
    let session_id = input
        .get("session_id")
        .and_then(|s| s.as_str())
        .filter(|s| !s.is_empty())?
        .to_string();
    let window = |k: &str| {
        let w = input.get("rate_limits")?.get(k)?;
        Some(Window {
            used_percentage: w.get("used_percentage")?.as_f64()?,
            resets_at: w.get("resets_at").and_then(|r| r.as_i64()),
        })
    };
    Some(Reading {
        session_id,
        at: now,
        account: account_of(config_dir, home),
        cwd: input
            .get("workspace")
            .and_then(|w| w.get("current_dir"))
            .or_else(|| input.get("cwd"))
            .and_then(|c| c.as_str())
            .map(str::to_string),
        model: input
            .get("model")
            .and_then(|m| m.get("display_name").or_else(|| m.get("id")))
            .and_then(|m| m.as_str())
            .map(str::to_string),
        context_percentage: input
            .get("context_window")
            .and_then(|c| c.get("used_percentage"))
            .and_then(|p| p.as_f64()),
        five_hour: window("five_hour"),
        seven_day: window("seven_day"),
    })
}

/// **A Codex session's [`Reading`], from its rollout**: the newest `token_count` event's `info` (context: the last
/// turn's tokens against `model_context_window`) and `rate_limits` (`primary` is the 5-hour window, `secondary` the
/// weekly one), as Codex 0.164 writes them. A `last_token_usage` without `total_tokens` counts input + output, as
/// cctabs' `scanCodexLines` does. `None` before its first turn.
pub fn codex_reading(rollout: &str, session_id: &str, codex_home: Option<&str>) -> Option<Reading> {
    let (at, payload) = rollout
        .lines()
        .rev()
        .filter(|l| l.contains("\"token_count\""))
        .find_map(|l| {
            let v: serde_json::Value = serde_json::from_str(l).ok()?;
            let p = v.get("payload")?;
            (p.get("type")?.as_str()? == "token_count").then(|| {
                (
                    v.get("timestamp")
                        .and_then(|t| t.as_str())
                        .map(str::to_string),
                    p.clone(),
                )
            })
        })?;
    let info = payload.get("info");
    let context_percentage = info.and_then(|i| {
        let last = i.get("last_token_usage")?;
        let used = last
            .get("total_tokens")
            .and_then(|t| t.as_f64())
            .unwrap_or_else(|| {
                last.get("input_tokens")
                    .and_then(|t| t.as_f64())
                    .unwrap_or(0.0)
                    + last
                        .get("output_tokens")
                        .and_then(|t| t.as_f64())
                        .unwrap_or(0.0)
            });
        let window = i
            .get("model_context_window")?
            .as_f64()
            .filter(|w| *w > 0.0)?;
        Some((used / window * 100.0).clamp(0.0, 100.0))
    });
    let window = |k: &str| {
        let w = payload.get("rate_limits")?.get(k)?;
        Some(Window {
            used_percentage: w.get("used_percent")?.as_f64()?,
            resets_at: w.get("resets_at").and_then(|r| r.as_i64()),
        })
    };
    Some(Reading {
        session_id: session_id.to_string(),
        at: at
            .as_deref()
            .and_then(crate::transcript::parse_iso)
            .unwrap_or(0),
        account: codex_account_of(codex_home),
        cwd: None,
        model: None,
        context_percentage,
        five_hour: window("primary"),
        seven_day: window("secondary"),
    })
}

/// The account a `CODEX_HOME` is: `codex` for none or `.codex`, `codex-<name>` for `.codex-<name>`, else its last part.
pub fn codex_account_of(codex_home: Option<&str>) -> String {
    match codex_home
        .map(|d| d.trim().trim_end_matches(['/', '\\']))
        .filter(|d| !d.is_empty())
    {
        None => CODEX.to_string(),
        Some(d) => {
            let last = d.rsplit(['/', '\\']).next().unwrap_or(d);
            match last.strip_prefix(".codex") {
                Some("") => CODEX.to_string(),
                Some(rest) if rest.starts_with('-') && rest.len() > 1 => format!("codex{rest}"),
                _ => last.to_string(),
            }
        }
    }
}

/// **An account's quota as of the newest of `readings`**: the newest reading of that account that carries either
/// window, with a window whose reset has passed dropped (it is full again, and nobody knows how much has been used
/// since).
pub fn account_quota<'a>(
    readings: impl IntoIterator<Item = &'a Reading>,
    account: &str,
    now: i64,
) -> Option<Reading> {
    let newest = readings
        .into_iter()
        .filter(|r| r.account == account && (r.five_hour.is_some() || r.seven_day.is_some()))
        .max_by_key(|r| r.at)?;
    let live = |w: &Option<Window>| w.clone().filter(|w| w.resets_at.is_none_or(|t| t > now));
    Some(Reading {
        five_hour: live(&newest.five_hour),
        seven_day: live(&newest.seven_day),
        ..newest.clone()
    })
}

/// **A pane's own status line**: `[account] · model · ctx 28% · 5h 40% · 7d 100%`, the account only when it is not
/// the person's own.
pub fn pane_line(r: &Reading) -> String {
    let pct = |p: f64| format!("{:.0}%", p.clamp(0.0, 100.0));
    let mut parts = Vec::new();
    if r.account != DEFAULT_ACCOUNT {
        parts.push(format!("[{}]", r.account));
    }
    if let Some(m) = &r.model {
        parts.push(m.clone());
    }
    if let Some(c) = r.context_percentage {
        parts.push(format!("ctx {}", pct(c)));
    }
    if let Some(w) = &r.five_hour {
        parts.push(format!("5h {}", pct(w.used_percentage)));
    }
    if let Some(w) = &r.seven_day {
        parts.push(format!("7d {}", pct(w.used_percentage)));
    }
    parts.join(" · ")
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The fields Claude Code's statusline documentation lists, as one refresh hands them over.
    fn refresh() -> serde_json::Value {
        serde_json::json!({
            "session_id": "6bfb9369-dc0c-4bb3-a77b-8437e42655bd",
            "cwd": "/Users/a/Revenue Magnet",
            "workspace": {"current_dir": "/Users/a/Revenue Magnet"},
            "model": {"id": "claude-opus-5-5", "display_name": "Opus 5.5"},
            "context_window": {"used_percentage": 28.4},
            "rate_limits": {
                "five_hour": {"used_percentage": 40.2, "resets_at": 1_800_010_000},
                "seven_day": {"used_percentage": 100.0, "resets_at": 1_800_090_000}
            }
        })
    }

    #[test]
    fn a_refresh_is_read_with_its_context_and_both_windows() {
        let r = reading(
            &refresh(),
            Some("/Users/a/.claude-gapminder"),
            "/Users/a",
            1_800_000_000,
        )
        .unwrap();
        assert_eq!(r.account, "gapminder");
        assert_eq!(r.context_percentage, Some(28.4));
        assert_eq!(
            r.five_hour,
            Some(Window {
                used_percentage: 40.2,
                resets_at: Some(1_800_010_000)
            })
        );
        assert_eq!(r.seven_day.as_ref().map(|w| w.used_percentage), Some(100.0));
        assert_eq!(
            pane_line(&r),
            "[gapminder] · Opus 5.5 · ctx 28% · 5h 40% · 7d 100%"
        );
        // Before its first answer a session has no rate_limits: nothing is made up.
        let mut early = refresh();
        early.as_object_mut().unwrap().remove("rate_limits");
        let r = reading(&early, None, "/Users/a", 1).unwrap();
        assert_eq!(
            (r.five_hour, r.seven_day, r.account.as_str()),
            (None, None, DEFAULT_ACCOUNT)
        );
        assert!(
            reading(&serde_json::json!({"model": {}}), None, "/Users/a", 1).is_none(),
            "no session id"
        );
    }

    #[test]
    fn an_accounts_quota_is_its_newest_reading_with_passed_windows_dropped() {
        let r = |at: i64, account: &str, week: f64| Reading {
            session_id: format!("s{at}"),
            at,
            account: account.into(),
            cwd: None,
            model: None,
            context_percentage: None,
            five_hour: Some(Window {
                used_percentage: 10.0,
                resets_at: Some(500),
            }),
            seven_day: Some(Window {
                used_percentage: week,
                resets_at: Some(5_000),
            }),
        };
        let all = [
            r(100, DEFAULT_ACCOUNT, 80.0),
            r(200, DEFAULT_ACCOUNT, 90.0),
            r(300, "gapminder", 5.0),
        ];
        let q = account_quota(&all, DEFAULT_ACCOUNT, 250).unwrap();
        assert_eq!((q.at, q.seven_day.unwrap().used_percentage), (200, 90.0));
        let later = account_quota(&all, DEFAULT_ACCOUNT, 600).unwrap();
        assert_eq!(later.five_hour, None, "the 5-hour window reset at 500");
        assert!(later.seven_day.is_some());
        assert!(account_quota(&all, "dal", 0).is_none());
    }

    #[test]
    fn a_codex_rollout_gives_its_context_and_both_windows() {
        let line = r#"{"timestamp":"2026-11-05T08:01:47.147Z","type":"event_msg","payload":{"type":"token_count","info":{"last_token_usage":{"total_tokens":47500},"model_context_window":475000},"rate_limits":{"primary":{"used_percent":12.0,"window_minutes":300,"resets_at":1793883671},"secondary":{"used_percent":100.0,"window_minutes":10080,"resets_at":1794233638},"rate_limit_reached_type":null}}}"#;
        let r = codex_reading(
            &format!("{{\"type\":\"session_meta\"}}\n{line}\n"),
            "019a",
            None,
        )
        .unwrap();
        assert_eq!(r.account, CODEX);
        assert_eq!(r.at, 1_793_865_707);
        assert_eq!(r.context_percentage, Some(10.0));
        assert_eq!(
            r.five_hour,
            Some(Window {
                used_percentage: 12.0,
                resets_at: Some(1_793_883_671)
            })
        );
        assert_eq!(r.seven_day.unwrap().used_percentage, 100.0);
        assert_eq!(
            codex_reading(line, "x", Some("/Users/a/.codex-work"))
                .unwrap()
                .account,
            "codex-work"
        );
        assert!(codex_reading("{}\n", "x", None).is_none());
        // No total: input + output.
        let no_total = line.replace(
            r#""total_tokens":47500"#,
            r#""input_tokens":40000,"output_tokens":7500"#,
        );
        assert_eq!(
            codex_reading(&no_total, "x", None)
                .unwrap()
                .context_percentage,
            Some(10.0)
        );
    }
}
