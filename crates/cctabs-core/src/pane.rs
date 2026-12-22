//! **What a Claude Code pane says**: signed out, a usage or weekly limit (and when it lifts), the limit menu's wait
//! row, and the questions Claude Code asks when a conversation was moved to another account.
//!
//! Each phrase stays next to a test holding
//! the pane text it was read off. The rule they live under: **a missed detection costs a vaguer message; a false one
//! tells somebody to sign in when they are signed in**, so every phrase must be unambiguous on its own.
//!
//! [`parse_reset_time`] takes the current local wall-clock time as an argument, so it is testable at any date;
//! [`claude_read_limit_now`] reads the clock itself.

use chrono::{Datelike, NaiveDateTime};

/// **`s` without terminal escapes.** CSI and OSC sequences go; a cursor move stands for whitespace and leaves
/// whitespace (Windows' ConPTY draws a run of spaces as `ESC[nC` and a new line as a cursor position).
pub fn strip_ansi(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    let mut chars = s.chars().peekable();
    while let Some(c) = chars.next() {
        if c != '\x1b' {
            out.push(c);
            continue;
        }
        match chars.peek() {
            Some('[') => {
                chars.next();
                let mut params = String::new();
                for c in chars.by_ref() {
                    if ('@'..='~').contains(&c) {
                        match c {
                            'C' => {
                                let n = params.parse::<usize>().unwrap_or(1).clamp(1, 200);
                                out.extend(std::iter::repeat_n(' ', n));
                            }
                            'G' => out.push(' '),
                            'A' | 'B' | 'E' | 'F' | 'H' | 'f' | 'd' => out.push('\n'),
                            _ => {}
                        }
                        break;
                    }
                    params.push(c);
                }
            }
            Some(']') => {
                chars.next();
                while let Some(c) = chars.next() {
                    if c == '\u{7}' {
                        break;
                    }
                    if c == '\x1b' && chars.peek() == Some(&'\\') {
                        chars.next();
                        break;
                    }
                }
            }
            _ => {
                chars.next();
            }
        }
    }
    out
}

/// **Claude Code says it is not signed in, or its sign-in no longer works.**
pub fn claude_reads_signed_out(text: &str) -> bool {
    let p = text.to_lowercase();
    p.contains("select login method")
        || p.contains("please run /login")
        // A running-but-signed-out session's status line (Claude Code 2.1.260, Windows, 2026-09-04):
        // `Not logged in - Run /login`, with no "please".
        || p.contains("not logged in")
        || p.contains("invalid api key")
        || p.contains("not authenticated")
        || p.contains("authentication_error")
        // An expired or revoked login. Specific phrases only: panes discuss other services' expired sessions.
        || p.contains("oauth token has expired")
        || p.contains("oauth token revoked")
        || p.contains("token has been revoked")
        || p.contains("login interrupted")
        // Claude Code 2.1.x, 2026-10-18: `Failed to authenticate: OAuth session expired and could not be refreshed`.
        || p.contains("oauth session expired")
}

/// **A saved login the server no longer accepts**: `oauthAccount` is still on disk, so a file read says signed in.
pub fn claude_reads_login_expired(text: &str) -> bool {
    let p = text.to_lowercase();
    p.contains("oauth session expired") || p.contains("oauth token has expired")
}

/// A session parked on a usage limit.
#[derive(Debug, Clone, PartialEq)]
pub struct LimitNotice {
    /// The matched line, without the `⎿`/`⚠` it was drawn with.
    pub message: String,
    /// When it lifts, as local wall-clock time, if the message says. `None` is a real state (a limit whose end is not
    /// known) and must never be rounded to *now*.
    pub resets_at: Option<NaiveDateTime>,
}

/// **Claude Code's usage-limit line**, the newest of the last 40 rows. Three one-line shapes, measured 13 Dec 2026
/// (Claude Code 2.1.346): `⎿  You've hit your weekly limit · resets Dec 14 at 12pm (Europe/Helsinki)`, the same line
/// under the `/rate-limit-options` menu, and `⚠ Usage limit reached · limit resets Dec 14 at 12pm` once *Wait here*
/// was picked. A fourth, on a Team seat (Claude Code 2.1.353, 21 Dec 2026), splits it over two lines, neither of which
/// has both halves: `⎿  You've hit your individual spend limit · run /usage-credits to raise it, or visit …` and,
/// below it, `Your weekly limit resets Dec 24 at 4am (Europe/Helsinki)`; the message is then both, joined with ` · `.
/// `now` is the local wall-clock time.
pub fn claude_read_limit(pane: &str, now: NaiveDateTime) -> Option<LimitNotice> {
    let clean = |l: &str| l.trim().trim_start_matches(['⎿', '⚠']).trim().to_string();
    let rows: Vec<&str> = pane.lines().collect();
    let first = rows.len().saturating_sub(40);
    let message = (first..rows.len()).rev().find_map(|i| {
        let ll = rows[i].to_lowercase();
        let hit = ll.contains("hit your")
            || ll.contains("reached your")
            || ll.contains("usage limit reached");
        if !hit || !ll.contains("limit") {
            return None;
        }
        if ll.contains("reset") {
            return Some(clean(rows[i]));
        }
        // The two-line shape: the reset follows within a few rows (the first line can wrap at its address), before a
        // blank row or the menu.
        rows[i + 1..]
            .iter()
            .take(3)
            .take_while(|l| !l.trim().is_empty() && !l.contains("What do you want to do?"))
            .find(|l| {
                let l = l.to_lowercase();
                l.contains("limit") && l.contains("reset")
            })
            .map(|r| format!("{} · {}", clean(rows[i]), clean(r)))
    })?;
    let resets_at = parse_reset_time(&message, now);
    Some(LimitNotice { message, resets_at })
}

/// [`claude_read_limit`] at this computer's local time now.
pub fn claude_read_limit_now(pane: &str) -> Option<LimitNotice> {
    claude_read_limit(pane, chrono::Local::now().naive_local())
}

/// **When a limit lifts**, from `… resets 8:50pm …` or `… resets Dec 14 at 12pm …` (that day; a date more than a day
/// behind `now` is next year's). A time with no day belongs to a 5-hour window, so it is never more than 5 hours
/// ahead: 1am read at 11pm is tomorrow's, but 12pm read at 12:05pm has just passed and stays today's (the old line is
/// still on screen right after the reset), never tomorrow's, and 8:50pm read at 12:30am is last night's. A time behind
/// `now` means the limit has lifted.
pub fn parse_reset_time(msg: &str, now: NaiveDateTime) -> Option<NaiveDateTime> {
    let lower = msg.to_lowercase();
    let idx = lower.find("reset")?;
    let tok = lower[idx..]
        .split_whitespace()
        .skip(1)
        .find(|t| t.ends_with("am") || t.ends_with("pm"))?
        .to_string();
    let (pm, hm) = match tok.strip_suffix("pm") {
        Some(s) => (true, s),
        None => (false, tok.strip_suffix("am")?),
    };
    let mut it = hm.split(':');
    let h: u32 = it.next()?.parse().ok()?;
    let m: u32 = it.next().unwrap_or("0").parse().ok()?;
    let h24 = (h % 12) + if pm { 12 } else { 0 };
    // ⛔ A weekly limit names its day: read as "the next 12pm" it was a day early.
    if let Some((month, day)) = month_day_before(&lower[idx..], &tok) {
        let this_year =
            chrono::NaiveDate::from_ymd_opt(now.year(), month, day)?.and_hms_opt(h24, m, 0)?;
        return if this_year < now - chrono::Duration::days(1) {
            chrono::NaiveDate::from_ymd_opt(now.year() + 1, month, day)?.and_hms_opt(h24, m, 0)
        } else {
            Some(this_year)
        };
    }
    // Yesterday's, today's or tomorrow's: the one up to 6 hours ahead (an hour's slack over the window for a rounded
    // time), else the newest one already behind `now`.
    let today = now.date().and_hms_opt(h24, m, 0)?;
    let days = [-1, 0, 1].map(|d| today + chrono::Duration::days(d));
    days.iter()
        .find(|t| **t >= now && **t - now <= chrono::Duration::hours(6))
        .or_else(|| days.iter().rev().find(|t| **t <= now))
        .copied()
}

/// `dec 14 at 12pm` → (12, 14): an English month name (or its first three letters) and a day, between "reset" and the
/// time token.
fn month_day_before(from_reset: &str, time_tok: &str) -> Option<(u32, u32)> {
    const MONTHS: [&str; 12] = [
        "jan", "feb", "mar", "apr", "may", "jun", "jul", "aug", "sep", "oct", "nov", "dec",
    ];
    let before = &from_reset[..from_reset.find(time_tok)?];
    let words: Vec<&str> = before.split_whitespace().collect();
    words.windows(2).find_map(|w| {
        let m = w[0].trim_matches(|c: char| !c.is_alphabetic());
        let month = MONTHS.iter().position(|p| {
            m.len() >= 3 && p.starts_with(&m[..3]) && (m.len() == 3 || m.starts_with(p))
        })?;
        let d: u32 = w[1]
            .trim_end_matches(|c: char| !c.is_ascii_digit())
            .parse()
            .ok()?;
        (1..=31).contains(&d).then_some((month as u32 + 1, d))
    })
}

/// **The words a limit message uses for when it lifts, verbatim**: `8:50pm (Europe/Helsinki)` from Claude's
/// `… · resets 8:50pm (Europe/Helsinki)`, `Oct 20th, 2026 1:29 AM` from Codex's `… or try again at Oct 20th, 2026
/// 1:29 AM.` `None` when the message names no time.
pub fn limit_reset_words(message: &str) -> Option<String> {
    let lower = message.to_lowercase();
    let at = ["try again at ", "resets at ", "resets "]
        .iter()
        .find_map(|k| lower.find(k).map(|i| i + k.len()))?;
    let rest = &message[at..];
    let end = rest.find(['·', '\n', '|']).unwrap_or(rest.len());
    let words = rest[..end].trim().trim_end_matches('.').trim();
    (!words.is_empty() && words.chars().any(|c| c.is_ascii_digit())).then(|| words.to_string())
}

/// *"Continuing automatically at Dec 14 at 12pm · esc to cancel"*: Claude Code waits out the limit itself.
pub fn claude_waits_out_limit(pane: &str) -> bool {
    let pane = strip_ansi(pane);
    pane.lines()
        .rev()
        .take(15)
        .any(|l| l.to_lowercase().contains("continuing automatically at"))
}

/// **The digit of the limit menu's *Wait here, then continue automatically* row**, read off the pane, never a fixed
/// position. ⛔ A row that names credits, funds, buying or an upgrade is never the answer, whatever its other words.
pub fn claude_limit_wait_key(pane: &str) -> Option<String> {
    let pane = strip_ansi(pane);
    let rows: Vec<&str> = pane.lines().rev().take(15).collect();
    if !rows.iter().any(|l| l.contains("What do you want to do?")) {
        return None;
    }
    rows.iter().find_map(|l| {
        let t = l.trim_start().trim_start_matches('❯').trim_start();
        let (digit, rest) = t.split_once(". ")?;
        let lower = rest.to_lowercase();
        let buys = [
            "credit",
            "purchase",
            "buy",
            "upgrade",
            "extra usage",
            "overage",
            "fund",
        ]
        .iter()
        .any(|w| lower.contains(w));
        (digit.len() == 1
            && digit.chars().all(|c| c.is_ascii_digit())
            && !buys
            && lower.starts_with("wait here")
            && lower.contains("continue automatically"))
        .then(|| digit.to_string())
    })
}

/// **The row to pick on Claude Code's questions when a conversation moved to another account**: *This session
/// belongs to another account* (Exit / Change login / Copy to <account> and continue; the default is Exit) gets the
/// copy row (`"and continue"`, matched as a substring), and *Continuing this conversation in a new account shares its
/// history …* (Continue / Go Back; the default is Go Back) gets `"Continue"` (the row that reads exactly that).
/// Measured on Claude Code 2.1.346 and 2.1.355, December 2026. `None` for any other pane. Compared without
/// whitespace, because a narrow pane wraps both questions and a long account name wraps the copy row.
pub fn claude_account_move_choice(pane: &str) -> Option<&'static str> {
    // Blank rows don't count: a terminal's screen has empty rows below a short conversation.
    let tail: Vec<&str> = pane
        .lines()
        .rev()
        .filter(|l| !l.trim().is_empty())
        .take(24)
        .collect();
    let flat: String = tail
        .into_iter()
        .rev()
        .flat_map(str::chars)
        .filter(|c| !c.is_whitespace())
        .collect();
    let has = |s: &str| flat.contains(s);
    if has("inanewaccountsharesitshistory") && has("GoBack") {
        Some("Continue")
    } else if has("Thissessionbelongstoanotheraccount") && has("andcontinue") {
        Some("and continue")
    } else {
        None
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use chrono::{NaiveDate, Timelike};

    fn at(y: i32, mo: u32, d: u32, h: u32, mi: u32) -> NaiveDateTime {
        NaiveDate::from_ymd_opt(y, mo, d)
            .unwrap()
            .and_hms_opt(h, mi, 0)
            .unwrap()
    }

    /// Claude Code 2.1.260 under psmux, Windows VM, 2026-09-04: a session with no credentials.
    const RUNNING_BUT_SIGNED_OUT: &str = "\
 |###|#   Claude Code v2.1.260
|####|  Opus 5 (1M context) - API Usage Billing
  ||    C:\\work
--------------------------------------------------------------------------------
>
--------------------------------------------------------------------------------
  manual mode on - ? for shortcuts - <- for agents          Not logged in - Run /login
";

    /// Claude Code v2.1.225 started in tmux with an empty `HOME`.
    const LOGIN_MENU: &str = "\
 Claude Code can be used with your Claude subscription or billed based on API usage through your Console account.
 Select login method:
 ❯ 1. Claude account with subscription · Pro, Max, Team, or Enterprise
   2. Anthropic Console account · API usage billing
   3. 3rd-party platform · Amazon Bedrock, Microsoft Foundry, or Vertex AI";

    /// Captured the same way; it comes BEFORE the login menu.
    const THEME_PICKER: &str = "\
 Let's get started.
 Choose the text style that looks best with your terminal
 To change this later, run /theme
   1. Auto (match terminal)
 ❯ 2. Dark mode ✔";

    /// The one-shot form, byte-exact; it arrives on stdout.
    const ONE_SHOT_STDOUT: &str = "Not logged in · Please run /login";

    #[test]
    fn signed_out_panes_are_recognised() {
        assert!(claude_reads_signed_out(RUNNING_BUT_SIGNED_OUT));
        assert!(claude_reads_signed_out(LOGIN_MENU));
        assert!(claude_reads_signed_out(ONE_SHOT_STDOUT));
        assert!(claude_reads_signed_out(&format!("{ONE_SHOT_STDOUT}\n")));
    }

    #[test]
    fn an_expired_login_is_recognised_and_a_bank_session_is_not() {
        for pane in [
            "API Error: 401 OAuth token has expired. Please obtain a new token or refresh your existing token.",
            "Login interrupted",
            "Failed to authenticate: OAuth session expired and could not be refreshed",
        ] {
            assert!(claude_reads_signed_out(pane), "missed: {pane}");
        }
        assert!(!claude_reads_signed_out(
            "Revolut says your session has expired — sign in again in Chrome?"
        ));
        let expired = "Failed to authenticate: OAuth session expired and could not be refreshed";
        assert!(claude_reads_login_expired(expired));
        assert!(!claude_reads_login_expired(ONE_SHOT_STDOUT));
        assert!(!claude_reads_login_expired(
            "Revolut says your session has expired — sign in again in Chrome?"
        ));
    }

    #[test]
    fn ordinary_output_the_theme_picker_and_a_limit_are_not_signed_out() {
        for pane in [
            "● Reading notes/2026-07/run.md",
            "I have signed in to the bank portal and downloaded the statement.",
            "Running /model is one way to reconfigure this later.",
            "Wrote the author line into accountant.md and carried on",
            THEME_PICKER,
            "You've hit your usage limit · resets 8:50pm (Europe/Helsinki)",
            "",
        ] {
            assert!(!claude_reads_signed_out(pane), "false positive on: {pane}");
        }
    }

    /// Read off parked sessions, 13 Dec 2026 (Claude Code 2.1.346).
    const WEEKLY_LINE: &str = "  This lets the runner detect that the job finished.\n  \
        ⎿  You've hit your weekly limit · resets Dec 14 at 12pm (Europe/Helsinki)\n     \
        /usage-credits to finish what you’re working on.\n\
        ────────────────────────────────────────\n❯ \n";
    const WEEKLY_MENU: &str = "  ⎿  You've hit your weekly limit · resets Dec 14 at 12pm (Europe/Helsinki)\n\
        ❯ /rate-limit-options\n────────────────────────────────────────\n  What do you want to do?\n  \
        ❯ 1. Stop and wait for limit to reset\n    2. Wait here, then continue automatically at Dec 14 at 12pm\n    \
        3. Switch to usage credits\n  enter to confirm · esc to cancel\n";
    const WEEKLY_WAITING: &str = "❯ /rate-limit-options\n  ⎿  Claude Code will continue automatically at Dec 14 at 12pm. \
        Keep this\n     session open; it may still pause for permission prompts.\n────────\n❯ \n────────\n  \
        ⚠ Usage limit reached · limit resets Dec 14 at 12pm\n    Continuing automatically at Dec 14 at 12pm · esc to \
        cancel ·\n    /usage-credits to continue now\n  ⏵⏵ auto mode on (shift+tab to cycle) · ← 1 agent\n";

    #[test]
    fn a_weekly_limit_is_read_in_all_three_shapes_with_its_day() {
        let now = at(2026, 12, 13, 18, 0);
        for pane in [WEEKLY_LINE, WEEKLY_MENU, WEEKLY_WAITING] {
            let n =
                claude_read_limit(pane, now).unwrap_or_else(|| panic!("no limit read in {pane}"));
            assert_eq!(n.resets_at, Some(at(2026, 12, 14, 12, 0)), "{}", n.message);
            assert!(
                !n.message.starts_with('⎿') && !n.message.starts_with('⚠'),
                "{}",
                n.message
            );
        }
    }

    #[test]
    fn the_limit_menu_is_answered_with_its_wait_row_and_never_credits() {
        assert_eq!(claude_limit_wait_key(WEEKLY_MENU).as_deref(), Some("2"));
        assert_eq!(claude_limit_wait_key(WEEKLY_LINE), None, "no menu up");
        assert_eq!(
            claude_limit_wait_key(WEEKLY_WAITING),
            None,
            "already waiting"
        );
        let moved = WEEKLY_MENU
            .replace(
                "1. Stop and wait for limit to reset",
                "1. Switch to usage credits",
            )
            .replace(
                "3. Switch to usage credits",
                "3. Stop and wait for limit to reset",
            )
            .replace("2. Wait here", "4. Wait here");
        assert_eq!(claude_limit_wait_key(&moved).as_deref(), Some("4"));
        let paid = WEEKLY_MENU.replace(
            "2. Wait here, then continue automatically",
            "2. Wait here, then continue automatically with extra usage",
        );
        assert_eq!(claude_limit_wait_key(&paid), None);
    }

    #[test]
    fn a_session_waiting_out_its_limit_is_left_alone() {
        assert!(claude_waits_out_limit(WEEKLY_WAITING));
        assert!(!claude_waits_out_limit(WEEKLY_LINE) && !claude_waits_out_limit(WEEKLY_MENU));
    }

    #[test]
    fn a_dated_reset_in_january_read_in_december_is_next_years() {
        assert_eq!(
            parse_reset_time("resets Jan 2 at 9am", at(2026, 12, 13, 18, 0)),
            Some(at(2027, 1, 2, 9, 0))
        );
        // Read the evening after it passed (within a day): still this year's.
        assert_eq!(
            parse_reset_time("resets Dec 14 at 12pm", at(2026, 12, 14, 20, 0)),
            Some(at(2026, 12, 14, 12, 0))
        );
    }

    #[test]
    fn the_limit_line_is_read_with_its_reset_time_and_a_passed_time_stays_today() {
        let pane = "● Working…\nYou've hit your usage limit · resets 8:50pm (Europe/Helsinki)\n";
        let n = claude_read_limit(pane, at(2026, 12, 13, 18, 0)).expect("limit not read");
        assert!(n.message.contains("hit your usage limit"));
        assert_eq!(n.resets_at, Some(at(2026, 12, 13, 20, 50)));
        // Right after the reset the old line is still on screen: it has passed, it is not tomorrow's (a session
        // re-armed on it waited 24 h, 21 Dec 2026).
        assert_eq!(
            claude_read_limit(pane, at(2026, 12, 13, 21, 0))
                .unwrap()
                .resets_at,
            Some(at(2026, 12, 13, 20, 50))
        );
        // At the real clock too: an 8:50pm at most 6 hours ahead, or less than a day behind.
        let now = chrono::Local::now().naive_local();
        let r = claude_read_limit_now(pane).unwrap().resets_at.unwrap();
        assert_eq!((r.hour(), r.minute()), (20, 50));
        assert!(r - now <= chrono::Duration::hours(6) && now - r < chrono::Duration::days(1));
        // After midnight the old line is last night's, not tonight's 20 hours on.
        assert_eq!(
            claude_read_limit(pane, at(2026, 12, 14, 0, 30))
                .unwrap()
                .resets_at,
            Some(at(2026, 12, 13, 20, 50))
        );
    }

    #[test]
    fn a_time_only_reset_is_at_most_six_hours_ahead() {
        // Across midnight: 1am read at 11pm is tomorrow's.
        assert_eq!(
            parse_reset_time("resets 1am", at(2026, 12, 13, 23, 0)),
            Some(at(2026, 12, 14, 1, 0))
        );
        // The 5-hour window's last minutes, read the minute after: passed, today.
        assert_eq!(
            parse_reset_time("· resets 12pm", at(2026, 12, 21, 12, 1)),
            Some(at(2026, 12, 21, 12, 0))
        );
        // Read at the very minute it names: that minute, not 24 h on.
        assert_eq!(
            parse_reset_time("resets 12pm", at(2026, 12, 21, 12, 0)),
            Some(at(2026, 12, 21, 12, 0))
        );
        // Ahead today, the ordinary case.
        assert_eq!(
            parse_reset_time("resets 3:30pm", at(2026, 12, 21, 11, 0)),
            Some(at(2026, 12, 21, 15, 30))
        );
    }

    /// A Team seat at 100% of its week, Claude Code 2.1.353, 21 Dec 2026.
    const TEAM_SPEND_MENU: &str = "  ⎿  You've hit your individual spend limit · run /usage-credits to raise it, or visit \
        https://claude.ai/admin-settings/usage\n     Your weekly limit resets Dec 24 at 4am (Europe/Helsinki)\n  \
        What do you want to do?\n  ❯ 1. Stop and wait for limit to reset\n    2. Wait here, then continue \
        automatically at Dec 24 at 4am\n    3. Add funds to continue with usage credits\n";

    #[test]
    fn a_team_seats_two_line_spend_limit_is_read_with_its_day() {
        let n =
            claude_read_limit(TEAM_SPEND_MENU, at(2026, 12, 21, 17, 0)).expect("limit not read");
        assert_eq!(n.resets_at, Some(at(2026, 12, 24, 4, 0)), "{}", n.message);
        assert!(
            n.message
                .starts_with("You've hit your individual spend limit"),
            "{}",
            n.message
        );
        assert_eq!(
            limit_reset_words(&n.message).as_deref(),
            Some("Dec 24 at 4am (Europe/Helsinki)")
        );
        // The address wrapped onto a row of its own in a narrow pane.
        let wrapped = TEAM_SPEND_MENU.replace(" https://", "\n     https://");
        let n =
            claude_read_limit(&wrapped, at(2026, 12, 21, 17, 0)).expect("wrapped limit not read");
        assert_eq!(n.resets_at, Some(at(2026, 12, 24, 4, 0)), "{}", n.message);
        // The hit line alone, its reset line gone past a blank row, is not read: as before, a limit names its reset.
        let alone = "  ⎿  You've hit your individual spend limit · run /usage-credits to raise it\n\n  later\n";
        assert!(claude_read_limit(alone, at(2026, 12, 21, 17, 0)).is_none());
        assert_eq!(claude_limit_wait_key(TEAM_SPEND_MENU).as_deref(), Some("2"));
        let funded = TEAM_SPEND_MENU.replace(
            "2. Wait here, then continue automatically",
            "2. Wait here, then continue automatically after adding funds",
        );
        assert_eq!(claude_limit_wait_key(&funded), None);
    }

    #[test]
    fn an_unparseable_reset_is_none_and_not_now() {
        let n = claude_read_limit(
            "You've reached your session limit — it will reset soon",
            at(2026, 1, 1, 0, 0),
        )
        .unwrap();
        assert_eq!(n.resets_at, None);
    }

    #[test]
    fn an_ordinary_pane_shows_no_limit_and_the_newest_limit_line_wins() {
        let now = at(2026, 12, 13, 12, 0);
        assert!(claude_read_limit("● Reading a file\n● Editing another\n", now).is_none());
        assert!(claude_read_limit(LOGIN_MENU, now).is_none());
        let pane = "You've hit your usage limit · resets 3:00am\n● lots of work\nYou've hit your usage limit · resets 8:50pm\n";
        assert!(claude_read_limit(pane, now)
            .unwrap()
            .message
            .contains("8:50pm"));
    }

    #[test]
    fn a_limit_message_gives_its_reset_words_verbatim() {
        let codex = "ERROR: You\u{2019}ve hit your usage limit. Upgrade to Pro (https://chatgpt.com/explore/pro), visit \
                     https://chatgpt.com/settings/usage to purchase more credits or try again at Oct 20th, 2026 1:29 AM.";
        assert_eq!(
            limit_reset_words(codex).as_deref(),
            Some("Oct 20th, 2026 1:29 AM")
        );
        let claude = "You've hit your usage limit \u{b7} resets 8:50pm (Europe/Helsinki)";
        assert_eq!(
            limit_reset_words(claude).as_deref(),
            Some("8:50pm (Europe/Helsinki)")
        );
        assert_eq!(limit_reset_words("You've hit your usage limit."), None);
    }

    /// The two questions as Claude Code 2.1.346 drew them for a session moved to another account, 13 Dec 2026.
    const BELONGS: &str = "  This session belongs to another account\n  Started as    another account\n  Logged in as  someone@example.org (Example)\n  \u{276f} Exit Claude Code\n    Change login\n    Copy to someone@example.org (Example) and continue\n  enter to confirm \u{b7} esc to exit\n";
    const SHARES: &str = "  Copy this session to someone@example.org (Example)?\n  Continuing this conversation in a new account shares its history, including\n  the files that Claude read, with that account.\n    Continue\n  \u{276f} Go Back\n  enter to confirm \u{b7} esc to cancel\n";

    #[test]
    fn a_moved_conversation_is_copied_and_continued_never_exited() {
        assert_eq!(claude_account_move_choice(BELONGS), Some("and continue"));
        assert_eq!(claude_account_move_choice(SHARES), Some("Continue"));
        assert_eq!(
            claude_account_move_choice("\u{276f} 1. Yes\n  2. No\n"),
            None
        );
        // A tall screen has empty rows below the question.
        assert_eq!(
            claude_account_move_choice(&format!("{BELONGS}{}", "\n".repeat(60))),
            Some("and continue")
        );
        // A narrow pane breaks both the sentence and the row.
        assert_eq!(
            claude_account_move_choice(&SHARES.replace("in a new account", "in a new\n  account")),
            Some("Continue")
        );
        assert_eq!(
            claude_account_move_choice(&BELONGS.replace(" and continue", "\n    and continue")),
            Some("and continue")
        );
    }

    #[test]
    fn escapes_are_stripped_and_cursor_moves_leave_whitespace() {
        assert_eq!(strip_ansi("\u{1b}[1mbold\u{1b}[0m"), "bold");
        assert_eq!(strip_ansi("a\u{1b}[3Cb"), "a   b");
        assert_eq!(strip_ansi("\u{1b}]0;title\u{7}x"), "x");
    }
}
