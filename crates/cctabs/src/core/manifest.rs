//! Port of `src/core/manifest.ts`: parse a restore manifest into entries.
//!
//! The tests' expected paths go through `resolve_path`, so they also hold on Windows, where `path.resolve('/tmp/a')`
//! is `C:\tmp\a`.

use serde_json::Value;

use crate::core::codex::Engine;
use crate::core::colors::resolve_tab_color;
use crate::core::config::home_dir;
use crate::core::config_dirs::resolve_path;
use crate::core::restore_plan::RestoreEntry;
use crate::core::session_status::to_launchable_mode;

/// `resolve(p.replace(/^~/, homedir()))`.
fn expand(p: &str) -> String {
    match p.strip_prefix('~') {
        Some(rest) => resolve_path(&format!("{}{rest}", home_dir().to_string_lossy())),
        None => resolve_path(p),
    }
}

/// Parse a restore manifest into entries.
///
/// Deliberately permissive about the wrapper shape so the obvious things a user would pipe in all work without
/// reshaping:
///
///   1. A plain array of entries:      `[{name, dir, session_id?}, …]`
///   2. An object with a sessions key: `{sessions: [...]}`
///   3. `cctabs sessions --json`:      `{workspaces: [{sessions: [...]}, …]}`
///
/// Per entry, `dir` and `cwd` are interchangeable; `~` is expanded and the path made absolute. Entries missing a name
/// or directory are skipped rather than failing the whole file — a manifest is often hand-edited.
///
/// `backend` / `config_dir` say which Claude account the session belongs to. They're optional: restore infers both
/// from wherever it finds the session, so an older manifest still restores correctly. Carrying them matters when the
/// transcript isn't on this machine yet (an imported manifest) — there is nothing to infer from, and resuming the id
/// under the default config dir would quietly open a fresh conversation instead.
pub fn parse_manifest(raw: &str) -> anyhow::Result<Vec<RestoreEntry>> {
    let parsed: Value = serde_json::from_str(raw).map_err(|e| anyhow::anyhow!("Manifest is not valid JSON: {e}"))?;

    let mut collected: Vec<&Value> = Vec::new();
    match &parsed {
        Value::Array(items) => collected.extend(items.iter()),
        Value::Object(p) => {
            if let Some(Value::Array(s)) = p.get("sessions") {
                collected.extend(s.iter());
            }
            if let Some(Value::Array(wss)) = p.get("workspaces") {
                for ws in wss {
                    if let Some(Value::Array(s)) = ws.get("sessions") {
                        collected.extend(s.iter());
                    }
                }
            }
        }
        _ => {}
    }

    let mut entries = Vec::new();
    for it in collected {
        if !it.is_object() {
            continue;
        }
        let str_of = |k: &str| it.get(k).and_then(Value::as_str);
        let name = str_of("name").filter(|s| !s.is_empty());
        let dir = str_of("dir").or_else(|| if it.get("dir").is_some_and(Value::is_string) { None } else { str_of("cwd") });
        let (Some(name), Some(dir)) = (name, dir.filter(|d| !d.is_empty())) else { continue };
        let session_id = str_of("session_id").map(str::to_string);
        let backend = str_of("backend").filter(|b| !b.is_empty()).map(str::to_string);
        let config_dir = str_of("config_dir").filter(|c| !c.is_empty()).map(expand);
        // Validated rather than passed through: a hand-edited manifest, or one built from a transcript, can carry a
        // value `claude --permission-mode` rejects (`default` occurs in real transcripts). An unusable value is
        // dropped so the entry falls back to the configured flags instead of failing to launch at all.
        let permission_mode = to_launchable_mode(it.get("permission_mode").unwrap_or(&Value::Null));
        // Validated like permission_mode, and for the same reason: a hand-written manifest may say "blue" where
        // `sessions --json` emits "#0275d8", and an unusable value must fall back to the configured colour rather
        // than fail the launch. `null` is meaningful — a tab deliberately left uncoloured — so it is distinguished
        // from absent.
        let color = match it.get("color") {
            Some(Value::Null) => Some(None),
            Some(Value::String(c)) => resolve_tab_color(c).ok(),
            _ => None,
        };
        // `sessions --json` rows say so with their status; a manifest entry with an explicit flag. Either way the tab
        // comes back asleep.
        let suspended = it.get("suspended") == Some(&Value::Bool(true)) || str_of("status") == Some("suspended");
        entries.push(RestoreEntry {
            name: name.to_string(),
            engine: (str_of("engine") == Some("codex")).then_some(Engine::Codex),
            dir: Some(expand(dir)),
            session_id,
            backend,
            config_dir,
            permission_mode,
            color,
            suspended: suspended.then_some(true),
            tab_id: None,
        });
    }
    Ok(entries)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::types::PermissionMode;
    use serde_json::json;

    fn parse(v: Value) -> Vec<RestoreEntry> {
        parse_manifest(&v.to_string()).unwrap()
    }
    fn entry(name: &str, dir: &str, session_id: Option<&str>) -> RestoreEntry {
        RestoreEntry { name: name.into(), dir: Some(resolve_path(dir)), session_id: session_id.map(String::from), ..Default::default() }
    }
    fn names(v: &[RestoreEntry]) -> Vec<&str> {
        v.iter().map(|e| e.name.as_str()).collect()
    }
    fn home(rest: &str) -> String {
        resolve_path(&format!("{}{rest}", home_dir().to_string_lossy()))
    }

    // -- parseManifest --

    #[test]
    fn accepts_a_plain_array_of_entries() {
        let out = parse(json!([{ "name": "alpha", "dir": "/tmp/alpha", "session_id": "abc123" }, { "name": "beta", "dir": "/tmp/beta" }]));
        assert_eq!(out, vec![entry("alpha", "/tmp/alpha", Some("abc123")), entry("beta", "/tmp/beta", None)]);
    }

    #[test]
    fn accepts_sessions_object() {
        let out = parse(json!({ "sessions": [{ "name": "alpha", "dir": "/tmp/alpha" }] }));
        assert_eq!(names(&out), ["alpha"]);
    }

    #[test]
    fn accepts_cctabs_sessions_json_output() {
        let out = parse(json!({ "workspaces": [
            { "name": "ws1", "sessions": [{ "name": "alpha", "dir": "/tmp/alpha" }] },
            { "name": "ws2", "sessions": [{ "name": "beta", "cwd": "/tmp/beta" }] },
        ] }));
        assert_eq!(out, vec![entry("alpha", "/tmp/alpha", None), entry("beta", "/tmp/beta", None)]);
    }

    #[test]
    fn preserves_manifest_order() {
        let out = parse(json!([{ "name": "c", "dir": "/tmp/c" }, { "name": "a", "dir": "/tmp/a" }, { "name": "b", "dir": "/tmp/b" }]));
        assert_eq!(names(&out), ["c", "a", "b"]);
    }

    #[test]
    fn takes_cwd_as_an_alias_for_dir() {
        assert_eq!(parse(json!([{ "name": "alpha", "cwd": "/tmp/alpha" }]))[0].dir, Some(resolve_path("/tmp/alpha")));
    }

    #[test]
    fn expands_tilde_and_resolves_relative_paths() {
        let out = parse(json!([{ "name": "alpha", "dir": "~/projects/x" }]));
        assert_eq!(out[0].dir, Some(home("/projects/x")));
    }

    #[test]
    fn skips_entries_missing_a_name_or_a_directory() {
        let out = parse(json!([{ "name": "alpha", "dir": "/tmp/alpha" }, { "name": "no-dir" }, { "dir": "/tmp/no-name" }, "not an object", null]));
        assert_eq!(names(&out), ["alpha"]);
    }

    #[test]
    fn ignores_a_non_string_session_id() {
        assert_eq!(parse(json!([{ "name": "a", "dir": "/tmp/a", "session_id": 42 }]))[0].session_id, None);
    }

    #[test]
    fn returns_nothing_for_an_unrecognised_shape() {
        assert!(parse(json!({ "tabs": [{ "name": "a", "dir": "/tmp/a" }] })).is_empty());
    }

    #[test]
    fn round_trips_backend_and_config_dir() {
        // Shape emitted by `cctabs sessions --json` for a session living in a second Claude account's config dir.
        let out = parse(json!({ "workspaces": [{ "sessions": [{
            "name": "gapminder-login",
            "cwd": "/Users/motin/Dev/Projects/Gapminder",
            "session_id": "c1ae54cf-728b-40e5-a4a1-c34ac017968b",
            "backend": "gapminder",
            "config_dir": "/Users/motin/.claude-gapminder",
        }] }] }));
        assert_eq!(
            out,
            vec![RestoreEntry {
                name: "gapminder-login".into(),
                dir: Some(resolve_path("/Users/motin/Dev/Projects/Gapminder")),
                session_id: Some("c1ae54cf-728b-40e5-a4a1-c34ac017968b".into()),
                backend: Some("gapminder".into()),
                config_dir: Some(resolve_path("/Users/motin/.claude-gapminder")),
                ..Default::default()
            }]
        );
    }

    #[test]
    fn leaves_backend_and_config_dir_unset_when_omitted() {
        // Older manifests, and default-account sessions. Restore infers the origin from wherever it finds the
        // session, so these still restore correctly.
        let e = &parse(json!([{ "name": "a", "dir": "/tmp/a", "session_id": "abc" }]))[0];
        assert_eq!(e.backend, None);
        assert_eq!(e.config_dir, None);
    }

    #[test]
    fn expands_tilde_in_a_config_dir() {
        let e = &parse(json!([{ "name": "a", "dir": "/tmp/a", "config_dir": "~/.claude-gapminder" }]))[0];
        assert_eq!(e.config_dir, Some(home("/.claude-gapminder")));
    }

    #[test]
    fn ignores_a_non_string_backend() {
        assert_eq!(parse(json!([{ "name": "a", "dir": "/tmp/a", "backend": 7 }]))[0].backend, None);
    }

    #[test]
    fn throws_a_clear_error_on_invalid_json() {
        let err = parse_manifest("{not json").unwrap_err().to_string();
        assert!(err.starts_with("Manifest is not valid JSON"), "{err}");
    }

    // -- permission mode round-trip --

    #[test]
    fn carries_a_recorded_mode_through() {
        let e = &parse(json!([{ "name": "a", "dir": "/tmp/a", "permission_mode": "plan" }]))[0];
        assert_eq!(e.permission_mode, Some(PermissionMode::Plan));
    }

    #[test]
    fn drops_a_mode_claude_would_reject() {
        // `default` occurs in real transcripts but is not an accepted flag value.
        for bad in [json!("default"), json!("dontAsk"), json!("PLAN"), json!(""), json!(42), Value::Null] {
            let e = &parse(json!([{ "name": "a", "dir": "/tmp/a", "permission_mode": bad }]))[0];
            assert_eq!(e.permission_mode, None);
        }
    }

    #[test]
    fn leaves_the_mode_unset_for_an_old_manifest() {
        assert_eq!(parse(json!([{ "name": "a", "dir": "/tmp/a" }]))[0].permission_mode, None);
    }

    #[test]
    fn reads_a_colour_by_palette_name_or_hex() {
        // `sessions --json` emits the resolved hex; a hand-written manifest is more likely to say "blue". Both have
        // to land on the same value.
        let by_name = &parse(json!([{ "name": "a", "dir": "/tmp/a", "color": "blue" }]))[0];
        let by_hex = &parse(json!([{ "name": "a", "dir": "/tmp/a", "color": "#0275d8" }]))[0];
        assert_eq!(by_name.color, Some(Some("#0275d8".into())));
        assert_eq!(by_hex.color, Some(Some("#0275d8".into())));
    }

    #[test]
    fn keeps_an_explicit_null_colour() {
        // Distinct from absent, which falls back to whatever the config implies.
        assert_eq!(parse(json!([{ "name": "a", "dir": "/tmp/a", "color": null }]))[0].color, Some(None));
    }

    #[test]
    fn drops_an_unusable_colour() {
        for bad in [json!("chartreuse"), json!("#12345"), json!(42), json!({})] {
            assert_eq!(parse(json!([{ "name": "a", "dir": "/tmp/a", "color": bad }]))[0].color, None);
        }
    }

    #[test]
    fn leaves_the_colour_unset_for_an_old_manifest() {
        assert_eq!(parse(json!([{ "name": "a", "dir": "/tmp/a" }]))[0].color, None);
    }

    // -- parseManifest — suspended --

    #[test]
    fn reads_an_explicit_suspended_flag_and_a_suspended_status() {
        let entries = parse(json!([
            { "name": "a", "dir": "/a", "suspended": true },
            { "name": "b", "dir": "/b", "status": "suspended" },
            { "name": "c", "dir": "/c", "status": "idle" },
        ]));
        assert_eq!(entries.iter().map(|e| e.suspended).collect::<Vec<_>>(), [Some(true), Some(true), None]);
    }

    // From codex-sessions.test.ts ('manifest and placeholder preserve engine'), the manifest half.
    #[test]
    fn manifest_preserves_engine() {
        let id = "12345678-1234-1234-1234-123456789abc";
        let e = &parse(json!([{ "name": "cx", "cwd": "/scratch", "engine": "codex", "session_id": id, "suspended": true }]))[0];
        assert_eq!(e.engine, Some(Engine::Codex));
        assert_eq!(e.suspended, Some(true));
    }
}
