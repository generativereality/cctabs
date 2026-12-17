//! Port of `src/core/version-check.ts`, plus what `update-notifier` did for `src/index.ts`.
//!
//! A daily update check that never slows a command down: [`notify_if_outdated`] only reads a small cache file
//! ([`cache_path`]). When the last check is older than a day it starts a detached `cctabs` child with the hidden
//! argument [`CHECK_ARG`]; that child ([`run_check`]) asks the npm registry for the latest version (3 s timeout) and
//! writes the answer to the cache, for a later run to report. As with update-notifier, a fresh install starts the
//! clock rather than checking at once, and a found update is reported once and then cleared until the next check
//! finds it again.
//!
//! We print our own one-line warning, which survives non-TTY capture (e.g. when Claude Code runs cctabs via a shell
//! tool) — update-notifier's pretty boxed banner was suppressed without a TTY, so agent-driven invocations would
//! never have seen "you're on an old build" otherwise. The boxed banner itself is not ported: the line says the same.
//!
//! stderr, never stdout: stdout is data (`cctabs sessions --json` is read by scripts, and a banner line ahead of the
//! JSON breaks every one of them).
//!
//! Skipped when `NO_UPDATE_NOTIFIER` is set or in CI (`CI` / `CONTINUOUS_INTEGRATION` / any `CI_*`, unless
//! `CI=0|false`), as update-notifier did.

use std::fs;
use std::io::Write;
use std::path::PathBuf;
use std::time::{SystemTime, UNIX_EPOCH};

use regex::Regex;
use serde::{Deserialize, Serialize};

use crate::cli::{PACKAGE_NAME, VERSION};
use crate::core::config::home_dir;

/// The hidden argument that makes `cctabs` run the registry check and exit (see `main.rs`).
pub const CHECK_ARG: &str = "__cctabs-update-check";
/// How often the registry is asked, at most.
pub const CHECK_INTERVAL_MS: u64 = 24 * 60 * 60 * 1000;
const REGISTRY_URL: &str = "https://registry.npmjs.org/@generativereality/cctabs/latest";

/// The installed version and the newest one the registry reported.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct UpdateInfo {
    pub current: String,
    pub latest: String,
}

/// The cache file's contents.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct UpdateCache {
    /// Milliseconds since the epoch of the last registry check (or of the first run).
    #[serde(default)]
    pub last_update_check: u64,
    /// The newer version the last check found, until it has been reported once.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub latest: Option<String>,
}

/// `update-check.json` in cctabs' config folder (next to `config.toml`).
pub fn cache_path() -> PathBuf {
    home_dir().join(".config").join("cctabs").join("update-check.json")
}

/// The one-line "you're on an old build" warning, or `None`. Pure.
///
/// update-notifier cached the `latest` it last fetched and, on the next run, overwrote `current` with whatever is
/// installed now. Upgrade past the cached value and the pair goes backwards — which, compared with `!==`, printed
/// `OUTDATED 0.5.2 < 0.5.0`. Only a strictly newer release is news.
/// `how` is the way to update, from [`how_to_update`].
pub fn outdated_banner(update: Option<&UpdateInfo>, how: &str) -> Option<String> {
    let u = update?;
    if !is_newer(&u.latest, &u.current) {
        return None;
    }
    Some(format!("[cctabs] OUTDATED {} < {} — {how}\n", u.current, u.latest))
}

/// How to update this copy of cctabs, by where it was installed from. Pure. npm is only one of the ways in: a copy
/// inside a `node_modules` folder came from npm and updates with npm; any other copy came from the install script
/// (macOS, Linux) or a download from Releases (Windows), and is updated the same way, never by pointing at npm.
pub fn how_to_update(exe: Option<&std::path::Path>, windows: bool, pkg_name: &str) -> String {
    let from_npm = exe.is_some_and(|p| p.components().any(|c| c.as_os_str() == "node_modules"));
    if from_npm {
        format!("run: npm install -g {pkg_name}@latest")
    } else if windows {
        "get the new cctabs.exe from the zip at https://github.com/generativereality/cctabs/releases/latest".to_string()
    } else {
        "run: curl -fsSL https://raw.githubusercontent.com/generativereality/cctabs/main/install.sh | bash".to_string()
    }
}

/// [`how_to_update`] for the running program. Symlinks resolved: npm's global `bin/cctabs` links into `node_modules`.
fn how_to_update_this_copy() -> String {
    let exe = std::env::current_exe().ok().map(|p| std::fs::canonicalize(&p).unwrap_or(p));
    how_to_update(exe.as_deref(), cfg!(windows), PACKAGE_NAME)
}

struct Version {
    nums: [u64; 3],
    pre: String,
}

fn parse(v: &str) -> Option<Version> {
    let re = Regex::new(r"^v?([0-9]+)\.([0-9]+)\.([0-9]+)(?:-([0-9A-Za-z.-]+))?(?:\+.*)?$").unwrap();
    let m = re.captures(v.trim())?;
    let n = |i: usize| m[i].parse::<u64>().ok();
    Some(Version { nums: [n(1)?, n(2)?, n(3)?], pre: m.get(4).map(|x| x.as_str().to_string()).unwrap_or_default() })
}

/// Is version `a` strictly newer than `b`? Numeric per part, so 0.5.10 > 0.5.9.
/// A prerelease sorts before its release; an unparseable version is never newer.
pub fn is_newer(a: &str, b: &str) -> bool {
    let (Some(pa), Some(pb)) = (parse(a), parse(b)) else { return false };
    for i in 0..3 {
        if pa.nums[i] != pb.nums[i] {
            return pa.nums[i] > pb.nums[i];
        }
    }
    // Same x.y.z: a release beats a prerelease; prereleases compare as text.
    if pa.pre == pb.pre {
        return false;
    }
    if pa.pre.is_empty() {
        return true;
    }
    if pb.pre.is_empty() {
        return false;
    }
    pa.pre > pb.pre
}

/// update-notifier's `isDisabled`: `NO_UPDATE_NOTIFIER`, or CI as `is-in-ci` reads it.
fn disabled() -> bool {
    if std::env::var_os("NO_UPDATE_NOTIFIER").is_some() {
        return true;
    }
    let ci = std::env::var("CI").ok();
    if matches!(ci.as_deref(), Some("0") | Some("false")) {
        return false;
    }
    ci.is_some()
        || std::env::var_os("CONTINUOUS_INTEGRATION").is_some()
        || std::env::vars_os().any(|(k, _)| k.to_string_lossy().starts_with("CI_"))
}

fn now_ms() -> u64 {
    SystemTime::now().duration_since(UNIX_EPOCH).map(|d| d.as_millis() as u64).unwrap_or(0)
}

fn read_cache() -> Option<UpdateCache> {
    serde_json::from_str(&fs::read_to_string(cache_path()).ok()?).ok()
}

fn write_cache(c: &UpdateCache) {
    let p = cache_path();
    if let Some(dir) = p.parent() {
        let _ = fs::create_dir_all(dir);
    }
    if let Ok(s) = serde_json::to_string_pretty(c) {
        let _ = fs::write(p, s);
    }
}

/// What to do this run, given the cache. Pure: (banner to print, cache to write, whether to start a check).
pub fn plan(cache: Option<UpdateCache>, now: u64, current: &str, how: &str) -> (Option<String>, Option<UpdateCache>, bool) {
    let Some(mut c) = cache else {
        // First run: start the clock, as update-notifier did.
        return (None, Some(UpdateCache { last_update_check: now, latest: None }), false);
    };
    let update = c.latest.take().map(|latest| UpdateInfo { current: current.to_string(), latest });
    let mut changed = update.is_some();
    let banner = outdated_banner(update.as_ref(), how);
    let due = now.saturating_sub(c.last_update_check) >= CHECK_INTERVAL_MS;
    if due {
        // Stamped here, not only in the child, so commands run in the next few seconds don't each start one.
        c.last_update_check = now;
        changed = true;
    }
    (banner, if changed { Some(c) } else { None }, due)
}

/// The update check every run makes before its command: stderr only, never stdout. Never waits on the network.
pub fn notify_if_outdated() {
    if disabled() {
        return;
    }
    let (banner, write, check) = plan(read_cache(), now_ms(), VERSION, &how_to_update_this_copy());
    if let Some(c) = write {
        write_cache(&c);
    }
    if check {
        spawn_check();
    }
    if let Some(b) = banner {
        let mut e = std::io::stderr().lock();
        let _ = e.write_all(b.as_bytes());
    }
}

/// Start `cctabs <CHECK_ARG>` detached, with no stdio, and don't wait for it: it outlives this process.
fn spawn_check() {
    let Ok(exe) = std::env::current_exe() else { return };
    let mut cmd = std::process::Command::new(exe);
    cmd.arg(CHECK_ARG)
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null());
    #[cfg(unix)]
    {
        use std::os::unix::process::CommandExt;
        // Its own process group, so a Ctrl-C meant for the command doesn't reach the check.
        cmd.process_group(0);
    }
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        const DETACHED_PROCESS: u32 = 0x0000_0008;
        const CREATE_NEW_PROCESS_GROUP: u32 = 0x0000_0200;
        const CREATE_NO_WINDOW: u32 = 0x0800_0000;
        cmd.creation_flags(DETACHED_PROCESS | CREATE_NEW_PROCESS_GROUP | CREATE_NO_WINDOW);
    }
    let _ = cmd.spawn();
}

/// Ask the npm registry for the latest version. `None` on any failure.
///
/// Through `curl` (on macOS, Linux and Windows 10+), not an HTTPS client in cctabs: this is the only HTTPS
/// request cctabs makes, and a TLS stack would be most of the program's size and a C build on every platform.
pub fn fetch_latest() -> Option<String> {
    let out = std::process::Command::new("curl")
        .args(["-fsSL", "--max-time", "3", REGISTRY_URL])
        .stdin(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .output()
        .ok()?;
    if !out.status.success() {
        return None;
    }
    let v: serde_json::Value = serde_json::from_slice(&out.stdout).ok()?;
    v.get("version")?.as_str().map(String::from)
}

/// The detached child's work (`cctabs __cctabs-update-check`): fetch, and remember a newer release for the next run.
pub fn run_check() {
    let mut c = read_cache().unwrap_or_default();
    c.last_update_check = now_ms();
    if let Some(latest) = fetch_latest() {
        c.latest = if is_newer(&latest, VERSION) { Some(latest) } else { None };
    }
    write_cache(&c);
}

#[cfg(test)]
mod tests {
    use super::*;

    fn info(current: &str, latest: &str) -> UpdateInfo {
        UpdateInfo { current: current.into(), latest: latest.into() }
    }

    #[test]
    fn is_newer_compares_numerically_not_as_text() {
        assert!(is_newer("0.5.10", "0.5.9"));
        assert!(!is_newer("0.5.9", "0.5.10"));
    }
    #[test]
    fn is_newer_is_false_for_equal_versions() {
        assert!(!is_newer("0.5.9", "0.5.9"));
    }
    #[test]
    fn is_newer_ranks_a_release_above_its_prerelease() {
        assert!(is_newer("1.0.0", "1.0.0-rc.1"));
        assert!(!is_newer("1.0.0-rc.1", "1.0.0"));
    }
    #[test]
    fn is_newer_never_calls_garbage_newer() {
        assert!(!is_newer("latest", "0.5.0"));
    }

    #[test]
    fn banner_warns_when_a_newer_release_exists() {
        assert!(outdated_banner(Some(&info("0.5.9", "0.5.10")), "p").unwrap().contains("OUTDATED 0.5.9 < 0.5.10"));
        let npm = std::path::Path::new("/opt/homebrew/lib/node_modules/@generativereality/cctabs/npm/cctabs");
        assert_eq!(
            outdated_banner(Some(&info("0.5.9", "0.5.10")), &how_to_update(Some(npm), false, PACKAGE_NAME)).unwrap(),
            "[cctabs] OUTDATED 0.5.9 < 0.5.10 — run: npm install -g @generativereality/cctabs@latest\n"
        );
    }
    #[test]
    fn how_to_update_follows_the_way_cctabs_was_installed() {
        let npm_win = std::path::Path::new(r"C:\Users\a\AppData\Roaming\npm\node_modules\@generativereality\cctabs\bin\cctabs.exe");
        let script = std::path::Path::new("/home/a/.local/bin/cctabs");
        let download = std::path::Path::new(r"C:\Tools\cctabs.exe");
        if cfg!(windows) {
            assert!(how_to_update(Some(npm_win), true, PACKAGE_NAME).starts_with("run: npm install -g"));
        }
        let s = how_to_update(Some(script), false, PACKAGE_NAME);
        assert!(s.contains("install.sh") && !s.contains("npm"), "{s}");
        let d = how_to_update(Some(download), true, PACKAGE_NAME);
        assert!(d.contains("/releases/latest") && !d.contains("npm"), "{d}");
        assert!(how_to_update(None, false, PACKAGE_NAME).contains("install.sh"));
    }
    #[test]
    fn banner_stays_quiet_when_the_cached_latest_is_older_than_what_is_installed() {
        // The observed `OUTDATED 0.5.2 < 0.5.0`: a stale cache after an upgrade.
        assert_eq!(outdated_banner(Some(&info("0.5.2", "0.5.0")), "p"), None);
    }
    #[test]
    fn banner_stays_quiet_with_no_update_info() {
        assert_eq!(outdated_banner(None, "p"), None);
    }

    #[test]
    fn plan_first_run_starts_the_clock_without_checking() {
        let (b, w, check) = plan(None, 1000, "0.9.0", "h");
        assert_eq!((b, check), (None, false));
        assert_eq!(w, Some(UpdateCache { last_update_check: 1000, latest: None }));
    }
    #[test]
    fn plan_checks_once_a_day_at_most() {
        let fresh = UpdateCache { last_update_check: 1000, latest: None };
        assert_eq!(plan(Some(fresh.clone()), 1000 + CHECK_INTERVAL_MS - 1, "0.9.0", "h"), (None, None, false));
        let (_, w, check) = plan(Some(fresh), 1000 + CHECK_INTERVAL_MS, "0.9.0", "h");
        assert!(check);
        assert_eq!(w.unwrap().last_update_check, 1000 + CHECK_INTERVAL_MS);
    }
    #[test]
    fn plan_reports_a_found_update_once_then_clears_it() {
        let c = UpdateCache { last_update_check: 1000, latest: Some("0.10.0".into()) };
        let (b, w, check) = plan(Some(c), 2000, "0.9.0", "h");
        assert!(b.unwrap().contains("OUTDATED 0.9.0 < 0.10.0"));
        assert!(!check);
        assert_eq!(w, Some(UpdateCache { last_update_check: 1000, latest: None }));
    }
    #[test]
    fn plan_is_quiet_after_upgrading_past_the_cached_latest() {
        let c = UpdateCache { last_update_check: 1000, latest: Some("0.9.0".into()) };
        assert_eq!(plan(Some(c), 2000, "0.9.1", "h").0, None);
    }
    /// Reaches the real registry over TLS: `cargo test -p cctabs fetch_latest -- --ignored`.
    #[test]
    #[ignore]
    fn fetch_latest_reads_the_registry() {
        assert!(parse(&fetch_latest().expect("no answer from the registry")).is_some());
    }

    #[test]
    fn cache_keeps_its_field_names_on_disk() {
        let s = serde_json::to_string(&UpdateCache { last_update_check: 5, latest: Some("1.0.0".into()) }).unwrap();
        assert_eq!(s, r#"{"lastUpdateCheck":5,"latest":"1.0.0"}"#);
    }
}
