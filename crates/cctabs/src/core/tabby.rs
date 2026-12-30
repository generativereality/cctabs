//! Port of `src/core/tabby.ts`: the cctabs adapter for Tabby Terminal. Talks to the tabby-cctabs plugin's HTTP API
//! (default 127.0.0.1:3300).
//!
//! Two transports, as in the TS: the sync calls go through `curl` (with the control token on its stdin, see
//! control_token.rs, and a retry on a transient failure), the calls the TS made with `fetch` go through `ureq`, one
//! connection per request.
//!
//! Tab identity: cctabs (running inside a Tabby tab) walks its own pid → ppid chain via `ps`, POSTs the pid list to
//! /api/tabs/identify, and caches the resulting plugin UUID.
//!
//! In Tabby's data model there are no "workspaces" or "blocks"; we project a single synthetic workspace and a 1:1
//! tab↔block mapping so the rest of cctabs sees the shape the commands layer expects.

use std::collections::{HashMap, HashSet};
use std::fmt;
use std::sync::Mutex;
use std::time::{Duration, Instant};

use anyhow::{anyhow, bail, Result};
use serde_json::{json, Value};

use crate::core::adapter::{AdapterMethod, NewBlock, OpenTabOpts, TerminalAdapter, WorkspaceMatch};
use crate::core::control_token::{auth_headers, control_token_path, curl_auth, read_control_token};
use crate::core::input_draft::{read_input_draft, DraftState, ScreenRow};
use crate::core::plugin_request::{is_transient_curl_exit, plugin_timeout_sec, split_curl_output, CurlOutput, TabbyPluginRequestError};
use crate::core::session_status::classify_terminal_buffer;
use crate::core::tab_match::{match_tabs_by_name, normalize_tab_name};
use crate::core::claude_procs::run_ps;
use crate::core::terminal::{js_truthy, run_captured, ASK_URL};
use crate::types::{AllData, Block, SessionStatus, Workspace, WorkspaceData};

/// JS number formatting: `30`, `1.5`, `NaN`.
pub(crate) fn js_num(n: f64) -> String {
    if n.is_nan() {
        "NaN".into()
    } else if n.fract() == 0.0 && n.abs() < 1e15 {
        format!("{}", n as i64)
    } else {
        format!("{n}")
    }
}

/// `CCTABS_TABBY_HOST`, default `127.0.0.1`.
pub fn tabby_host() -> String {
    std::env::var("CCTABS_TABBY_HOST").unwrap_or_else(|_| "127.0.0.1".into())
}

/// `Number(CCTABS_TABBY_PORT ?? '3300')`, as the TS printed it (`3300`; `NaN` for a non-number).
pub fn tabby_port() -> String {
    let raw = std::env::var("CCTABS_TABBY_PORT").unwrap_or_else(|_| "3300".into());
    let t = raw.trim();
    if t.is_empty() {
        return "0".into();
    }
    js_num(t.parse::<f64>().unwrap_or(f64::NAN))
}

/// The cctabs Tabby plugin's HTTP API is unreachable.
///
/// Failing loud here matters: if we silently returned empty data the caller would conclude "no tabs" and act on it.
/// The message carries the install hint.
#[derive(Debug, Clone, PartialEq)]
pub struct TabbyPluginUnreachableError {
    pub host: String,
    pub port: String,
    pub underlying: Option<String>,
}

impl fmt::Display for TabbyPluginUnreachableError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let lines = [
            format!("cctabs Tabby plugin not reachable at http://{}:{}.", self.host, self.port),
            self.underlying.as_ref().map(|u| format!("  reason: {u}")).unwrap_or_default(),
            String::new(),
            "Tabby needs the small cctabs plugin. Install it from inside a Tabby tab; it saves your tabs, restarts Tabby and brings them back:".into(),
            "  cctabs install-tabby-plugin".into(),
            String::new(),
            "Or do it by hand:".into(),
            "  Tabby -> Settings -> Plugins, search \"cctabs\", install, then quit Tabby and reopen it.".into(),
            String::new(),
            "Check with: cctabs doctor".into(),
            format!("Stuck? Ask at {ASK_URL}"),
        ];
        // `.filter(Boolean)`: every empty line goes, the blank separators included.
        let kept: Vec<&str> = lines.iter().map(|s| s.as_str()).filter(|s| !s.is_empty()).collect();
        write!(f, "{}", kept.join("\n"))
    }
}

impl std::error::Error for TabbyPluginUnreachableError {}

/// Why the plugin refuses us, and the fix.
fn token_refused_message() -> String {
    [
        format!(
            "The cctabs Tabby plugin requires a control token, and there is none readable at {}.",
            control_token_path().display()
        ),
        "The plugin writes a fresh one each time Tabby starts. Restart Tabby; if this persists,".into(),
        "check that this command runs as the same OS user as Tabby (`cctabs doctor`).".into(),
    ]
    .join("\n")
}

/// The first `n` characters (JS `slice(0, n)` on ASCII ids).
fn short(s: &str, n: usize) -> String {
    s.chars().take(n).collect()
}

/// JS `String(x)` for a JSON value.
fn js_string(v: &Value) -> String {
    match v {
        Value::String(s) => s.clone(),
        Value::Null => "null".into(),
        other => other.to_string(),
    }
}

#[derive(Default)]
struct TabbyState {
    cached_self_uuid: Option<String>,
    cached_capabilities: Option<Vec<String>>,
    health_checked: bool,
}

pub struct TabbyAdapter {
    host: String,
    port: String,
    state: Mutex<TabbyState>,
}

impl Default for TabbyAdapter {
    fn default() -> Self {
        Self::new()
    }
}

impl TabbyAdapter {
    pub fn new() -> TabbyAdapter {
        TabbyAdapter::with_endpoint(tabby_host(), tabby_port())
    }

    /// An adapter for the plugin at `host:port`.
    pub fn with_endpoint(host: impl Into<String>, port: impl Into<String>) -> TabbyAdapter {
        TabbyAdapter { host: host.into(), port: port.into(), state: Mutex::new(TabbyState::default()) }
    }

    fn st(&self) -> std::sync::MutexGuard<'_, TabbyState> {
        self.state.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// One-shot health check. Fails with [`TabbyPluginUnreachableError`] on the first call if /api/health is
    /// unreachable. Subsequent calls are no-ops — once we've confirmed the plugin is up, we trust it for this process.
    fn ensure_healthy(&self) -> Result<()> {
        if self.st().health_checked {
            return Ok(());
        }
        let r = match self.request("GET", "/api/health", "Checking the Tabby plugin", None, None, true) {
            Ok(r) => r,
            Err(err) => {
                // Busy is not absent: a plugin that's slow to answer must not get "install the plugin" advice.
                if err.downcast_ref::<TabbyPluginRequestError>().map(|e| e.timed_out).unwrap_or(false) {
                    return Err(err);
                }
                return Err(TabbyPluginUnreachableError { host: self.host.clone(), port: self.port.clone(), underlying: Some(err.to_string()) }.into());
            }
        };
        if r.status != 200 || r.body.is_empty() {
            return Err(TabbyPluginUnreachableError {
                host: self.host.clone(),
                port: self.port.clone(),
                underlying: Some(format!("/api/health answered HTTP {}", r.status)),
            }
            .into());
        }
        // A plugin that wants a token answers every other call with 401. Find out now, before any command has started
        // acting on the fleet, while the failure can still be explained.
        // An unparseable health reply is an old plugin; it wants no token.
        let capabilities: Vec<String> = serde_json::from_str::<Value>(&r.body)
            .ok()
            .and_then(|v| v.get("capabilities").and_then(|c| c.as_array()).map(|a| a.iter().map(js_string).collect()))
            .unwrap_or_default();
        if capabilities.iter().any(|c| c == "control-token") && read_control_token().is_none() {
            bail!(token_refused_message());
        }
        self.st().health_checked = true;
        Ok(())
    }

    /// One sync request through curl, retried once if it timed out or the connection failed. Returns any HTTP answer,
    /// 404s included — those are answers. Fails only when there is no answer at all, because a request that failed is
    /// not an empty result (see plugin_request.rs).
    fn request(&self, method: &str, path: &str, what: &str, body: Option<&Value>, timeout_sec: Option<f64>, retry: bool) -> Result<CurlOutput> {
        let timeout = js_num(timeout_sec.unwrap_or_else(plugin_timeout_sec));
        let mut args: Vec<String> = vec!["-sS".into(), "-X".into(), method.into(), "--max-time".into(), timeout, "-w".into(), "\n%{http_code}".into()];
        if let Some(b) = body {
            args.extend(["-H".into(), "content-type: application/json".into(), "--data".into(), b.to_string()]);
        }
        args.push(self.url(path));
        let attempts = if retry { 2 } else { 1 };
        let mut last: (Option<i32>, String) = (None, String::new());
        for _ in 0..attempts {
            // Read per attempt: the plugin mints a new token each time Tabby starts.
            let auth = curl_auth();
            let all: Vec<&str> = auth.args.iter().chain(args.iter()).map(|s| s.as_str()).collect();
            let r = run_captured("curl", &all, auth.input.as_deref(), None);
            let parsed = if r.status == Some(0) { split_curl_output(&r.stdout) } else { None };
            if let Some(p) = parsed {
                if p.status == 401 {
                    bail!(token_refused_message());
                }
                return Ok(p);
            }
            last = (r.status, r.stderr.trim().to_string());
            if !is_transient_curl_exit(r.status) {
                break;
            }
        }
        let reason = if last.1.is_empty() {
            format!("curl exit {}", last.0.map(|c| c.to_string()).unwrap_or_else(|| "null".into()))
        } else {
            last.1
        };
        Err(TabbyPluginRequestError::new(what, reason, last.0 == Some(28)).into())
    }

    // ---- HTTP helpers ----

    fn url(&self, path: &str) -> String {
        format!("http://{}:{}{}", self.host, self.port, path)
    }

    /// The TS `fetch` path: one connection per request. Node's fetch keeps the socket alive, and a request on a socket
    /// that sat idle stalls: measured against the real plugin (Node 26), ~50ms fresh but exactly +2000ms on a reused
    /// socket after 1s idle, every time — and anything that polls with a sleep between calls (a wake, a restore's
    /// verification, the draft guard) hits exactly that. With `connection: close` the same requests take ~3ms.
    ///
    /// 404 is `Null`; 401 is the token message; any other failure status is an error.
    fn http(&self, method: &str, path: &str, body: Option<&Value>) -> Result<Value> {
        let mut req = ureq::AgentBuilder::new().build().request(method, &self.url(path)).set("connection", "close");
        for (k, v) in auth_headers() {
            req = req.set(&k, &v);
        }
        let res = match body {
            Some(b) => req.set("content-type", "application/json").send_string(&b.to_string()),
            None => req.call(),
        };
        let res = match res {
            Ok(r) => r,
            Err(ureq::Error::Status(401, _)) => bail!(token_refused_message()),
            Err(ureq::Error::Status(404, _)) => return Ok(Value::Null),
            Err(ureq::Error::Status(code, _)) => bail!("Tabby plugin {method} {path} failed: {code}"),
            Err(e) => return Err(anyhow!("fetch failed: {e}")),
        };
        let text = res.into_string()?;
        Ok(serde_json::from_str(&text)?)
    }

    /// The tab list with titles, for names. `None` on any failure.
    fn fetch_tab_titles(&self) -> Option<Value> {
        let mut req = ureq::AgentBuilder::new().build().get(&self.url("/api/tabs")).set("connection", "close");
        for (k, v) in auth_headers() {
            req = req.set(&k, &v);
        }
        let res = req.call().ok()?;
        serde_json::from_str(&res.into_string().ok()?).ok()
    }

    fn screen(&self, block_id: &str) -> Result<Value> {
        self.http("GET", &format!("/api/tabs/{block_id}/screen"), None)
    }

    fn has_cap(&self, cap: &str) -> bool {
        self.backend_capabilities().unwrap_or_default().iter().any(|c| c == cap)
    }

    // ---- Tabby-specific: identify the tab cctabs is currently running in ----

    /// Walk the process tree from our own pid upwards collecting pids, then ask the plugin which tab owns any of them.
    /// Result is cached for the lifetime of this adapter.
    pub fn identify_self(&self) -> Result<Option<String>> {
        if let Some(c) = self.st().cached_self_uuid.clone() {
            return Ok(Some(c).filter(|s| !s.is_empty()));
        }

        let pids = walk_ancestor_pids(std::process::id(), 32);
        // A 404 is the plugin saying "none of these pids is a tab": we're not in Tabby. A request that FAILED says
        // nothing, and must not be read as that — restore uses this to keep its hands off the tab it is running in.
        let out = self.request("POST", "/api/tabs/identify", "Finding which tab cctabs is running in", Some(&json!({ "pids": pids })), None, true)?;
        if out.status != 200 || out.body.is_empty() {
            self.st().cached_self_uuid = Some(String::new());
            return Ok(None);
        }
        let uuid = serde_json::from_str::<Value>(&out.body)
            .ok()
            .map(|v| v.get("uuid").and_then(|u| u.as_str()).unwrap_or("").to_string());
        let uuid = uuid.unwrap_or_default();
        self.st().cached_self_uuid = Some(uuid.clone());
        Ok(Some(uuid).filter(|s| !s.is_empty()))
    }
}

impl TerminalAdapter for TabbyAdapter {
    fn implements(&self, m: AdapterMethod) -> bool {
        matches!(
            m,
            AdapterMethod::OpenTabDirect
                | AdapterMethod::ReorderTabs
                | AdapterMethod::SetTabColor
                | AdapterMethod::BackendCapabilities
                | AdapterMethod::InputDraft
                | AdapterMethod::ScreenText
        )
    }

    fn close_socket(&self) {
        // No persistent connection — every request is one-shot. No-op.
    }

    fn blocks_list(&self) -> Result<Vec<Block>> {
        self.ensure_healthy()?;
        let out = self.request("GET", "/api/tabs", "Reading the tab list", None, None, true)?;
        if out.status != 200 {
            return Err(TabbyPluginRequestError::new("Reading the tab list", format!("HTTP {}", out.status), false).into());
        }
        let parsed: Value = serde_json::from_str(&out.body)
            .map_err(|_| TabbyPluginRequestError::new("Reading the tab list", "the plugin answered with something that is not JSON", false))?;
        let Some(tabs) = parsed.get("tabs").and_then(|t| t.as_array()) else {
            return Err(TabbyPluginRequestError::new("Reading the tab list", "the answer has no `tabs` list", false).into());
        };
        Ok(tabs.iter().filter(|t| t.get("type").and_then(|v| v.as_str()) == Some("terminal")).map(block_from_tab).collect())
    }

    fn scrollback(&self, block_id: &str, last_n: usize) -> String {
        // '' on failure is deliberate here, and safe: an empty capture already means "unreadable" everywhere
        // (liveness comes from the pid, never from scrollback). Shorter than the default and not retried, because a
        // fleet command reads this once per tab.
        let Ok(out) = self.request(
            "GET",
            &format!("/api/tabs/{block_id}/buffer?lines={last_n}"),
            "Reading a tab",
            None,
            Some(plugin_timeout_sec().min(10.0)),
            false,
        ) else {
            return String::new();
        };
        if out.status != 200 || out.body.is_empty() {
            return String::new();
        }
        match serde_json::from_str::<Value>(&out.body).ok().and_then(|v| v.get("lines").and_then(|l| l.as_array()).cloned()) {
            Some(lines) => lines.iter().map(|l| if l.is_null() { String::new() } else { js_string(l) }).collect::<Vec<_>>().join("\n"),
            None => String::new(),
        }
    }

    fn confirm_scrollback_empty(&self, block_id: &str, attempts: u32, interval_ms: u64) -> bool {
        for i in 0..attempts {
            let sb = self.scrollback(block_id, 10);
            if !sb.trim().is_empty() {
                return false;
            }
            if i + 1 < attempts {
                std::thread::sleep(Duration::from_millis(interval_ms));
            }
        }
        true
    }

    fn detect_session_status(&self, block_id: &str) -> Result<SessionStatus> {
        // 200 rows: Claude Code renders blank padding below its prompt, so a short read is mostly empty space. The
        // rules themselves live in session_status.rs — pure, shared, and testable without a terminal.
        Ok(classify_terminal_buffer(&self.scrollback(block_id, 200)))
    }

    fn delete_block(&self, block_id: &str) -> Result<()> {
        let what = format!("Closing tab {}", short(block_id, 8));
        let r = self.request("POST", &format!("/api/tabs/{block_id}/close"), &what, None, None, true)?;
        // 404 is "already gone", which is what closing wanted.
        if r.status != 200 && r.status != 404 {
            return Err(TabbyPluginRequestError::new(what, format!("HTTP {}", r.status), false).into());
        }
        Ok(())
    }

    fn new_tab(&self, _focus_window_id: Option<&str>) -> Result<bool> {
        // Tabby has no window-level focus concept exposed by the plugin yet.
        let r = self.http("POST", "/api/tabs/new", Some(&json!({})))?;
        Ok(js_truthy(&r))
    }

    fn wait_for_new_block(&self, before_ids: &HashSet<String>, timeout_ms: u64) -> Result<Option<NewBlock>> {
        let deadline = Instant::now() + Duration::from_millis(timeout_ms);
        while Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(250));
            for b in self.blocks_list()? {
                if !before_ids.contains(&b.blockid) {
                    return Ok(Some(NewBlock { block_id: b.blockid, tab_id: b.tabid }));
                }
            }
        }
        Ok(None)
    }

    fn rename_tab(&self, tab_id: &str, name: &str) -> Result<()> {
        self.http("PUT", &format!("/api/tabs/{tab_id}/title"), Some(&json!({ "title": name })))?;
        Ok(())
    }

    /// Fast path: the plugin's POST /api/tabs/new accepts {cwd, title, command, args} and returns the new tab's uuid
    /// synchronously. This collapses the whole newTab → waitForNewBlock → renameTab → wait-for-shell-prompt →
    /// sendInput sequence into a single round-trip, and (because the uuid is returned, not discovered by diffing)
    /// lets the caller open many tabs at once.
    fn open_tab_direct(&self, opts: &OpenTabOpts) -> Option<Result<NewBlock>> {
        Some((|| {
            self.ensure_healthy()?;
            // Who to put back in front, read BEFORE the create makes the new tab active.
            let caller = if opts.background { self.current_tab_id()? } else { String::new() };
            let mut body = json!({
                "cwd": opts.cwd,
                "title": opts.title,
                "command": opts.command,
                "args": opts.args,
                "afterActive": opts.after_active,
            });
            // Omitted entirely when no colour was asked for, so an older plugin sees exactly the body it saw before.
            if let Some(color) = &opts.color {
                body["color"] = json!(color);
            }
            let r = self.http("POST", "/api/tabs/new", Some(&body))?;
            let uuid = r.get("uuid").and_then(|u| u.as_str()).filter(|s| !s.is_empty()).map(String::from);
            let Some(uuid) = uuid else { bail!("Tabby plugin did not return a tab uuid") };
            if opts.background {
                // The new tab had to be in front to start its process (see the plugin's openNewTab); with
                // `spawn-waits-for-pty` it is running by now, so the caller can have the screen back.
                // Run from outside any tab (a script, an SSH session) there is no caller to put back, and with the
                // config default on that is the normal case.
                if !caller.is_empty() {
                    let caps = self.backend_capabilities().unwrap_or_default();
                    let has = |c: &str| caps.iter().any(|x| x == c);
                    if !has("tab-focus") || !has("spawn-waits-for-pty") {
                        crate::log::warn("The Tabby plugin cannot switch tabs (no `tab-focus`), so the new tab is in front. Update it: cctabs install-tabby-plugin");
                    } else if caller != uuid {
                        self.http("POST", &format!("/api/tabs/{caller}/focus"), None)?;
                    }
                }
            }
            Ok(NewBlock { block_id: uuid.clone(), tab_id: uuid })
        })())
    }

    /// Capabilities from /api/health. Plugins predating capability reporting simply omit the field, which correctly
    /// reads as "none" — the CLI then falls back to serial spawning.
    fn backend_capabilities(&self) -> Option<Vec<String>> {
        if let Some(c) = self.st().cached_capabilities.clone() {
            return Some(c);
        }
        let caps = match self.http("GET", "/api/health", None) {
            Ok(r) => r.get("capabilities").and_then(|c| c.as_array()).map(|a| a.iter().map(js_string).collect()).unwrap_or_default(),
            Err(_) => vec![],
        };
        self.st().cached_capabilities = Some(caps.clone());
        Some(caps)
    }

    fn missing_pid_means_no_process(&self) -> bool {
        self.has_cap("stable-pid")
    }

    fn screen_text(&self, block_id: &str) -> Option<Option<String>> {
        if !self.has_cap("screen") {
            return Some(None);
        }
        let Ok(r) = self.screen(block_id) else { return Some(None) };
        let attached = r.get("attached").map(js_truthy).unwrap_or(false);
        match r.get("rows").and_then(|x| x.as_array()) {
            Some(rows) if attached => Some(Some(
                rows.iter().map(|x| x.get("text").map(js_string).unwrap_or_else(|| "undefined".into())).collect::<Vec<_>>().join("\n"),
            )),
            _ => Some(None),
        }
    }

    fn input_draft(&self, block_id: &str) -> Option<DraftState> {
        if !self.has_cap("screen") {
            return Some(DraftState::Unknown { why: "the Tabby plugin predates the `screen` capability".into() });
        }
        let r = match self.screen(block_id) {
            Ok(r) => r,
            Err(e) => return Some(DraftState::Unknown { why: format!("could not read the screen: {e}") }),
        };
        let attached = r.get("attached").map(js_truthy).unwrap_or(false);
        let rows = match r.get("rows") {
            Some(rows @ Value::Array(_)) if attached => rows.clone(),
            _ => return Some(DraftState::Unknown { why: "the tab has never been shown, so it has no screen".into() }),
        };
        match serde_json::from_value::<Vec<ScreenRow>>(rows) {
            Ok(rows) => Some(read_input_draft(&rows)),
            Err(e) => Some(DraftState::Unknown { why: format!("could not read the screen: {e}") }),
        }
    }

    /// Mirrors rename_tab: a PUT on one field of an existing tab. Guarded by the `tab-color` capability at the call
    /// site — this route 404s on a plugin that predates it.
    fn set_tab_color(&self, tab_id: &str, color: Option<&str>) -> Option<Result<()>> {
        Some((|| {
            self.ensure_healthy()?;
            self.http("PUT", &format!("/api/tabs/{tab_id}/color"), Some(&json!({ "color": color })))?;
            Ok(())
        })())
    }

    fn reorder_tabs(&self, order: &[String]) -> Option<Result<()>> {
        Some((|| {
            self.ensure_healthy()?;
            self.http("POST", "/api/tabs/reorder", Some(&json!({ "order": order })))?;
            Ok(())
        })())
    }

    fn send_input(&self, block_id: &str, text: &str) -> Result<Value> {
        self.http("POST", &format!("/api/tabs/{block_id}/send"), Some(&json!({ "data": text })))
    }

    fn get_all_data(&self) -> Result<AllData> {
        let blocks = self.blocks_list()?;
        let mut tabs_by_id: HashMap<String, Vec<Block>> = HashMap::new();
        let mut tab_order: Vec<String> = Vec::new();
        for b in &blocks {
            if !tabs_by_id.contains_key(&b.tabid) {
                tab_order.push(b.tabid.clone());
            }
            tabs_by_id.entry(b.tabid.clone()).or_default().push(b.clone());
        }

        // Tab names come from the same /api/tabs payload blocks_list fetched; refetch with title so we don't
        // re-derive. Any failure falls through with empty names.
        let mut tab_names: HashMap<String, String> = HashMap::new();
        if let Some(data) = self.fetch_tab_titles() {
            if let Some(tabs) = data.get("tabs").and_then(|t| t.as_array()) {
                for t in tabs {
                    let uuid = t.get("uuid").map(js_string).unwrap_or_default();
                    // Normalize here, at the one place a live OSC title enters cctabs, so a tab can't change identity
                    // just because Claude started thinking.
                    let custom = t.get("customTitle").and_then(|c| c.as_str()).unwrap_or("");
                    let name = if !custom.is_empty() {
                        custom.to_string()
                    } else {
                        normalize_tab_name(t.get("title").and_then(|c| c.as_str()).unwrap_or(""))
                    };
                    tab_names.insert(uuid.clone(), if name.is_empty() { short(&uuid, 8) } else { name });
                }
            }
        }

        let data = WorkspaceData { oid: "tabby".into(), name: "tabby".into(), tabids: tab_order.clone() };
        let workspaces = vec![Workspace { workspacedata: data, windowid: String::new() }];
        Ok(AllData { blocks, tabs_by_id, tab_order, workspaces, tab_names })
    }

    fn resolve_tab(&self, query: &str, tab_ids: &[String], tab_names: &HashMap<String, String>, exact: bool) -> Result<Vec<String>> {
        if query == "." || query == "self" {
            return Ok(self.identify_self()?.into_iter().collect());
        }
        Ok(match_tabs_by_name(query, tab_ids, tab_names, exact))
    }

    fn resolve_block(&self, query: &str, blocks: &[Block]) -> Vec<Block> {
        blocks.iter().filter(|b| b.blockid.starts_with(query)).cloned().collect()
    }

    fn resolve_workspace(&self, workspaces: &[Workspace], _query: &str) -> Vec<WorkspaceMatch> {
        workspaces.iter().map(|w| WorkspaceMatch { data: w.workspacedata.clone(), window_id: w.windowid.clone() }).collect()
    }

    fn current_tab_id(&self) -> Result<String> {
        Ok(self.identify_self()?.unwrap_or_default())
    }

    fn current_block_id(&self) -> Result<String> {
        // Tabby has a 1:1 tab↔block mapping in our data model.
        self.current_tab_id()
    }

    fn current_workspace_id(&self) -> Result<String> {
        Ok("tabby".into())
    }
}

/// One `/api/tabs` entry as a Block.
fn block_from_tab(t: &Value) -> Block {
    let uuid = t.get("uuid").map(js_string).unwrap_or_default();
    let cwd = t.get("cwd").and_then(|c| c.as_str()).filter(|c| !c.is_empty());
    let pid_of = |k: &str| t.get(k).and_then(|p| p.as_f64()).map(|p| p as u32);
    Block {
        blockid: uuid.clone(),
        tabid: uuid,
        view: "term".into(),
        meta: cwd.map(|c| HashMap::from([("cmd:cwd".to_string(), c.to_string())])),
        // Reported since plugin 0.1.x from the tab's own pty. A restored tab that Tabby never focused has no pty and
        // therefore no pid — which is the genuine "no live shell" case that scrollback only ever guessed at.
        pid: pid_of("pid"),
        // Only plugins advertising `stable-pid` report this — see Block.shell_pid.
        shell_pid: pid_of("shellPid"),
        // Plugins from 0.2.2 on report the kind of Tabby profile: `local`, `ssh`, `telnet`, `serial`.
        // The older ones say nothing that tells a killed local tab from a live SSH one.
        runs_here: t.get("profileType").and_then(|p| p.as_str()).map(|p| p == "local"),
        // Only plugins advertising `tab-color` report this. Left `None` otherwise, which reads as "unknown" rather
        // than "no colour set".
        color: t.get("color").map(|c| c.as_str().map(String::from)),
    }
}

/// Walk `pid → ppid → ...`. Caps at `cap` levels (TS default 32) to avoid pathological loops on misconfigured systems.
/// Returns `[pid, ppid, gppid, ...]`.
pub fn walk_ancestor_pids(start_pid: u32, cap: usize) -> Vec<u32> {
    if cfg!(windows) {
        walk_ancestor_pids_windows(start_pid, cap)
    } else {
        walk_ancestor_pids_posix(start_pid, cap)
    }
}

fn walk_ancestor_pids_posix(start_pid: u32, cap: usize) -> Vec<u32> {
    let mut out = vec![start_pid];
    let mut cur = start_pid;
    for _ in 0..cap {
        let r = run_ps(&["-o", "ppid=", "-p", &cur.to_string()]);
        if r.status != Some(0) {
            break;
        }
        let Some(next) = r.stdout.trim().parse::<i64>().ok() else { break };
        if next <= 1 || next == cur as i64 {
            break;
        }
        out.push(next as u32);
        cur = next as u32;
    }
    out
}

/// Windows has no `ps`, and Git Bash's MSYS one does not accept `-o` (`ps: unknown option -- o`, measured on Windows
/// 11, 2026-09-17). So the POSIX walk exits non-zero on its first call and returns `[self]`.
///
/// That does not fail loudly. `/api/tabs/identify` matches the submitted pids against each tab's true PID *and its
/// direct children*, so `[self]` still matches when cctabs is run straight from a tab's own shell — `whoami` answers
/// `"via": "pid"` and looks entirely healthy. One level deeper it stops matching and every identity route returns
/// null. Measured both ways on the same guest: direct child → `{"tab":"intab","via":"pid"}`; the same command behind
/// one extra `cmd /c` → `{"tab":null,"via":null}`. The nested case is the normal one, because cctabs is usually invoked
/// from inside Claude Code's Bash tool rather than typed at the tab's prompt.
///
/// One CIM query returns the whole pid → ppid map, so the walk happens in-process and costs a single PowerShell start
/// rather than one per level.
fn walk_ancestor_pids_windows(start_pid: u32, cap: usize) -> Vec<u32> {
    let mut out = vec![start_pid];
    let r = run_captured(
        "powershell",
        &[
            "-NoProfile",
            "-NonInteractive",
            "-Command",
            "Get-CimInstance Win32_Process | ForEach-Object { \"$($_.ProcessId) $($_.ParentProcessId)\" }",
        ],
        None,
        Some(Duration::from_millis(15_000)),
    );
    if r.status != Some(0) || r.stdout.is_empty() {
        return out;
    }
    out.extend(walk_parent_map(start_pid, &parse_pid_pairs(&r.stdout), cap));
    out
}

/// `"<pid> <ppid>"` lines as a map.
fn parse_pid_pairs(stdout: &str) -> HashMap<i64, i64> {
    let mut parent = HashMap::new();
    for line in stdout.split('\n') {
        let mut it = line.split_whitespace();
        if let (Some(a), Some(b)) = (it.next(), it.next()) {
            if let (Ok(pid), Ok(ppid)) = (a.parse::<i64>(), b.parse::<i64>()) {
                parent.insert(pid, ppid);
            }
        }
    }
    parent
}

/// The ancestors of `start` in a pid → ppid map, without `start`, stopping at a cycle or a missing parent.
fn walk_parent_map(start: u32, parent: &HashMap<i64, i64>, cap: usize) -> Vec<u32> {
    let mut out = vec![];
    let mut seen: HashSet<i64> = HashSet::from([start as i64]);
    let mut cur = start as i64;
    for _ in 0..cap {
        let Some(&next) = parent.get(&cur) else { break };
        if next <= 0 || seen.contains(&next) {
            break;
        }
        out.push(next as u32);
        seen.insert(next);
        cur = next;
    }
    out
}

#[cfg(test)]
mod tests {
    //! tabby.ts has no test file of its own. These cover the pure parts and talk to a stub plugin on a local port.
    use super::*;
    use std::io::{BufRead, BufReader, Read as _, Write as _};
    use std::net::TcpListener;
    use std::sync::MutexGuard;

    /// A stub plugin answering each request in turn with `(status, body)`; returns the request lines it saw.
    fn stub(answers: Vec<(u16, &'static str)>) -> (String, std::thread::JoinHandle<Vec<String>>) {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port().to_string();
        let h = std::thread::spawn(move || {
            let mut seen = vec![];
            for (status, body) in answers {
                let (mut s, _) = listener.accept().unwrap();
                let mut r = BufReader::new(s.try_clone().unwrap());
                let mut first = String::new();
                r.read_line(&mut first).unwrap();
                let mut len = 0usize;
                loop {
                    let mut line = String::new();
                    if r.read_line(&mut line).unwrap_or(0) == 0 || line == "\r\n" {
                        break;
                    }
                    if let Some((k, v)) = line.split_once(':') {
                        if k.eq_ignore_ascii_case("content-length") {
                            len = v.trim().parse().unwrap_or(0);
                        }
                    }
                }
                let mut b = vec![0u8; len];
                r.read_exact(&mut b).unwrap();
                seen.push(format!("{} {}", first.trim(), String::from_utf8_lossy(&b)));
                let _ = write!(s, "HTTP/1.1 {status} X\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{body}", body.len());
            }
            seen
        });
        (port, h)
    }

    /// No token file: the stub wants none.
    struct NoToken(#[allow(dead_code)] MutexGuard<'static, ()>);
    impl Drop for NoToken {
        fn drop(&mut self) {
            std::env::remove_var("CCTABS_CONTROL_TOKEN_FILE");
        }
    }
    fn no_token() -> NoToken {
        let g = crate::core::control_token::tests::ENV.lock().unwrap_or_else(|e| e.into_inner());
        std::env::set_var("CCTABS_CONTROL_TOKEN_FILE", "/nonexistent/cctabs-test/control-token");
        NoToken(g)
    }

    #[test]
    fn lists_terminal_tabs_as_blocks_after_one_health_check() {
        let _g = no_token();
        let (port, h) = stub(vec![
            (200, r#"{"ok":true,"capabilities":["tab-color"]}"#),
            (200, r##"{"tabs":[{"uuid":"u1","type":"terminal","cwd":"/w","pid":5,"shellPid":6,"color":null},{"uuid":"s","type":"settings"},{"uuid":"u2","type":"terminal","color":"#0275d8"}]}"##),
            (200, r#"{"tabs":[]}"#),
        ]);
        let a = TabbyAdapter::with_endpoint("127.0.0.1", port);
        let b = a.blocks_list().unwrap();
        assert_eq!(b.len(), 2);
        assert_eq!(b[0].meta_get("cmd:cwd"), Some("/w"));
        assert_eq!((b[0].pid, b[0].shell_pid, b[0].color.clone()), (Some(5), Some(6), Some(None)));
        assert_eq!((b[1].meta.clone(), b[1].color.clone()), (None, Some(Some("#0275d8".to_string()))));
        // The health check is not repeated.
        assert!(a.blocks_list().unwrap().is_empty());
        let seen = h.join().unwrap();
        assert!(seen[0].starts_with("GET /api/health"));
        assert!(seen[2].starts_with("GET /api/tabs"));
    }

    #[test]
    fn a_refused_token_says_why_and_how_to_fix_it() {
        let _g = no_token();
        let (port, h) = stub(vec![(401, "")]);
        let a = TabbyAdapter::with_endpoint("127.0.0.1", port);
        let e = a.send_input("u1", "hi").unwrap_err().to_string();
        assert!(e.contains("requires a control token"), "{e}");
        assert!(h.join().unwrap()[0].contains(r#"{"data":"hi"}"#));
    }

    #[test]
    fn an_unreachable_plugin_is_an_error_with_the_install_hint_never_an_empty_list() {
        let _g = no_token();
        // A port nothing listens on.
        let port = TcpListener::bind("127.0.0.1:0").unwrap().local_addr().unwrap().port().to_string();
        let a = TabbyAdapter::with_endpoint("127.0.0.1", port.clone());
        let e = a.blocks_list().unwrap_err();
        let u = e.downcast_ref::<TabbyPluginUnreachableError>().expect("unreachable error");
        assert_eq!(u.port, port);
        let msg = e.to_string();
        assert!(msg.starts_with(&format!("cctabs Tabby plugin not reachable at http://127.0.0.1:{port}.\n  reason: Checking the Tabby plugin: ")), "{msg}");
        assert!(msg.ends_with("Check with: cctabs doctor\nStuck? Ask at https://github.com/generativereality/cctabs/issues/new"));
        assert!(!msg.contains("\n\n"));
    }

    #[test]
    fn open_tab_direct_leaves_the_color_out_unless_asked_and_returns_the_uuid() {
        let _g = no_token();
        let (port, h) = stub(vec![(200, r#"{"ok":true}"#), (200, r#"{"uuid":"new-1"}"#), (200, r#"{"uuid":"new-2"}"#)]);
        let a = TabbyAdapter::with_endpoint("127.0.0.1", port);
        let opts = OpenTabOpts { cwd: "/w".into(), title: "t".into(), command: "zsh".into(), args: vec!["-l".into()], ..Default::default() };
        assert_eq!(a.open_tab_direct(&opts).unwrap().unwrap(), NewBlock { block_id: "new-1".into(), tab_id: "new-1".into() });
        let colored = OpenTabOpts { color: Some(None), ..opts };
        a.open_tab_direct(&colored).unwrap().unwrap();
        let seen = h.join().unwrap();
        assert!(seen[1].ends_with(r#"{"cwd":"/w","title":"t","command":"zsh","args":["-l"],"afterActive":false}"#), "{}", seen[1]);
        assert!(seen[2].ends_with(r#""afterActive":false,"color":null}"#), "{}", seen[2]);
    }

    #[test]
    fn walks_our_own_ancestry() {
        let pids = walk_ancestor_pids(std::process::id(), 32);
        assert_eq!(pids[0], std::process::id());
        if cfg!(unix) {
            assert!(pids.len() >= 2, "{pids:?}");
        }
    }

    #[test]
    fn the_windows_walk_stops_at_a_cycle_or_a_missing_parent() {
        let map = parse_pid_pairs("10 5\r\n5 3\n3 10\nbad line\n7 0\n");
        assert_eq!(walk_parent_map(10, &map, 32), vec![5, 3]);
        assert_eq!(walk_parent_map(7, &map, 32), Vec::<u32>::new());
    }

    #[test]
    fn port_reads_as_the_ts_number_did() {
        assert_eq!(js_num(3300.0), "3300");
        assert_eq!(js_num(f64::NAN), "NaN");
    }
}
