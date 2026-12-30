//! Port of `src/core/tabby-plugin-dir.ts`: where Tabby loads plugins from, and the plugin release cctabs installs.
//!
//! This lives in core rather than in the install command because `doctor` also tells people the path, and the two
//! used to disagree: doctor hardcoded the macOS location in its hint string, so on Windows it printed
//! `$HOME/Library/Application Support/tabby/plugins` — a directory that cannot exist there — while the install
//! command's own `pluginsDir()` already knew the right answer. One function, both callers.

use std::path::{Path, PathBuf};
use std::time::Duration;

use anyhow::{bail, Context, Result};
use base64::Engine as _;
use sha2::{Digest, Sha512};

use crate::core::config::home_dir;
use crate::core::terminal::run_captured;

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

/// The checksum npm publishes for that release (`npm view tabby-cctabs@<version> dist.integrity`). Change it with the
/// line above.
const TABBY_PLUGIN_SHA512: &str = "Z5xy2rVcoG77jnLFm7So8ZAe5ilDGGVEfvQYiYIYW4ygsglGyV+ES+ehUJhtMTQvi7uLabjAFrqn8D3aCJUebQ==";

fn plugin_name_and_version() -> (&'static str, &'static str) {
    TABBY_PLUGIN.split_once('@').expect("TABBY_PLUGIN is name@version")
}

fn plugin_archive_url() -> String {
    let (name, version) = plugin_name_and_version();
    format!("https://registry.npmjs.org/{name}/-/{name}-{version}.tgz")
}

/// Put the pinned plugin release in Tabby's plugins folder without npm: download it, check it against the checksum
/// above, unpack it where npm would have. Possible because the plugin's build has everything it needs in one file.
pub fn install_without_npm(plugins_dir: &Path) -> Result<()> {
    let modules = plugins_dir.join("node_modules");
    std::fs::create_dir_all(&modules)?;
    let archive = plugins_dir.join("tabby-cctabs.download");
    let url = plugin_archive_url();
    // curl comes with macOS and Windows; cctabs' own update check uses it too.
    let r = run_captured("curl", &["-fsSL", "--max-time", "90", "-o", &archive.to_string_lossy(), &url], None, Some(Duration::from_secs(100)));
    if r.status != Some(0) {
        let _ = std::fs::remove_file(&archive);
        bail!("the download of {url} failed: {}", r.error.unwrap_or_else(|| r.stderr.trim().to_string()));
    }
    let bytes = std::fs::read(&archive);
    let _ = std::fs::remove_file(&archive);
    install_archive(&bytes?, TABBY_PLUGIN_SHA512, plugins_dir)
}

fn install_archive(bytes: &[u8], sha512: &str, plugins_dir: &Path) -> Result<()> {
    if base64::engine::general_purpose::STANDARD.encode(Sha512::digest(bytes)) != sha512 {
        bail!("the downloaded plugin is not the published {TABBY_PLUGIN}");
    }
    let (name, version) = plugin_name_and_version();
    let modules = plugins_dir.join("node_modules");
    let fresh = modules.join(".tabby-cctabs-new");
    let _ = std::fs::remove_dir_all(&fresh);
    std::fs::create_dir_all(&fresh)?;
    tar::Archive::new(flate2::read::GzDecoder::new(bytes)).unpack(&fresh).context("unpacking the plugin")?;
    let target = modules.join(name);
    if target.exists() {
        std::fs::remove_dir_all(&target).context("replacing the old plugin")?;
    }
    std::fs::rename(fresh.join("package"), &target).context("putting the plugin in place")?;
    let _ = std::fs::remove_dir_all(&fresh);

    // Tabby installs its other plugins with npm, which deletes packages that package.json does not list.
    let file = plugins_dir.join("package.json");
    let mut v: serde_json::Value =
        std::fs::read_to_string(&file).ok().and_then(|t| serde_json::from_str(&t).ok()).unwrap_or_else(|| serde_json::json!({"private": true}));
    if let Some(o) = v.as_object_mut() {
        let deps = o.entry("dependencies").or_insert_with(|| serde_json::json!({}));
        if let Some(d) = deps.as_object_mut() {
            d.insert(name.into(), version.into());
        }
    }
    std::fs::write(&file, format!("{}\n", serde_json::to_string_pretty(&v)?))?;
    Ok(())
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

    fn archive(files: &[(&str, &str)]) -> (Vec<u8>, String) {
        let mut b = tar::Builder::new(flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::default()));
        for (name, text) in files {
            let mut h = tar::Header::new_ustar();
            h.set_size(text.len() as u64);
            h.set_mode(0o644);
            h.set_cksum();
            b.append_data(&mut h, name, text.as_bytes()).unwrap();
        }
        let bytes = b.into_inner().unwrap().finish().unwrap();
        let sum = base64::engine::general_purpose::STANDARD.encode(Sha512::digest(&bytes));
        (bytes, sum)
    }

    #[test]
    fn without_npm_the_plugin_lands_where_npm_puts_it_and_stays_listed() {
        let d = tempfile::tempdir().unwrap();
        let old = d.path().join("node_modules/tabby-cctabs");
        std::fs::create_dir_all(&old).unwrap();
        std::fs::write(old.join("stale.js"), "old").unwrap();
        std::fs::write(d.path().join("package.json"), r#"{"private":true,"dependencies":{"tabby-other":"1.0.0"}}"#).unwrap();
        let (bytes, sum) = archive(&[("package/package.json", "{}"), ("package/dist/index.js", "new")]);
        install_archive(&bytes, &sum, d.path()).unwrap();
        assert_eq!(std::fs::read_to_string(old.join("dist/index.js")).unwrap(), "new");
        assert!(!old.join("stale.js").exists());
        assert!(!d.path().join("node_modules/.tabby-cctabs-new").exists());
        let pkg: serde_json::Value = serde_json::from_str(&std::fs::read_to_string(d.path().join("package.json")).unwrap()).unwrap();
        assert_eq!(pkg["dependencies"]["tabby-other"], "1.0.0");
        assert_eq!(format!("tabby-cctabs@{}", pkg["dependencies"]["tabby-cctabs"].as_str().unwrap()), TABBY_PLUGIN);
    }

    #[test]
    fn a_download_that_is_not_the_published_release_is_refused_and_the_old_plugin_kept() {
        let d = tempfile::tempdir().unwrap();
        let old = d.path().join("node_modules/tabby-cctabs");
        std::fs::create_dir_all(&old).unwrap();
        let (bytes, _) = archive(&[("package/package.json", "{}")]);
        assert!(install_archive(&bytes, TABBY_PLUGIN_SHA512, d.path()).is_err());
        assert!(old.exists());
    }

    #[test]
    fn the_archive_is_the_pinned_release() {
        assert_eq!(plugin_archive_url(), format!("https://registry.npmjs.org/tabby-cctabs/-/{}.tgz", TABBY_PLUGIN.replace('@', "-")));
    }
}
