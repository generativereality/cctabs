//! **Claude accounts.** An account is its own Claude config folder, `~/.claude-<name>`, signed in once with Claude
//! Code's normal login. Claude Code keys its keychain entry by that folder, so a login there does not touch the
//! person's own, and the two run side by side.
//!
//! Ported from cctabs `src/core/account.ts` (`accountNameProblem`, `defaultAccountConfigDir`, `RESERVED`) and the
//! monorepo's `core-lib/src/services/session_hosts.rs` (`account_name_ok`, `account_dir`, `account_signed_in`,
//! `accounts_in`). Everything here takes the home folder as an argument, so it is pure but for the reads it names.

use std::path::{Path, PathBuf};

use serde::Serialize;

/// The person's own account: no `CLAUDE_CONFIG_DIR`, or `~/.claude`.
pub const DEFAULT_ACCOUNT: &str = "default";

/// Names an account must not take: the builtin preset names in cctabs. Kept short on purpose.
pub const RESERVED: [&str; 2] = ["anthropic", "default"];

/// **What is wrong with `name` as an account name**, in cctabs' words; `None` when it is fine.
///
/// The rule: lower-case letters, digits and dashes, starting with a letter or digit, 1 to 40 characters, and not a
/// reserved name. A name is a TOML table key in cctabs' config and part of a folder name.
pub fn account_name_problem(name: Option<&str>) -> Option<String> {
    let name = match name {
        None | Some("") => {
            return Some("An account name is required, e.g. `cctabs account add client-x`.".into())
        }
        Some(n) => n,
    };
    let shape = name.len() <= 40
        && name
            .chars()
            .next()
            .is_some_and(|c| c.is_ascii_lowercase() || c.is_ascii_digit())
        && name
            .chars()
            .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '-');
    if !shape {
        return Some(format!(
            "\"{name}\" can't be an account name: use lower-case letters, digits and dashes (e.g. client-x)."
        ));
    }
    if RESERVED.contains(&name) {
        return Some(format!(
            "\"{name}\" is the name of your own account's preset; pick another."
        ));
    }
    None
}

/// `true` when `name` is an account name ([`account_name_problem`] has nothing to say).
pub fn account_name_ok(name: &str) -> bool {
    account_name_problem(Some(name)).is_none()
}

/// **The account's own Claude config folder**: `<home>/.claude-<name>`. Unchecked; see [`account_dir`].
pub fn default_account_config_dir(home: &Path, name: &str) -> PathBuf {
    home.join(format!(".claude-{name}"))
}

/// [`default_account_config_dir`] for a valid account name only (`None` for `../x`, `Default`, …).
pub fn account_dir(home: &Path, name: &str) -> Option<PathBuf> {
    account_name_ok(name).then(|| default_account_config_dir(home, name))
}

/// **The file that holds an account's sign-in.**
///
/// Claude Code keeps its state file *inside* `CLAUDE_CONFIG_DIR` when that is set (`<dir>/.claude.json`), and
/// *beside* the default folder when it is not (`~/.claude.json`, never `~/.claude/.claude.json`). Measured on Claude
/// Code 2.1.346, 13 Dec 2026: `~/.claude.json` and `~/.claude-gapminder/.claude.json` exist, `~/.claude/.claude.json`
/// does not. `config_dir: None` (or `<home>/.claude`) is the person's own account.
pub fn state_file(home: &Path, config_dir: Option<&Path>) -> PathBuf {
    match config_dir {
        Some(d) if d != home.join(".claude") => d.join(".claude.json"),
        _ => home.join(".claude.json"),
    }
}

/// Whether an account is signed in, and as whom.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct SignIn {
    pub signed_in: bool,
    /// `oauthAccount.emailAddress`, when the file says.
    pub email: Option<String>,
    /// `oauthAccount.seatTier`, when the file says (`team_tier_1`, `unassigned`, …).
    pub seat_tier: Option<String>,
}

/// The seat tier Claude Code records for an account signed in to a team that gave it no Claude Code seat.
pub const SEAT_UNASSIGNED: &str = "unassigned";

impl SignIn {
    /// **Signed in, but its team gave it no Claude Code seat** (`oauthAccount.seatTier` is `unassigned`; measured 13
    /// Dec 2026 on an account its owner called inactive, beside a working team's `team_tier_1`). Nothing runs under
    /// it: list it, never offer it for a move, refuse a move to it.
    pub fn no_seat(&self) -> bool {
        self.signed_in && self.seat_tier.as_deref() == Some(SEAT_UNASSIGNED)
    }
}

/// **Whether the state file at `path` holds a sign-in**: an `oauthAccount` object. A UTF-8 byte-order mark is
/// skipped (PowerShell 5's `Set-Content -Encoding utf8` writes one, and Claude Code reads past it).
///
/// This reads the file, so it says "signed in" for a saved login the server no longer accepts; the pane phrases
/// ([`crate::pane::claude_reads_login_expired`]) tell that case apart.
pub fn signed_in_at(path: &Path) -> SignIn {
    let none = SignIn {
        signed_in: false,
        email: None,
        seat_tier: None,
    };
    let Ok(text) = std::fs::read_to_string(path) else {
        return none;
    };
    let text = text.strip_prefix('\u{feff}').unwrap_or(&text);
    let Ok(v) = serde_json::from_str::<serde_json::Value>(text) else {
        return none;
    };
    let Some(acct) = v.get("oauthAccount").filter(|a| a.is_object()) else {
        return none;
    };
    let email = acct
        .get("emailAddress")
        .and_then(|e| e.as_str())
        .filter(|e| !e.is_empty())
        .map(str::to_string);
    let seat_tier = acct
        .get("seatTier")
        .and_then(|t| t.as_str())
        .filter(|t| !t.is_empty())
        .map(str::to_string);
    SignIn {
        signed_in: true,
        email,
        seat_tier,
    }
}

/// [`signed_in_at`] for a config folder (`None`: the person's own).
pub fn account_signed_in(home: &Path, config_dir: Option<&Path>) -> SignIn {
    signed_in_at(&state_file(home, config_dir))
}

/// One Claude account this computer keeps besides the person's own.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Account {
    pub name: String,
    pub signed_in: bool,
    pub email: Option<String>,
    /// Signed in, but its team gave it no Claude Code seat ([`SignIn::no_seat`]): listed, never offered for a move.
    pub no_seat: bool,
}

/// **The accounts in `home`**: every `.claude-<name>` folder whose name is an account name, sorted by name.
pub fn accounts_in(home: &Path) -> Vec<Account> {
    let mut out: Vec<Account> = std::fs::read_dir(home)
        .map(|rd| {
            rd.flatten()
                .filter(|e| e.path().is_dir())
                .filter_map(|e| {
                    e.file_name()
                        .to_str()
                        .and_then(|n| n.strip_prefix(".claude-"))
                        .map(str::to_string)
                })
                .filter(|n| account_name_ok(n))
                .map(|name| {
                    let s =
                        signed_in_at(&home.join(format!(".claude-{name}")).join(".claude.json"));
                    Account {
                        name,
                        signed_in: s.signed_in,
                        no_seat: s.no_seat(),
                        email: s.email,
                    }
                })
                .collect()
        })
        .unwrap_or_default();
    out.sort_by(|a, b| a.name.cmp(&b.name));
    out
}

/// **The account a config folder is**: none, or `<home>/.claude`, is [`DEFAULT_ACCOUNT`]; `<home>/.claude-<name>` is
/// `<name>`; any other folder is its own last part (a `CLAUDE_CONFIG_DIR` somebody set by hand). Accepts `/` and `\`.
pub fn account_of(config_dir: Option<&str>, home: &str) -> String {
    let Some(dir) = config_dir
        .map(|d| d.trim().trim_end_matches(['/', '\\']))
        .filter(|d| !d.is_empty())
    else {
        return DEFAULT_ACCOUNT.to_string();
    };
    let home = home.trim_end_matches(['/', '\\']);
    let last = dir.rsplit(['/', '\\']).next().unwrap_or(dir);
    let parent = &dir[..dir.len() - last.len()];
    let in_home = parent.trim_end_matches(['/', '\\']) == home;
    match last.strip_prefix(".claude") {
        Some("") if in_home => DEFAULT_ACCOUNT.to_string(),
        Some(rest) if in_home && rest.starts_with('-') && rest.len() > 1 => rest[1..].to_string(),
        _ => last.to_string(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn an_account_name_follows_cctabs_rule() {
        // The cases in cctabs' src/core/account.test.ts and the monorepo's session_hosts tests.
        assert_eq!(account_name_problem(Some("client-x")), None);
        assert!(
            account_name_ok("gapfinder") && account_name_ok("client-x2") && account_name_ok("0x")
        );
        for bad in [
            "",
            "Client X",
            "Gapfinder",
            "a.b",
            "-x",
            "x/y",
            "a/b",
            "default",
            "anthropic",
            "x y",
            "../x",
        ] {
            assert!(!account_name_ok(bad), "{bad:?}");
        }
        assert!(account_name_problem(None).unwrap().contains("required"));
        assert!(account_name_problem(Some("anthropic"))
            .unwrap()
            .contains("your own account"));
        assert!(account_name_ok(&"a".repeat(40)) && !account_name_ok(&"a".repeat(41)));
    }

    #[test]
    fn an_accounts_folder_is_dot_claude_dash_name_in_home() {
        let home = Path::new("/Users/a");
        assert_eq!(
            account_dir(home, "gapfinder"),
            Some(PathBuf::from("/Users/a/.claude-gapfinder"))
        );
        assert_eq!(account_dir(home, "../x"), None);
        assert_eq!(
            default_account_config_dir(home, "x"),
            PathBuf::from("/Users/a/.claude-x")
        );
    }

    #[test]
    fn the_persons_own_sign_in_is_beside_the_folder_and_an_accounts_is_inside_it() {
        let home = Path::new("/Users/a");
        assert_eq!(
            state_file(home, None),
            PathBuf::from("/Users/a/.claude.json")
        );
        assert_eq!(
            state_file(home, Some(Path::new("/Users/a/.claude"))),
            PathBuf::from("/Users/a/.claude.json")
        );
        assert_eq!(
            state_file(home, Some(Path::new("/Users/a/.claude-dal"))),
            PathBuf::from("/Users/a/.claude-dal/.claude.json")
        );
    }

    #[test]
    fn an_account_signed_in_in_its_folder_is_read_from_its_own_state_file() {
        let home = tempfile::tempdir().unwrap();
        let d = home.path().join(".claude-x");
        std::fs::create_dir_all(&d).unwrap();
        let s = |h: &Path| account_signed_in(h, Some(&d));
        assert_eq!(
            s(home.path()),
            SignIn {
                signed_in: false,
                email: None,
                seat_tier: None
            }
        );
        std::fs::write(d.join(".claude.json"), r#"{"numStartups":1}"#).unwrap();
        assert!(
            !s(home.path()).signed_in,
            "a folder that ran but never signed in"
        );
        std::fs::write(d.join(".claude.json"), r#"{"oauthAccount":{"id":"x"}}"#).unwrap();
        assert_eq!(
            s(home.path()),
            SignIn {
                signed_in: true,
                email: None,
                seat_tier: None
            }
        );
        std::fs::write(
            d.join(".claude.json"),
            "\u{feff}{\"oauthAccount\":{\"emailAddress\":\"x@example.com\"}}",
        )
        .unwrap();
        assert_eq!(
            s(home.path()).email.as_deref(),
            Some("x@example.com"),
            "a byte-order mark is skipped"
        );
        // The person's own: ~/.claude.json.
        std::fs::write(
            home.path().join(".claude.json"),
            r#"{"oauthAccount":{"emailAddress":"me@example.com"}}"#,
        )
        .unwrap();
        assert_eq!(
            account_signed_in(home.path(), None).email.as_deref(),
            Some("me@example.com")
        );
    }

    #[test]
    fn the_accounts_here_are_the_dot_claude_dash_folders_with_account_names() {
        let home = tempfile::tempdir().unwrap();
        let signed = home.path().join(".claude-gapfinder");
        std::fs::create_dir_all(&signed).unwrap();
        std::fs::write(
            signed.join(".claude.json"),
            r#"{"oauthAccount":{"emailAddress":"gap@example.com"}}"#,
        )
        .unwrap();
        std::fs::create_dir_all(home.path().join(".claude-client-x")).unwrap();
        let dal = home.path().join(".claude-dal");
        std::fs::create_dir_all(&dal).unwrap();
        std::fs::write(
            dal.join(".claude.json"),
            r#"{"oauthAccount":{"emailAddress":"dal@example.com","seatTier":"unassigned"}}"#,
        )
        .unwrap();
        std::fs::create_dir_all(home.path().join(".claude-Bad Name")).unwrap();
        std::fs::create_dir_all(home.path().join(".claude")).unwrap();
        std::fs::write(home.path().join(".claude-file"), "not a folder").unwrap();
        assert_eq!(
            accounts_in(home.path()),
            vec![
                Account {
                    name: "client-x".into(),
                    signed_in: false,
                    email: None,
                    no_seat: false
                },
                Account {
                    name: "dal".into(),
                    signed_in: true,
                    email: Some("dal@example.com".into()),
                    no_seat: true
                },
                Account {
                    name: "gapfinder".into(),
                    signed_in: true,
                    email: Some("gap@example.com".into()),
                    no_seat: false
                },
            ]
        );
    }

    #[test]
    fn an_account_whose_team_gave_it_no_seat_is_signed_in_but_has_no_seat() {
        // The two state files as measured on 13 Dec 2026: a team account with a seat, and one its owner called
        // inactive.
        let home = tempfile::tempdir().unwrap();
        let read = |json: &str| {
            let p = home.path().join("state.json");
            std::fs::write(&p, json).unwrap();
            signed_in_at(&p)
        };
        let seated =
            read(r#"{"oauthAccount":{"emailAddress":"a@example.org","seatTier":"team_tier_1"}}"#);
        assert_eq!(seated.seat_tier.as_deref(), Some("team_tier_1"));
        assert!(seated.signed_in && !seated.no_seat());
        let seatless =
            read(r#"{"oauthAccount":{"emailAddress":"d@example.com","seatTier":"unassigned"}}"#);
        assert!(seatless.signed_in && seatless.no_seat());
        let personal = read(r#"{"oauthAccount":{"emailAddress":"me@example.com"}}"#);
        assert!(!personal.no_seat(), "no seatTier (a personal plan): runs");
    }

    #[test]
    fn the_account_is_the_config_folder_as_cctabs_names_it() {
        assert_eq!(account_of(None, "/Users/a"), DEFAULT_ACCOUNT);
        assert_eq!(account_of(Some(""), "/Users/a"), DEFAULT_ACCOUNT);
        assert_eq!(
            account_of(Some("/Users/a/.claude"), "/Users/a"),
            DEFAULT_ACCOUNT
        );
        assert_eq!(
            account_of(Some("/Users/a/.claude-gapminder/"), "/Users/a"),
            "gapminder"
        );
        assert_eq!(
            account_of(Some("C:\\Users\\a\\.claude-dal"), "C:\\Users\\a"),
            "dal"
        );
        assert_eq!(
            account_of(Some("/elsewhere/claude-work"), "/Users/a"),
            "claude-work"
        );
        assert_eq!(
            account_of(Some("/Users/a/.claude-"), "/Users/a"),
            ".claude-"
        );
    }
}
