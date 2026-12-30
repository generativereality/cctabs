//! Port of `src/core/menu.ts`: reading a numbered menu off a tab — the one Claude Code draws for a question
//! (AskUserQuestion), a permission prompt or a plan approval — so `cctabs key` can answer it with the option a person
//! chose. Pure.
//!
//! What a captured menu looks like (2026-12-03, Claude Code, scrollback form):
//!
//! ```text
//!   ☐ Colour Which colour should the key-fixture test use?❯ 1. Red   Use red …2. Green
//!   Usegreenforthekey-fixturetest.
//!   3.Blue
//!   …
//!   Entertoselect·↑/↓tonavigate·Esctocancel
//! ```
//!
//! The stream drops spaces and runs lines together, so, like trustDialogState, everything here works on the text
//! with ALL whitespace removed. The question is matched the same way, so `--question "Which colour"` matches
//! "Whichcolour".
//!
//! Options are found in order after the question: "1." first, then "2." after it, and so on, so a "2." inside an
//! earlier option's description can't be taken for option 2 unless it comes before the real one. An option's text is
//! everything up to the next option, label and description run together, so a label is matched as a prefix of it.
//!
//! Positions are counted in characters (the TS counted UTF-16 units; the result is the same).

use regex::Regex;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MenuOption {
    pub n: u32,
    /// Label and description, whitespace removed.
    pub text: String,
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Menu {
    pub options: Vec<MenuOption>,
    /// The option the cursor (❯) is on, if it can be seen.
    pub cursor: Option<u32>,
}

/// `s` with all whitespace removed.
pub fn squash(s: &str) -> String {
    s.chars().filter(|c| !c.is_whitespace()).collect()
}

/// The footer every Claude Code selection menu draws.
const FOOTER: &str = r"(?i)Entertoselect|Entertoconfirm|Esctocancel";

/// The marks that can be the cursor in this menu. A plain `>` is one only where no ❯ or › is drawn: beside those it is
/// text, such as the end of an option called `Use <T>`.
fn cursor_marks(menu: &[char]) -> &'static [char] {
    if menu.iter().any(|c| matches!(c, '❯' | '›')) {
        &['❯', '›']
    } else {
        &['>']
    }
}

fn ends_with_cursor(s: &[char], marks: &[char]) -> bool {
    s.last().is_some_and(|c| marks.contains(c))
}

/// One lowercase char per char, so indices stay in place.
fn lower(cs: &[char]) -> Vec<char> {
    cs.iter().map(|c| c.to_lowercase().next().unwrap_or(*c)).collect()
}

fn starts_at(hay: &[char], i: usize, needle: &[char]) -> bool {
    i + needle.len() <= hay.len() && hay[i..i + needle.len()] == *needle
}

/// JS `indexOf(needle, from)`.
fn index_of(hay: &[char], needle: &[char], from: usize) -> Option<usize> {
    (from..hay.len()).find(|&i| starts_at(hay, i, needle))
}

/// JS `lastIndexOf(needle, from)`: the last match that starts at or before `from`.
fn last_index_of(hay: &[char], needle: &[char], from: usize) -> Option<usize> {
    (0..=from.min(hay.len())).rev().find(|&i| starts_at(hay, i, needle))
}

/// The menu asking `question` at the bottom of `buffer`, or `None` when no menu with that question is on screen.
/// The question must sit above the options and the footer below them: a question that only appears higher up (in
/// the prompt that asked for it, say) is not a menu.
pub fn read_menu(buffer: &str, question: &str) -> Option<Menu> {
    let flat = squash(buffer);
    let footer = Regex::new(FOOTER).unwrap();
    let footers: Vec<usize> = footer.find_iter(&flat).map(|m| flat[..m.start()].chars().count()).collect();
    let last = *footers.last()?;
    let fc: Vec<char> = flat.chars().collect();
    let q: Vec<char> = squash(question).chars().collect();
    if q.is_empty() {
        return None;
    }
    // Case doesn't matter; one lowercase char per char keeps every index here in place.
    let (lfc, lq) = (lower(&fc), lower(&q));
    let mut from = last;
    // The last match can be inside an OPTION ("Trust this folder" is also in "Yes, I trust this folder"), with no
    // options after it. Then the question is the match before it, in the same menu.
    loop {
        let start = last_index_of(&lfc, &lq, from)?;
        if let Some(menu) = read_menu_at(&fc, start, q.len(), &footers, last) {
            return Some(menu);
        }
        from = start.checked_sub(1)?;
    }
}

/// The menu whose question starts at `start`, or `None` when no options follow it before its footer.
fn read_menu_at(fc: &[char], start: usize, q_len: usize, footers: &[usize], last: usize) -> Option<Menu> {
    // The menu ends at the first footer after the question. One footer line matches twice ("Enter to select … Esc to
    // cancel"), so a later match on the same line is fine; one further down means a newer menu is on screen and the
    // question belonged to an earlier one.
    let end = *footers.iter().find(|&&f| f > start)?;
    if last - end > 80 {
        return None;
    }

    let from_q = (start + q_len).min(end);
    let region = &fc[from_q..end];
    let mut found: Vec<(u32, usize, usize)> = Vec::new();
    let mut from = 0;
    for n in 1..100u32 {
        let pat: Vec<char> = format!("{n}.").chars().collect();
        let Some(at) = index_of(region, &pat, from) else { break };
        found.push((n, at, at + pat.len()));
        from = at + 1;
    }
    if found.len() < 2 {
        return read_unnumbered(fc, from_q, end);
    }

    let marks = cursor_marks(region);
    let mut menu = Menu::default();
    for i in 0..found.len() {
        let (n, at, after) = found[i];
        let next = if i + 1 < found.len() { found[i + 1].1 } else { region.len() };
        let mut text: Vec<char> = region[after.min(next)..next]
            .iter()
            .copied()
            .filter(|c| !matches!(c, '─' | '━' | '│' | '┃' | '╭' | '╮' | '╰' | '╯' | '┌' | '┐' | '└' | '┘'))
            .collect();
        // The next option's cursor mark sits at the end of this one's text.
        if ends_with_cursor(&text, marks) && i + 1 < found.len() {
            text.pop();
            menu.cursor = Some(found[i + 1].0);
        }
        menu.options.push(MenuOption { n, text: text.into_iter().collect() });
        if ends_with_cursor(&region[..at], marks) && menu.cursor.is_none() && i == 0 {
            menu.cursor = Some(n);
        }
    }
    Some(menu)
}

/// Claude Code's startup dialogs that draw their options with NO numbers (measured on Claude Code 2.1.3xx, Mac and
/// Windows): `❯ No, exit` / `Yes, I accept` on the Bypass Permissions acceptance, and the folder-trust dialog in the
/// same style. With whitespace squashed out there is no telling where one unnumbered option ends and the next begins,
/// so these are read by their known labels, numbered 1, 2, … in the order they are drawn. Each label is a regex on the
/// squashed text; the first is the option's text as `key` shows and matches it.
const UNNUMBERED: &[&[(&str, &str)]] = &[
    &[("No,exit", r"No,?exit"), ("Yes,Iaccept", r"Yes,?Iaccept")],
    &[("No,exit", r"No,?exit"), ("Yes,Itrustthisfolder", r"Yes,?Itrustthisfolder")],
    // The same question asked about a git repository, for one of its worktrees (Claude Code 2.1.358).
    &[("No,exit", r"No,?exit"), ("Yes,Itrustthisrepository", r"Yes,?Itrustthisrepository")],
    // A conversation opened on another account than it started on (Claude Code 2.1.355), and the question after it.
    &[
        ("ExitClaudeCode", "ExitClaudeCode"),
        ("Changelogin", "Changelogin"),
        ("Copytothisaccountandcontinue", r"Copyto.{1,200}?andcontinue"),
    ],
    &[("Continue", "Continue"), ("GoBack", "GoBack")],
];

/// The unnumbered menu between the question (ending at `from_q`) and the footer at `end`, if it is one of
/// [`UNNUMBERED`]. The cursor is the last option drawn with the ❯ glyph anywhere after the question, footer included,
/// because a stream redraws only the lines that changed and appends them after the old ones.
fn read_unnumbered(fc: &[char], from_q: usize, end: usize) -> Option<Menu> {
    let region: String = fc[from_q..end].iter().collect();
    let after: String = fc[from_q..].iter().collect();
    'dialogs: for dialog in UNNUMBERED {
        let mut at: Vec<(usize, usize)> = Vec::new(); // (first position, index in dialog)
        for (i, (_, pat)) in dialog.iter().enumerate() {
            let re = Regex::new(&format!("(?i){pat}")).unwrap();
            let Some(m) = re.find(&region) else { continue 'dialogs };
            at.push((m.start(), i));
        }
        at.sort();
        let mut menu = Menu::default();
        for (k, &(_, i)) in at.iter().enumerate() {
            menu.options.push(MenuOption { n: k as u32 + 1, text: dialog[i].0.to_string() });
        }
        let alts = dialog.iter().map(|(_, p)| format!("({p})")).collect::<Vec<_>>().join("|");
        let re = Regex::new(&format!("(?i)[❯›>](?:{alts})")).unwrap();
        if let Some(m) = re.find_iter(&after).last() {
            let hit = m.as_str().chars().skip(1).collect::<String>();
            for (k, &(_, i)) in at.iter().enumerate() {
                if Regex::new(&format!("(?i)^{}", dialog[i].1)).unwrap().is_match(&hit) {
                    menu.cursor = Some(k as u32 + 1);
                }
            }
        }
        return Some(menu);
    }
    None
}

/// Which option `choice` names: a number ("2"), or a label ("Green") matched case-insensitively as the start of the
/// option's text. A label that starts more than one option is refused as ambiguous rather than guessed.
/// `Err` carries why.
pub fn pick_option(menu: &Menu, choice: &str) -> Result<u32, String> {
    let list = menu
        .options
        .iter()
        .map(|o| format!("{}. {}", o.n, o.text.chars().take(40).collect::<String>()))
        .collect::<Vec<_>>()
        .join(" | ");
    let t = choice.trim();
    if !t.is_empty() && t.chars().all(|c| c.is_ascii_digit()) {
        let n: u64 = t.parse().unwrap_or(u64::MAX);
        return match menu.options.iter().find(|o| o.n as u64 == n) {
            Some(o) => Ok(o.n),
            None => Err(format!("there is no option {n} (options: {list})")),
        };
    }
    let want = squash(choice).to_lowercase();
    if want.is_empty() {
        return Err("the option is empty".into());
    }
    let hits: Vec<&MenuOption> = menu.options.iter().filter(|o| o.text.to_lowercase().starts_with(&want)).collect();
    match hits.len() {
        1 => Ok(hits[0].n),
        0 => Err(format!("no option starts with \"{choice}\" (options: {list})")),
        _ => Err(format!(
            "\"{choice}\" starts options {}; give the number",
            hits.iter().map(|h| h.n.to_string()).collect::<Vec<_>>().join(" and ")
        )),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    // Captured from a real tab on 2026-12-03 (`cctabs scrollback`, an AskUserQuestion menu): the stream drops spaces
    // and runs lines together, and the prompt that asked for the menu, higher up, holds the same question text.
    const PROMPT: &str = "> call the AskUserQuestion tool once, with the single question 'Which colour should the key-fixture test use?' (header 'Colour') and three options: Red, Green, Blue.";
    const MENU: &str = "──────────────────── ☐ Colour Which colour should the key-fixture test use?❯ 1. Red   Use red for the key-fxture test.2. Green
Usegreenforthekey-fixturetest.
3.Blue
Useblueforthekey-fixturetest.
4.Typesomething.
────────────────────
5.Chataboutthis

Entertoselect·↑/↓tonavigate·Esctocancel
──────────────────key-fixture─";
    const Q: &str = "Which colour should the key-fixture test use?";

    fn screen() -> String {
        format!("{PROMPT}\n\n✻ (4s · ↓54 tokens)\n\n{MENU}")
    }

    #[test]
    fn reads_the_options_and_the_cursor_off_a_real_captured_menu() {
        let m = read_menu(&screen(), Q).unwrap();
        assert_eq!(m.options.iter().map(|o| o.n).collect::<Vec<_>>(), vec![1, 2, 3, 4, 5]);
        assert!(m.options[1].text.starts_with("Green"));
        assert_eq!(m.cursor, Some(1));
        assert_eq!(m.options[3].text, "Typesomething.");
    }

    #[test]
    fn matches_the_question_with_or_without_spaces_but_not_a_different_one() {
        assert!(read_menu(&screen(), "Which colour should").is_some());
        assert!(read_menu(&screen(), "Whichcolourshould").is_some());
        assert!(read_menu(&screen(), "which COLOUR should").is_some());
        assert!(read_menu(&screen(), "Which flavour should").is_none());
    }

    #[test]
    fn finds_no_menu_when_the_question_is_only_in_the_prompt_above() {
        assert!(read_menu(&format!("{PROMPT}\n\n✻ Thinking…"), Q).is_none());
    }

    #[test]
    fn finds_no_menu_once_it_has_been_answered() {
        let answered = Regex::new(r"(?m)Entertoselect.*$").unwrap().replace(&screen(), "").into_owned();
        assert!(read_menu(&format!("{answered}\n⏺ Green"), Q).is_none());
    }

    #[test]
    fn sees_the_cursor_after_it_moved_down() {
        let moved = screen().replacen("❯ 1. Red", "1. Red", 1).replacen("test.2. Green", "test.❯2. Green", 1);
        let m = read_menu(&moved, Q).unwrap();
        assert_eq!(m.cursor, Some(2));
        assert!(!m.options[0].text.ends_with('❯'));
    }

    #[test]
    fn a_greater_than_sign_at_the_end_of_an_option_is_not_the_cursor() {
        let m = read_menu("Which type?\n❯ 1. Use Vec<T>\n2. Use Box<T>\n3. Neither\nEnter to select", "Which type?").unwrap();
        assert_eq!(m.cursor, Some(1));
        assert_eq!(m.options[0].text, "UseVec<T>");
        assert_eq!(m.options[1].text, "UseBox<T>");
        // Where the terminal has no ❯, `>` is the cursor.
        let plain = read_menu("Which type?\n  1. Red\n> 2. Green\nEnter to select", "Which type?").unwrap();
        assert_eq!((plain.cursor, plain.options[0].text.as_str()), (Some(2), "Red"));
    }

    #[test]
    fn refuses_a_question_from_an_earlier_answered_menu() {
        let earlier = MENU.replacen(Q, "An older question?", 1);
        assert!(read_menu(&format!("{MENU}\n⏺ Red\n{earlier}"), Q).is_none());
    }

    #[test]
    fn reads_a_permission_prompt_too() {
        let p = "Bash command\n  rm -rf build\nDo you want to proceed?\n❯ 1. Yes\n  2. Yes, and don't ask again for rm commands\n  3. No, and tell Claude what to do differently (esc)\n\nEsc to cancel";
        let m = read_menu(p, "Do you want to proceed?").unwrap();
        assert_eq!(m.options.len(), 3);
        assert_eq!(pick_option(&m, "No"), Ok(3));
    }

    // The Bypass Permissions acceptance as Claude Code draws it today: no numbers (seen on a Windows guest 18 Dec 2026,
    // where `cctabs key … 2 -q "accept all responsibility"` used to answer "shows no menu").
    const BYPASS: &str = "WARNING: Claude Code running in Bypass Permissions mode\n\
        In Bypass Permissions mode, Claude Code will not ask for your approval before running potentially dangerous commands.\n\
        By proceeding, you accept all responsibility for actions taken while running in Bypass Permissions mode.\n\
        https://code.claude.com/docs/en/security\n\
        ❯ No, exit\n  Yes, I accept\nEnter to confirm · Esc to cancel";

    #[test]
    fn reads_the_unnumbered_bypass_acceptance() {
        let m = read_menu(BYPASS, "accept all responsibility").unwrap();
        assert_eq!(m.options.iter().map(|o| o.text.as_str()).collect::<Vec<_>>(), vec!["No,exit", "Yes,Iaccept"]);
        assert_eq!(m.cursor, Some(1));
        assert_eq!(pick_option(&m, "2"), Ok(2));
        assert_eq!(pick_option(&m, "Yes, I accept"), Ok(2));
        assert_eq!(pick_option(&m, "yes"), Ok(2));
    }

    #[test]
    fn reads_the_bypass_cursor_after_a_stream_redraw_past_the_footer() {
        let moved = format!("{BYPASS}\n  No, exit\n❯ Yes, I accept");
        assert_eq!(read_menu(&moved, "accept all responsibility").unwrap().cursor, Some(2));
        // Squashed and run together, as a Windows ConPTY stream delivers it.
        let flat = squash(&moved);
        assert_eq!(read_menu(&flat, "accept all responsibility").unwrap().cursor, Some(2));
    }

    #[test]
    fn reads_the_unnumbered_trust_dialog() {
        let t = "Quick safety check: Is this a project you created or one you trust?\n❯ No, exit\n  Yes, I trust this folder\nEnter to confirm · Esc to cancel";
        let m = read_menu(t, "Is this a project you created").unwrap();
        assert_eq!(m.options[1].text, "Yes,Itrustthisfolder");
        assert_eq!(m.cursor, Some(1));
        assert_eq!(pick_option(&m, "Yes"), Ok(2));
    }

    #[test]
    fn reads_the_trust_dialog_of_a_git_repository() {
        let t = "Trust this repository?\n❯ No, exit\n  Yes, I trust this repository\nEnter to confirm · Esc to cancel";
        let m = read_menu(t, "Trust this repository").unwrap();
        assert_eq!(m.options[1].text, "Yes,Itrustthisrepository");
        assert_eq!(pick_option(&m, "Yes, I trust"), Ok(2));
    }

    #[test]
    fn a_question_whose_words_are_also_in_an_option_is_still_found() {
        // Claude Code 2.1.357
        let t = "Trust this folder?\n/home/me/myapp\nFiles here can run code without asking.\n❯ No, exit\n  Yes, I trust this folder\nenter to confirm · esc to cancel";
        for q in ["Trust this folder", "Trust this folder?"] {
            let m = read_menu(t, q).unwrap();
            assert_eq!((m.options.len(), m.cursor), (2, Some(1)), "{q}");
        }
        // Answered, with a newer menu below: still not a menu to press keys in.
        let answered = format!("{t}\n{}\nPick a colour\n❯ 1. Red\n2. Blue\nEnter to select · Esc to cancel", "x".repeat(100));
        assert_eq!(read_menu(&answered, "Trust this folder"), None);
    }

    #[test]
    fn reads_the_two_questions_about_another_account() {
        let belongs = "This session belongs to another account\nStarted as another account\nLogged in as me@example.org\n❯ Exit Claude Code\n  Change login\n  Copy to me@example.org and continue\nenter to confirm · esc to exit";
        let m = read_menu(belongs, "belongs to another account").unwrap();
        assert_eq!((m.options.len(), m.cursor), (3, Some(1)));
        assert_eq!(pick_option(&m, "Copy to"), Ok(3));
        let shares = "Copy this session to me@example.org?\nContinuing this conversation in a new account shares its history, including the files that Claude read, with that account.\n  Continue\n❯ Go Back\nenter to confirm · esc to cancel";
        let m = read_menu(shares, "shares its history").unwrap();
        assert_eq!((m.options.len(), m.cursor), (2, Some(2)));
        assert_eq!(pick_option(&m, "Continue"), Ok(1));
    }

    #[test]
    fn an_unknown_unnumbered_menu_is_still_no_menu() {
        assert!(read_menu("Pick one?\n❯ Apples\n  Pears\nEnter to confirm", "Pick one?").is_none());
    }

    #[test]
    fn pick_takes_a_number() {
        assert_eq!(pick_option(&read_menu(&screen(), Q).unwrap(), "3"), Ok(3));
    }
    #[test]
    fn pick_takes_a_label_case_insensitively() {
        assert_eq!(pick_option(&read_menu(&screen(), Q).unwrap(), "green"), Ok(2));
    }
    #[test]
    fn pick_refuses_a_number_that_is_not_there() {
        assert!(pick_option(&read_menu(&screen(), Q).unwrap(), "9").is_err());
    }
    #[test]
    fn pick_refuses_a_label_nothing_starts_with() {
        assert!(pick_option(&read_menu(&screen(), Q).unwrap(), "Purple").is_err());
    }
    #[test]
    fn pick_refuses_an_ambiguous_label_instead_of_guessing() {
        let p = read_menu(
            "Do you want to proceed?\n❯ 1. Yes\n2. Yes, and don't ask again\n3. No\nEsc to cancel",
            "Do you want to proceed?",
        )
        .unwrap();
        assert!(pick_option(&p, "Yes").is_err());
        assert_eq!(pick_option(&p, "1"), Ok(1));
    }
}
