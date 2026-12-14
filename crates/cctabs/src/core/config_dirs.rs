//! Port of `src/core/config-dirs.ts`: where Claude Code keeps its session transcripts.
//!
//! There is more than one such place on a machine that uses several Claude accounts: a backend preset can set
//! `CLAUDE_CONFIG_DIR`, and every session launched under that preset lives in *its* projects directory, invisible to
//! anything that only looks in `~/.claude/projects`. That invisibility is not a cosmetic problem — a tab whose session
//! can't be found can't be restored, and a session id resumed against the wrong config dir silently opens a fresh
//! conversation instead of failing.
//!
//! So discovery searches every config dir cctabs knows about, and reports which one each session came from. That
//! mapping is also how the backend is inferred: a session found in gapminder's config dir is a gapminder-backend
//! session, no extra bookkeeping required.
//!
//! cctabs-core's `records::claude_config_dirs` also adds every `~/.claude-<name>` folder no preset names. This port
//! keeps cctabs' list as shipped (default, presets, `CLAUDE_CONFIG_DIR`), since the backend each dir maps to is part
//! of what callers read.

use std::path::{Component, Path, PathBuf};
use std::sync::Mutex;

use serde::{Deserialize, Serialize};

use crate::core::backends::list_backend_specs;
use crate::core::config::home_dir;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ClaudeConfigDir {
    /// The directory CLAUDE_CONFIG_DIR points at, e.g. ~/.claude-gapminder.
    pub root: String,
    /// Where transcripts live: <root>/projects.
    pub projects_root: String,
    /// Preset that selects this dir. `None` for the default dir.
    pub backend: Option<String>,
}

/// Node's `path.resolve(p)`: absolute (against the current directory), `.` and `..` folded, no trailing separator.
/// Lexical; symlinks are not followed.
pub fn resolve_path(p: &str) -> String {
    let path = Path::new(p);
    let abs: PathBuf = if path.is_absolute() {
        path.to_path_buf()
    } else {
        std::env::current_dir().unwrap_or_else(|_| PathBuf::from("/")).join(path)
    };
    let mut out = PathBuf::new();
    for c in abs.components() {
        match c {
            Component::Prefix(_) | Component::RootDir => out.push(c.as_os_str()),
            Component::CurDir => {}
            Component::ParentDir => {
                // Never above the root.
                if out.parent().is_some() {
                    out.pop();
                }
            }
            Component::Normal(s) => out.push(s),
        }
    }
    out.to_string_lossy().to_string()
}

/// The config dir Claude uses when nothing overrides it (`~/.claude`).
pub fn default_config_root() -> String {
    home_dir().join(".claude").to_string_lossy().to_string()
}

/// `resolve(p.replace(/^~(?=$|\/)/, homedir()))`.
fn expand_tilde(p: &str) -> String {
    let expanded = if p == "~" || p.starts_with("~/") {
        format!("{}{}", home_dir().to_string_lossy(), &p[1..])
    } else {
        p.to_string()
    };
    resolve_path(&expanded)
}

fn make_dir(root: String, backend: Option<String>) -> ClaudeConfigDir {
    let projects_root = Path::new(&root).join("projects").to_string_lossy().to_string();
    ClaudeConfigDir { root, projects_root, backend }
}

static CACHED: Mutex<Option<Vec<ClaudeConfigDir>>> = Mutex::new(None);

/// Every Claude config dir on this machine: the default one first, then one per backend preset that names its own,
/// then whatever this process happens to be running under (so a session started with an ad-hoc `CLAUDE_CONFIG_DIR`
/// and no preset is still discoverable).
///
/// Deduped by resolved path, first mention winning — a preset pointing at the default dir doesn't turn default-dir
/// sessions into backend sessions. Cached: cctabs commands are one-shot, so config can't change underneath us.
pub fn list_claude_config_dirs() -> Vec<ClaudeConfigDir> {
    let mut cached = CACHED.lock().unwrap_or_else(|e| e.into_inner());
    if let Some(dirs) = cached.as_ref() {
        return dirs.clone();
    }
    let mut dirs: Vec<ClaudeConfigDir> = Vec::new();
    let mut add = |root: &str, backend: Option<&str>| {
        let key = expand_tilde(root);
        if !dirs.iter().any(|d| d.root == key) {
            dirs.push(make_dir(key, backend.map(String::from)));
        }
    };
    add(&default_config_root(), None);
    for (name, spec) in list_backend_specs() {
        if let Some(dir) = cctabs_core::backends::env_get(&spec.env, "CLAUDE_CONFIG_DIR").filter(|d| !d.is_empty()) {
            add(dir, Some(&name));
        }
    }
    if let Ok(dir) = std::env::var("CLAUDE_CONFIG_DIR") {
        if !dir.is_empty() {
            add(&dir, None);
        }
    }
    *cached = Some(dirs.clone());
    dirs
}

/// Drop the cache. For tests, which reconfigure the environment between cases.
pub fn reset_claude_config_dirs_cache() {
    *CACHED.lock().unwrap_or_else(|e| e.into_inner()) = None;
}

/// A discovery function's root argument: a single projects directory, an explicit list of config dirs, or every
/// config dir this machine knows about.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub enum ConfigDirScope {
    /// A bare projects root, e.g. "<tmp>/projects" — its parent is the config dir.
    Projects(String),
    Dirs(Vec<ClaudeConfigDir>),
    #[default]
    All,
}

pub fn scope_to_dirs(scope: &ConfigDirScope) -> Vec<ClaudeConfigDir> {
    match scope {
        ConfigDirScope::Dirs(d) => d.clone(),
        ConfigDirScope::Projects(p) => vec![ClaudeConfigDir {
            root: resolve_path(&Path::new(p).join("..").to_string_lossy()),
            projects_root: p.clone(),
            backend: None,
        }],
        ConfigDirScope::All => list_claude_config_dirs(),
    }
}

/// How a session should be relaunched, given where it was found. Both fields are absent for the default config dir,
/// which needs no env at all.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SessionOrigin {
    /// Preset naming this config dir, when one does.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub backend: Option<String>,
    /// The config dir itself, when it isn't the default one.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub config_dir: Option<String>,
}

pub fn origin_of(dir: &ClaudeConfigDir) -> SessionOrigin {
    if dir.root == default_config_root() && dir.backend.is_none() {
        return SessionOrigin::default();
    }
    SessionOrigin { backend: dir.backend.clone(), config_dir: Some(dir.root.clone()) }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn dir(root: &str, projects: &str, backend: Option<&str>) -> ClaudeConfigDir {
        ClaudeConfigDir { root: root.into(), projects_root: projects.into(), backend: backend.map(Into::into) }
    }

    #[cfg(not(windows))]
    #[test]
    fn treats_a_bare_projects_root_as_one_config_dir() {
        assert_eq!(
            scope_to_dirs(&ConfigDirScope::Projects("/tmp/fake/projects".into())),
            vec![dir("/tmp/fake", "/tmp/fake/projects", None)]
        );
    }

    #[test]
    fn passes_an_explicit_list_through() {
        let dirs = vec![dir("/a", "/a/projects", None), dir("/b", "/b/projects", Some("gapminder"))];
        assert_eq!(scope_to_dirs(&ConfigDirScope::Dirs(dirs.clone())), dirs);
    }

    #[test]
    fn defaults_to_the_machines_config_dirs_starting_with_dot_claude() {
        let dirs = scope_to_dirs(&ConfigDirScope::All);
        assert!(!dirs.is_empty());
        assert_eq!(
            dirs[0],
            ClaudeConfigDir {
                root: default_config_root(),
                projects_root: home_dir().join(".claude").join("projects").to_string_lossy().to_string(),
                backend: None,
            }
        );
    }

    #[test]
    fn reports_nothing_for_the_default_config_dir() {
        let root = default_config_root();
        assert_eq!(origin_of(&dir(&root, &format!("{root}/projects"), None)), SessionOrigin::default());
    }

    #[test]
    fn reports_the_backend_and_dir_for_a_preset_owned_config_dir() {
        assert_eq!(
            origin_of(&dir("/Users/x/.claude-gapminder", "/p", Some("gapminder"))),
            SessionOrigin { backend: Some("gapminder".into()), config_dir: Some("/Users/x/.claude-gapminder".into()) }
        );
    }

    #[test]
    fn reports_the_dir_even_when_no_preset_names_it() {
        assert_eq!(
            origin_of(&dir("/Users/x/.claude-adhoc", "/p", None)),
            SessionOrigin { backend: None, config_dir: Some("/Users/x/.claude-adhoc".into()) }
        );
    }

    #[cfg(not(windows))]
    #[test]
    fn resolve_path_folds_like_node() {
        assert_eq!(resolve_path("/a/b/../c/./d/"), "/a/c/d");
        assert_eq!(resolve_path("/.."), "/");
        assert_eq!(resolve_path("/tmp/fake/projects/.."), "/tmp/fake");
    }
}
