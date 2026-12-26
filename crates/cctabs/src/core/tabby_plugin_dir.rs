//! Port of `src/core/tabby-plugin-dir.ts`: where Tabby loads plugins from, and the plugin release cctabs installs.
//!
//! This lives in core rather than in the install command because `doctor` also tells people the path, and the two
//! used to disagree: doctor hardcoded the macOS location in its hint string, so on Windows it printed
//! `$HOME/Library/Application Support/tabby/plugins` — a directory that cannot exist there — while the install
//! command's own `pluginsDir()` already knew the right answer. One function, both callers.

use std::path::PathBuf;

use anyhow::{bail, Result};

use crate::core::config::home_dir;

/// Where Tabby loads plugins from, per platform.
pub fn tabby_plugins_dir() -> Result<PathBuf> {
    if cfg!(target_os = "macos") {
        return Ok(home_dir().join("Library").join("Application Support").join("tabby").join("plugins"));
    }
    if cfg!(target_os = "linux") {
        let xdg = std::env::var_os("XDG_CONFIG_HOME").map(PathBuf::from).unwrap_or_else(|| home_dir().join(".config"));
        return Ok(xdg.join("tabby").join("plugins"));
    }
    if cfg!(windows) {
        let app = std::env::var_os("APPDATA").map(PathBuf::from).unwrap_or_else(|| home_dir().join("AppData").join("Roaming"));
        return Ok(app.join("tabby").join("plugins"));
    }
    bail!("unsupported platform: {}", std::env::consts::OS)
}

/// The Tabby plugin release this CLI installs. Pinned, never the latest: the plugin runs inside Tabby with the
/// user's full rights, so a new release is taken on deliberately, by changing this line.
pub const TABBY_PLUGIN: &str = "tabby-cctabs@0.2.2";

/// The by-hand install line for this platform, for when the automated path is unavailable. `--legacy-peer-deps` is
/// required: the plugin's peer deps (`tabby-core`, `@angular/*`, …) live inside Tabby itself, not on npm.
pub fn manual_install_snippet() -> Result<String> {
    let dir = tabby_plugins_dir()?.to_string_lossy().into_owned();
    Ok(if cfg!(windows) {
        format!("npm install --legacy-peer-deps --prefix \"{dir}\" {TABBY_PLUGIN}")
    } else {
        let home = home_dir().to_string_lossy().into_owned();
        format!("npm install --legacy-peer-deps --prefix \"{}\" {TABBY_PLUGIN}", dir.replacen(&home, "$HOME", 1))
    })
}

/// From `tabby-plugin-pin.test.ts`. The plugin pin lives in code, but the skill's install reference spells the same
/// version out by hand — for the agent following it manually, who never sees TABBY_PLUGIN. Bumping the constant
/// without the doc would leave the skill telling every agent to install the release the CLI just moved off. Nothing
/// would fail, which is the same reason PLUGIN_VERSION drifted twice; hence a test.
#[cfg(test)]
mod tests {
    use super::*;
    use regex::Regex;

    #[test]
    fn the_pin_is_an_exact_version_never_a_range_or_a_tag() {
        assert!(Regex::new(r"^tabby-cctabs@\d+\.\d+\.\d+$").unwrap().is_match(TABBY_PLUGIN));
    }

    #[test]
    fn the_pin_is_the_version_the_skill_install_reference_tells_agents_to_install() {
        let path = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../../skills/cctabs/references/install.md");
        let doc = std::fs::read_to_string(path).unwrap();
        let re = Regex::new(r#"tabby-cctabs(@[^\s`"']*)?"#).unwrap();
        let mentions: Vec<&str> = re
            .find_iter(&doc)
            .filter(|m| {
                let line_start = doc[..m.start()].rfind('\n').unwrap_or(0);
                doc[line_start..m.start()].contains("npm install")
            })
            .map(|m| m.as_str())
            .collect();
        assert!(!mentions.is_empty());
        for m in mentions {
            assert_eq!(m, TABBY_PLUGIN);
        }
    }

    #[test]
    fn the_snippet_names_the_pinned_release() {
        assert!(manual_install_snippet().unwrap().ends_with(TABBY_PLUGIN));
    }
}
