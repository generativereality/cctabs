//! Port of `src/core/codex-state.ts`: the names cctabs gave Codex sessions, one JSON file per session, so a tab can be
//! closed or renamed and its session still found by name.

use std::fs;
use std::sync::LazyLock;

use regex::Regex;
use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::core::codex_sessions::same_codex_cwd;
use crate::core::config::home_dir;
use crate::core::session::pjoin;

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CodexIdentity {
    pub id: String,
    pub name: String,
    pub cwd: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tab_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pid: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub updated_at: Option<String>,
}

static UUID: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"(?i)^[0-9a-f]{8}(?:-[0-9a-f]{4}){3}-[0-9a-f]{12}$").unwrap()
});

/// `CCTABS_CODEX_STATE_DIR`, default `~/.config/cctabs/codex-sessions`.
pub fn codex_state_dir() -> String {
    std::env::var("CCTABS_CODEX_STATE_DIR")
        .ok()
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| home_dir().join(".config").join("cctabs").join("codex-sessions").to_string_lossy().to_string())
}

/// `new Date().toISOString()`.
pub(crate) fn iso_now() -> String {
    chrono::Utc::now().format("%Y-%m-%dT%H:%M:%S%.3fZ").to_string()
}

/// Save (or replace) a session's name. Atomic: written beside, then renamed over.
pub fn remember_codex(identity: &CodexIdentity, root: Option<&str>) -> anyhow::Result<()> {
    if !UUID.is_match(&identity.id) {
        anyhow::bail!("Invalid Codex session id");
    }
    let root = root.map(str::to_string).unwrap_or_else(codex_state_dir);
    let rec = CodexIdentity { id: identity.id.to_lowercase(), updated_at: Some(iso_now()), ..identity.clone() };
    fs::create_dir_all(&root)?;
    let file = pjoin(&root, &format!("{}.json", rec.id));
    let tmp = format!("{file}.{}.tmp", std::process::id());
    fs::write(&tmp, serde_json::to_string(&rec)? + "\n")?;
    fs::rename(&tmp, &file)?;
    Ok(())
}

/// Every saved identity. Unreadable or malformed files are skipped.
pub fn codex_identities(root: Option<&str>) -> Vec<CodexIdentity> {
    let root = root.map(str::to_string).unwrap_or_else(codex_state_dir);
    let Ok(entries) = fs::read_dir(&root) else { return Vec::new() };
    entries
        .flatten()
        .filter_map(|e| {
            let name = e.file_name().to_string_lossy().to_string();
            if !name.ends_with(".json") {
                return None;
            }
            let v: Value = serde_json::from_str(&fs::read_to_string(pjoin(&root, &name)).ok()?).ok()?;
            let id = v.get("id")?.as_str()?;
            let (Some(n), Some(cwd)) = (v.get("name").and_then(Value::as_str), v.get("cwd").and_then(Value::as_str)) else {
                return None;
            };
            if !UUID.is_match(id) {
                return None;
            }
            Some(CodexIdentity {
                id: id.to_string(),
                name: n.to_string(),
                cwd: cwd.to_string(),
                tab_id: v.get("tabId").and_then(Value::as_str).map(str::to_string),
                pid: v.get("pid").and_then(Value::as_u64).map(|p| p as u32),
                updated_at: v.get("updatedAt").and_then(Value::as_str).map(str::to_string),
            })
        })
        .collect()
}

/// The saved session with this name (in `cwd`, when given). Two of them is an error: never guess.
pub fn named_codex(name: &str, cwd: Option<&str>, root: Option<&str>) -> anyhow::Result<Option<CodexIdentity>> {
    let cwd = cwd.filter(|c| !c.is_empty());
    let hits: Vec<CodexIdentity> = codex_identities(root)
        .into_iter()
        .filter(|r| r.name == name && cwd.is_none_or(|c| same_codex_cwd(Some(&r.cwd), c)))
        .collect();
    if hits.len() > 1 {
        anyhow::bail!("Multiple Codex sessions named \"{name}\"; pass --session <id>");
    }
    Ok(hits.into_iter().next())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::core::session::test_support::tmp;

    const A: &str = "11111111-1111-1111-1111-111111111111";
    const B: &str = "22222222-2222-2222-2222-222222222222";

    fn ident(id: &str, name: &str, tab: Option<&str>) -> CodexIdentity {
        CodexIdentity { id: id.into(), name: name.into(), cwd: "/tmp".into(), tab_id: tab.map(Into::into), ..Default::default() }
    }

    // codex-parity.test.ts
    #[test]
    fn saved_codex_names_survive_tab_close_and_rename_duplicate_names_refuse_guessing() {
        let (_g, d) = tmp("cx-parity-");
        remember_codex(&ident(A, "old", Some("tab")), Some(&d)).unwrap();
        remember_codex(&ident(A, "new", Some("tab")), Some(&d)).unwrap();
        assert_eq!(named_codex("old", None, Some(&d)).unwrap(), None);
        assert_eq!(named_codex("new", None, Some(&d)).unwrap().map(|r| r.id).as_deref(), Some(A));
        remember_codex(&ident(B, "new", None), Some(&d)).unwrap();
        let err = named_codex("new", None, Some(&d)).unwrap_err().to_string();
        assert!(err.contains("Multiple"), "{err}");
    }

    #[test]
    fn refuses_a_non_uuid_id() {
        let (_g, d) = tmp("cx-state-");
        assert_eq!(remember_codex(&ident("../x", "n", None), Some(&d)).unwrap_err().to_string(), "Invalid Codex session id");
    }
}
