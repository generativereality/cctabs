//! Port of `src/core/plugin-request.ts`: sync requests to the Tabby plugin, and what a failed one means. The policy
//! here is pure; `tabby.rs` runs curl.
//!
//! The rule this file exists for: **a request that failed is not an empty answer.** `blocksList` used to turn any
//! curl failure into `[]`, so on an overloaded machine (load ~360–575, where `/api/tabs` took 3.5–6s against a 5s cap,
//! 2026-10-15) a timed-out read was "no tabs open". `manifest` then wrote a manifest of 0 entries and printed ✔;
//! `close <id>` said no such tab; and `waitForTabExit` — which treats "not in the list" as "closed" — would have
//! reported a live tab gone, which is what `profile-copy` waits on before moving a transcript.

use std::fmt;

/// Seconds one plugin request may take: `CCTABS_TABBY_TIMEOUT`, default 30.
pub fn plugin_timeout_sec() -> f64 {
    plugin_timeout_sec_from(std::env::var("CCTABS_TABBY_TIMEOUT").ok().as_deref())
}

/// [`plugin_timeout_sec`] for a given value of `CCTABS_TABBY_TIMEOUT`.
pub fn plugin_timeout_sec_from(v: Option<&str>) -> f64 {
    // JS `Number(x)`: blank is 0, which is refused below.
    match v.map(str::trim).filter(|s| !s.is_empty()).map(|s| s.parse::<f64>()) {
        Some(Ok(n)) if n.is_finite() && n > 0.0 => n,
        _ => 30.0,
    }
}

/// curl exit codes worth one retry: 28 = timed out, 7 = couldn't connect, 52/56 = connection dropped.
pub fn is_transient_curl_exit(code: Option<i32>) -> bool {
    matches!(code, Some(28) | Some(7) | Some(52) | Some(56))
}

/// A plugin request that failed. `to_string()` is the message cctabs prints.
#[derive(Debug, Clone, PartialEq)]
pub struct TabbyPluginRequestError {
    pub what: String,
    pub reason: String,
    pub timed_out: bool,
}

impl TabbyPluginRequestError {
    pub fn new(what: impl Into<String>, reason: impl Into<String>, timed_out: bool) -> Self {
        TabbyPluginRequestError { what: what.into(), reason: reason.into(), timed_out }
    }
}

/// JS number formatting for a timeout: `30`, `1.5`.
fn js_num(n: f64) -> String {
    if n.fract() == 0.0 && n.abs() < 1e15 {
        format!("{}", n as i64)
    } else {
        format!("{n}")
    }
}

impl fmt::Display for TabbyPluginRequestError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        if self.timed_out {
            write!(
                f,
                "{}: the Tabby plugin did not answer within {}s (tried twice). \
                 Tabby is probably overloaded — check `uptime` and its CPU. cctabs stopped rather than read a timeout as \"nothing there\". \
                 Raise the limit with CCTABS_TABBY_TIMEOUT=<seconds>.",
                self.what,
                js_num(plugin_timeout_sec())
            )
        } else {
            write!(f, "{}: {}", self.what, self.reason)
        }
    }
}

impl std::error::Error for TabbyPluginRequestError {}

/// curl's `-w '\n%{http_code}'` output, split.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CurlOutput {
    pub status: u16,
    pub body: String,
}

/// Split curl's `-w '\n%{http_code}'` output into the body and the status. `None` when the trailer is missing (curl
/// died before writing it).
pub fn split_curl_output(stdout: &str) -> Option<CurlOutput> {
    let nl = stdout.rfind('\n')?;
    let status: u16 = stdout[nl + 1..].trim().parse().ok()?;
    if status == 0 {
        return None;
    }
    Some(CurlOutput { status, body: stdout[..nl].to_string() })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn timeout_defaults_to_30s() {
        // /api/tabs took 6s on a loaded machine, against the old 5s cap.
        assert_eq!(plugin_timeout_sec_from(None), 30.0);
    }
    #[test]
    fn timeout_takes_the_env_and_ignores_nonsense() {
        assert_eq!(plugin_timeout_sec_from(Some("90")), 90.0);
        assert_eq!(plugin_timeout_sec_from(Some("0")), 30.0);
        assert_eq!(plugin_timeout_sec_from(Some("soon")), 30.0);
    }

    #[test]
    fn retries_timeouts_and_dropped_connections_not_http_or_usage_errors() {
        assert!(is_transient_curl_exit(Some(28)));
        assert!(is_transient_curl_exit(Some(7)));
        assert!(!is_transient_curl_exit(Some(22)));
        assert!(!is_transient_curl_exit(Some(2)));
        assert!(!is_transient_curl_exit(None));
    }

    #[test]
    fn separates_the_body_from_the_status_trailer() {
        assert_eq!(split_curl_output("{\"tabs\":[]}\n200"), Some(CurlOutput { status: 200, body: "{\"tabs\":[]}".into() }));
        assert_eq!(
            split_curl_output("{\"error\":\"no matching tab\"}\n404"),
            Some(CurlOutput { status: 404, body: "{\"error\":\"no matching tab\"}".into() })
        );
    }
    #[test]
    fn keeps_newlines_inside_the_body() {
        assert_eq!(split_curl_output("a\nb\n200"), Some(CurlOutput { status: 200, body: "a\nb".into() }));
    }
    #[test]
    fn is_none_when_there_is_no_trailer() {
        assert_eq!(split_curl_output(""), None);
        assert_eq!(split_curl_output("{\"tabs\":["), None);
        assert_eq!(split_curl_output("x\n000"), None);
    }

    #[test]
    fn says_a_timeout_is_the_plugin_being_slow_not_absent() {
        let e = TabbyPluginRequestError::new("Reading the tab list", "curl exit 28", true).to_string();
        assert!(e.contains("did not answer within"));
        assert!(e.contains("CCTABS_TABBY_TIMEOUT"));
        assert!(!e.contains("install"));
    }
}
