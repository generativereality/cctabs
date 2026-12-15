//! Port of `src/core/send-argv.ts`: recovering `send`'s positional arguments from the raw command line.
//!
//! This exists because gunshi's option parser silently ATE them. Measured: any argv element containing the substring
//! `--` was dropped from gunshi's positionals and never appeared in its values either — `"mentions --verify here"`,
//! `"--leading"`, even `"a--b"`. A single dash survived; `--` anywhere did not.
//!
//! The consequence was a send that reported success and delivered nothing: the text vanished, the command fell
//! through to reading stdin, stdin was empty, and the ✔ line printed with an empty preview. That the payload happened
//! to be a bug report *about* `--file`, `--path` and `--verify` is not an exotic input — it is the normal case for a
//! tool whose users are agents reporting tool bugs, and any message quoting a flag name hits it.
//!
//! `cli.rs` no longer has that bug, but `send` still reads its positionals from the raw argv (`ctx.raw`) with this
//! walker: it joins everything after `--` back into one text, which the parser keeps apart in `ctx.rest`.

use regex::Regex;
use std::sync::OnceLock;

/// `send` options that consume the token after them, so it isn't a positional.
pub const SEND_VALUE_FLAGS: &[&str] = &["--file", "-f", "--path", "-p", "--wait-timeout", "--verify-timeout", "--draft-wait"];

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct SendArgv {
    /// The tab or block to send to.
    pub target: Option<String>,
    /// The inline text, or `None` when none was given on the command line.
    pub text: Option<String>,
    /// True when the text came after a literal `--`.
    ///
    /// The explicit escape hatch for text that is *entirely* flag-shaped — `cctabs send tab -- --verify is broken` —
    /// where even a positional-recovering walker would otherwise have to guess.
    pub explicit_text: bool,
}

/// Is this argv element an option, as opposed to text? (What `core/argv-text.ts`'s `isOptionShaped` said.)
///
/// `--name` and `--name=anything` (the value may hold spaces and dashes), and short flags `-x` / `-xyz` / `-1`. Not
/// `-` (the stdin convention) and not a bare `--` (the terminator).
fn is_option_shaped(arg: &str) -> bool {
    static LONG: OnceLock<Regex> = OnceLock::new();
    static SHORT: OnceLock<Regex> = OnceLock::new();
    let long = LONG.get_or_init(|| Regex::new(r"^--[A-Za-z0-9][A-Za-z0-9_-]*(?s:=.*)?$").unwrap());
    let short = SHORT.get_or_init(|| Regex::new(r"^-[A-Za-z0-9]+$").unwrap());
    long.is_match(arg) || short.is_match(arg)
}

/// Split `send`'s tokens (the argv after the command name) into its two positionals, skipping flags.
///
/// Only a token shaped like an option (`--name`, `--name=v`, `-x`) is treated as a flag, which is the whole point:
/// `"mentions --verify here"` is one argv element that begins with `m`, so it is free text, exactly as the shell
/// delivered it. A token after `--` is never a flag.
pub fn parse_send_argv(tokens: &[String]) -> SendArgv {
    parse_send_argv_with(tokens, SEND_VALUE_FLAGS)
}

/// [`parse_send_argv`] with its own set of value-taking flags.
pub fn parse_send_argv_with(tokens: &[String], value_flags: &[&str]) -> SendArgv {
    let mut positionals: Vec<String> = Vec::new();
    let mut explicit_text = false;
    let mut i = 0;
    while i < tokens.len() {
        let t = &tokens[i];
        // Everything after a bare `--` is text, joined back with the single spaces the shell split it on. This is
        // the documented escape for flag-shaped text.
        if t == "--" {
            let rest = tokens[i + 1..].join(" ");
            if positionals.is_empty() {
                // `send -- text` has no target; leave it missing so the caller reports the usage error rather than
                // silently sending to nothing.
                positionals.push(String::new());
            }
            positionals.truncate(1);
            positionals.push(rest);
            explicit_text = true;
            break;
        }
        // Only a token SHAPED like an option is one: `--push is the flag` is a message that starts with a dash, not
        // a flag. A lone `-` is a value (the stdin convention).
        if is_option_shaped(t) {
            // `--file=x` carries its own value; `--file x` consumes the next token.
            if !t.contains('=') && value_flags.contains(&t.as_str()) {
                i += 1;
            }
            i += 1;
            continue;
        }
        positionals.push(t.clone());
        i += 1;
    }
    SendArgv {
        target: positionals.first().filter(|t| !t.is_empty()).cloned(),
        text: positionals.get(1).cloned(),
        explicit_text,
    }
}

/// [`parse_send_argv`] over a command's `ctx.raw` (whose first element is the command name).
pub fn send_argv_from_raw(raw: &[String]) -> SendArgv {
    parse_send_argv(raw.get(1..).unwrap_or(&[]))
}

/// Did the caller say `--enter=false` (or `0`, `no`, `off`)? Pure.
///
/// gunshi read ANY `--enter=<value>` as true, so `--enter=false` pressed Enter — which is how a draft meant to be
/// parked got submitted (2026-10-14). `--no-enter` is the documented form; this makes the other spelling mean what
/// it says instead of its opposite.
pub fn enter_disabled_by_value(argv: &[String]) -> bool {
    static RE: OnceLock<Regex> = OnceLock::new();
    let re = RE.get_or_init(|| Regex::new(r"(?i)^--enter=(false|0|no|off)$").unwrap());
    argv.iter().any(|a| re.is_match(a))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn parse(tokens: &[&str]) -> SendArgv {
        parse_send_argv(&tokens.iter().map(|s| s.to_string()).collect::<Vec<_>>())
    }
    fn tt(target: &str, text: Option<&str>) -> (Option<String>, Option<String>) {
        (Some(target.to_string()), text.map(String::from))
    }
    fn tt_of(r: &SendArgv) -> (Option<String>, Option<String>) {
        (r.target.clone(), r.text.clone())
    }
    fn sv(v: &[&str]) -> Vec<String> {
        v.iter().map(|s| s.to_string()).collect()
    }

    #[test]
    fn reads_the_target_and_the_inline_text() {
        assert_eq!(tt_of(&parse(&["mytab", "hello world"])), tt("mytab", Some("hello world")));
    }

    #[test]
    fn reads_a_target_with_no_text() {
        assert_eq!(tt_of(&parse(&["mytab"])), tt("mytab", None));
    }

    // THE BUG. The option parser dropped any argv element containing `--`, so a message that quoted a flag name
    // vanished and `send` reported success for a delivery of nothing. These are the exact shapes measured as lost.
    #[test]
    fn keeps_text_that_mentions_flag_names() {
        assert_eq!(
            parse(&["mytab", "BUG 1 — the --path option does not hand over a path"]).text.as_deref(),
            Some("BUG 1 — the --path option does not hand over a path")
        );
        assert_eq!(parse(&["mytab", "I ran --file and --verify too"]).text.as_deref(), Some("I ran --file and --verify too"));
    }

    #[test]
    fn keeps_text_containing_a_bare_double_dash_anywhere() {
        assert_eq!(parse(&["mytab", "a--b"]).text.as_deref(), Some("a--b"));
        assert_eq!(parse(&["mytab", "trailing --"]).text.as_deref(), Some("trailing --"));
    }

    #[test]
    fn keeps_a_message_containing_spaced_double_dash() {
        // The shape `cli.rs` must never split on: ` -- ` inside one argv element.
        let r = parse(&["mytab", "fix it -- then push", "--verify"]);
        assert_eq!(tt_of(&r), tt("mytab", Some("fix it -- then push")));
        assert!(!r.explicit_text);
    }

    #[test]
    fn a_spaced_double_dash_survives_the_cli_parse_too() {
        use crate::cli::{parse as cli_parse, Arg, Parsed};
        const ARGS: &[Arg] = &[Arg::positional("target", "t"), Arg::boolean("verify", "v")];
        let raw = sv(&["send", "mytab", "deploy -- but not --force", "--verify"]);
        let Parsed::Run(ctx) = cli_parse("send", ARGS, &raw) else { panic!("refused") };
        assert_eq!(ctx.pos(2), Some("deploy -- but not --force"));
        assert!(ctx.flag("verify"));
        assert_eq!(tt_of(&send_argv_from_raw(&ctx.raw)), tt("mytab", Some("deploy -- but not --force")));
    }

    #[test]
    fn keeps_a_tab_name_containing_a_double_dash() {
        assert_eq!(tt_of(&parse(&["my--tab", "hi"])), tt("my--tab", Some("hi")));
    }

    #[test]
    fn skips_flags_that_come_after_the_text() {
        assert_eq!(tt_of(&parse(&["mytab", "hello", "--verify", "--force"])), tt("mytab", Some("hello")));
    }

    #[test]
    fn skips_flags_that_come_before_the_text() {
        assert_eq!(tt_of(&parse(&["--verify", "mytab", "hello"])), tt("mytab", Some("hello")));
    }

    // A value-taking flag's value must not be mistaken for the inline text.
    #[test]
    fn does_not_treat_a_flag_value_as_the_text() {
        assert_eq!(tt_of(&parse(&["mytab", "--file", "/tmp/brief.txt"])), tt("mytab", None));
        assert_eq!(tt_of(&parse(&["mytab", "-f", "/tmp/brief.txt"])), tt("mytab", None));
        assert_eq!(tt_of(&parse(&["mytab", "--path", "/tmp/brief.txt"])), tt("mytab", None));
        assert_eq!(tt_of(&parse(&["mytab", "--wait-timeout", "30"])), tt("mytab", None));
    }

    #[test]
    fn handles_a_flag_that_carries_its_own_value() {
        assert_eq!(tt_of(&parse(&["mytab", "--file=/tmp/brief.txt"])), tt("mytab", None));
    }

    #[test]
    fn treats_a_boolean_flag_as_consuming_nothing() {
        assert_eq!(tt_of(&parse(&["mytab", "--verify", "hello"])), tt("mytab", Some("hello")));
    }

    // A lone `-` is the stdin convention, not a flag.
    #[test]
    fn treats_a_lone_dash_as_a_value() {
        assert_eq!(tt_of(&parse(&["-", "hello"])), tt("-", Some("hello")));
    }

    #[test]
    fn terminator_takes_everything_after_it_as_text_however_flag_shaped() {
        let r = parse(&["mytab", "--", "--verify", "is", "broken"]);
        assert_eq!(tt_of(&r), tt("mytab", Some("--verify is broken")));
        assert!(r.explicit_text);
    }

    #[test]
    fn terminator_lets_text_override_an_earlier_positional() {
        assert_eq!(tt_of(&parse(&["mytab", "ignored", "--", "the real text"])), tt("mytab", Some("the real text")));
    }

    #[test]
    fn terminator_marks_an_empty_terminator_as_an_explicit_empty() {
        let r = parse(&["mytab", "--"]);
        assert_eq!(tt_of(&r), tt("mytab", Some("")));
        assert!(r.explicit_text);
    }

    #[test]
    fn terminator_leaves_the_target_missing_when_there_is_none() {
        assert_eq!(parse(&["--", "text"]).target, None);
    }

    #[test]
    fn reports_no_target_for_an_empty_command_line() {
        assert_eq!(parse(&[]), SendArgv { target: None, text: None, explicit_text: false });
    }

    #[test]
    fn from_raw_skips_the_command_name() {
        assert_eq!(tt_of(&send_argv_from_raw(&sv(&["send", "mytab", "hi -- there"]))), tt("mytab", Some("hi -- there")));
    }

    #[test]
    fn enter_false_and_friends_mean_do_not_press_enter() {
        for v in ["false", "0", "no", "OFF"] {
            assert!(enter_disabled_by_value(&sv(&["tab", "x", &format!("--enter={v}")])));
        }
    }

    #[test]
    fn enter_leaves_everything_else_alone_including_text_that_mentions_it() {
        assert!(!enter_disabled_by_value(&sv(&["tab", "x"])));
        assert!(!enter_disabled_by_value(&sv(&["tab", "--enter=true"])));
        assert!(!enter_disabled_by_value(&sv(&["tab", "use --enter=false to park text"])));
    }

    // A message is one argv element; if it is not shaped like an option it is the message, however it begins.
    #[test]
    fn takes_push_is_the_flag_as_the_text() {
        assert_eq!(tt_of(&parse(&["mytab", "--push is the flag"])), tt("mytab", Some("--push is the flag")));
    }

    #[test]
    fn still_skips_real_flags_and_their_values() {
        assert_eq!(tt_of(&parse(&["--draft-wait", "5", "mytab", "- a list item"])), tt("mytab", Some("- a list item")));
    }
}
