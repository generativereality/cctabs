//! The command line: what gunshi, `core/cli-argv.ts`, `core/unknown-options.ts` and `core/argv-text.ts` did.
//!
//! A command is a [`Command`]: a name, a description, its [`Arg`]s and a `run` function given a [`Ctx`]. The parse
//! keeps gunshi's observable behaviour, so scripts and the skill read the same output:
//! - `ctx.positionals[0]` is the command's name, `[1]` the first argument, as in gunshi.
//! - `--name value`, `--name=value`, `-s value`, `-s=value`; a string/number option takes the next token unless it
//!   starts with `-` (a number may be negative: `-3`). Text that only *contains* `--` is never taken for an option
//!   (what `argv-text.ts` worked around in gunshi's tokenizer).
//! - `--no-<flag>` turns a declared boolean off; `-abc` sets three boolean shorts.
//! - A literal `--` ends the options; everything after it is in `ctx.rest` (and is NOT in `positionals`).
//! - An option the command does not declare is refused before anything runs (`unknown-options.ts`).
//! - A declared positional that is missing: `Positional argument '<name>' is required`, exit 1 (gunshi's wording).
//! - A number option given a non-number: `Optional argument '--<name>' should be 'number'`, exit 1.
//! - `-h`/`--help` prints the command's help, `-v`/`--version` the version.

use std::collections::HashMap;

pub const PACKAGE_NAME: &str = "@generativereality/cctabs";
pub const VERSION: &str = env!("CARGO_PKG_VERSION");
pub const DESCRIPTION: &str = "Claude Code and Codex CLI tab manager. Terminal tabs as the UI, no tmux.";

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Kind {
    Positional,
    String,
    Boolean,
    Number,
}

/// One entry of a command's `args`, as gunshi declared it.
#[derive(Debug, Clone, Copy)]
pub struct Arg {
    pub name: &'static str,
    pub kind: Kind,
    pub short: Option<char>,
    pub description: &'static str,
    /// Prints a `--no-<name>` line in help (gunshi's `negatable: true`). `--no-x` works for every boolean either way.
    pub negatable: bool,
    /// gunshi's `default`, as text (parsed by the kind).
    pub default: Option<&'static str>,
    /// gunshi's `required: true` on an option. Positionals are always required unless `optional`.
    pub required: bool,
    /// A positional that may be left out (gunshi needed these undeclared; cctabs read `ctx.positionals[n]`).
    pub optional: bool,
}

impl Arg {
    pub const fn positional(name: &'static str, description: &'static str) -> Arg {
        Arg { name, kind: Kind::Positional, short: None, description, negatable: false, default: None, required: true, optional: false }
    }
    pub const fn string(name: &'static str, description: &'static str) -> Arg {
        Arg { name, kind: Kind::String, short: None, description, negatable: false, default: None, required: false, optional: false }
    }
    pub const fn boolean(name: &'static str, description: &'static str) -> Arg {
        Arg { name, kind: Kind::Boolean, short: None, description, negatable: false, default: None, required: false, optional: false }
    }
    pub const fn number(name: &'static str, description: &'static str) -> Arg {
        Arg { name, kind: Kind::Number, short: None, description, negatable: false, default: None, required: false, optional: false }
    }
    pub const fn short(mut self, c: char) -> Arg {
        self.short = Some(c);
        self
    }
    pub const fn negatable(mut self) -> Arg {
        self.negatable = true;
        self
    }
    pub const fn default(mut self, v: &'static str) -> Arg {
        self.default = Some(v);
        self
    }
    pub const fn required(mut self) -> Arg {
        self.required = true;
        self
    }
    /// A positional that may be left out.
    pub const fn optional(mut self) -> Arg {
        self.optional = true;
        self.required = false;
        self
    }
}

/// A parsed option value.
#[derive(Debug, Clone, PartialEq)]
pub enum Value {
    Str(String),
    Bool(bool),
    Num(f64),
}

/// What a command's `run` is given: gunshi's `ctx`.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct Ctx {
    /// The command's name (as typed: `ls` for `list`).
    pub name: String,
    /// `[0]` is the command name, then every positional token, in order.
    pub positionals: Vec<String>,
    /// Options given (and defaults), by declared long name.
    pub values: HashMap<String, Value>,
    /// Everything after a literal `--`.
    pub rest: Vec<String>,
    /// The whole argv after the program name, untouched (`process.argv.slice(2)`).
    pub raw: Vec<String>,
}

impl Ctx {
    /// The n-th positional after the command name (`ctx.positionals[n]` in TS: pass n ≥ 1).
    pub fn pos(&self, n: usize) -> Option<&str> {
        self.positionals.get(n).map(|s| s.as_str())
    }
    pub fn str(&self, name: &str) -> Option<&str> {
        match self.values.get(name) {
            Some(Value::Str(s)) => Some(s.as_str()),
            _ => None,
        }
    }
    /// A boolean that was given (or defaulted) true.
    pub fn flag(&self, name: &str) -> bool {
        matches!(self.values.get(name), Some(Value::Bool(true)))
    }
    /// A boolean as given: `Some(false)` for `--no-x`, `None` when not given and no default.
    pub fn bool_opt(&self, name: &str) -> Option<bool> {
        match self.values.get(name) {
            Some(Value::Bool(b)) => Some(*b),
            _ => None,
        }
    }
    pub fn num(&self, name: &str) -> Option<f64> {
        match self.values.get(name) {
            Some(Value::Num(n)) => Some(*n),
            _ => None,
        }
    }
    pub fn has(&self, name: &str) -> bool {
        self.values.contains_key(name)
    }
}

pub type RunFn = fn(&Ctx) -> anyhow::Result<()>;

/// A command: gunshi's `define({...})`.
#[derive(Clone, Copy)]
pub struct Command {
    pub name: &'static str,
    pub description: &'static str,
    pub args: &'static [Arg],
    pub run: RunFn,
}

/// The outcome of parsing, before anything runs.
#[derive(Debug, PartialEq)]
pub enum Parsed {
    Run(Ctx),
    Help,
    Version,
    /// Print this to stdout and exit 1 (gunshi's validation errors are plain lines).
    Invalid(String),
    /// Unknown options: `log::error` this and exit 1.
    Unknown(String),
}

fn is_negative_number(s: &str) -> bool {
    let b = s.as_bytes();
    b.len() >= 2 && b[0] == b'-' && b[1].is_ascii_digit()
}

/// `unknown-options.ts`'s message.
pub fn unknown_option_message(command: &str, unknown: &[String]) -> String {
    let which = unknown.iter().map(|u| format!("`{u}`")).collect::<Vec<_>>().join(", ");
    let plural = if unknown.len() > 1 { "are not options" } else { "is not an option" };
    let as_text = if command == "send" {
        " If it is part of the message, put the message after `--`: cctabs send <tab> -- <text>."
    } else {
        ""
    };
    format!("{which} {plural} of `cctabs {command}`. Nothing was run. See `cctabs {command} --help`.{as_text}")
}

/// Parse `argv` (after the command name has been chosen) against `args`. `argv[0]` is the command name.
pub fn parse(command_name: &str, args: &[Arg], argv: &[String]) -> Parsed {
    let mut ctx = Ctx { name: command_name.to_string(), positionals: vec![command_name.to_string()], raw: argv.to_vec(), ..Default::default() };
    let find_long = |n: &str| args.iter().find(|a| a.kind != Kind::Positional && a.name == n);
    let find_short = |c: char| args.iter().find(|a| a.kind != Kind::Positional && a.short == Some(c));
    let mut unknown: Vec<String> = Vec::new();
    let mut bad_number: Option<String> = None;
    let mut help = false;
    let mut version = false;

    let set = |ctx: &mut Ctx, a: &Arg, v: Option<String>, bad: &mut Option<String>| match a.kind {
        Kind::Boolean => {
            ctx.values.insert(a.name.to_string(), Value::Bool(true));
        }
        Kind::String => {
            ctx.values.insert(a.name.to_string(), Value::Str(v.unwrap_or_default()));
        }
        Kind::Number => {
            let s = v.unwrap_or_default();
            match s.trim().parse::<f64>() {
                Ok(n) if !s.trim().is_empty() => {
                    ctx.values.insert(a.name.to_string(), Value::Num(n));
                }
                _ => {
                    if bad.is_none() {
                        *bad = Some(a.name.to_string());
                    }
                }
            }
        }
        Kind::Positional => {}
    };

    let tokens = &argv[1.min(argv.len())..];
    let mut i = 0;
    while i < tokens.len() {
        let t = &tokens[i];
        if t == "--" {
            ctx.rest = tokens[i + 1..].to_vec();
            break;
        }
        if let Some(body) = t.strip_prefix("--") {
            // A token like `--fix the -- thing` (one argv element with spaces) is text, not an option.
            if body.is_empty() || body.contains(char::is_whitespace) {
                ctx.positionals.push(t.clone());
                i += 1;
                continue;
            }
            let (name, inline) = match body.split_once('=') {
                Some((n, v)) => (n, Some(v.to_string())),
                None => (body, None),
            };
            if name == "help" {
                help = true;
                i += 1;
                continue;
            }
            if name == "version" {
                version = true;
                i += 1;
                continue;
            }
            if let Some(a) = find_long(name) {
                if matches!(a.kind, Kind::String | Kind::Number) && inline.is_none() {
                    let next = tokens.get(i + 1);
                    let takes = next.map(|n| !n.starts_with('-') || (a.kind == Kind::Number && is_negative_number(n))).unwrap_or(false);
                    if takes {
                        set(&mut ctx, a, next.cloned(), &mut bad_number);
                        i += 2;
                        continue;
                    }
                    set(&mut ctx, a, Some(String::new()), &mut bad_number);
                    i += 1;
                    continue;
                }
                if a.kind == Kind::Boolean && inline.is_some() {
                    let v = inline.as_deref() != Some("false");
                    ctx.values.insert(a.name.to_string(), Value::Bool(v));
                } else {
                    set(&mut ctx, a, inline, &mut bad_number);
                }
                i += 1;
                continue;
            }
            if let Some(base) = name.strip_prefix("no-") {
                if let Some(a) = find_long(base).filter(|a| a.kind == Kind::Boolean) {
                    ctx.values.insert(a.name.to_string(), Value::Bool(false));
                    i += 1;
                    continue;
                }
            }
            let raw = format!("--{name}");
            if !unknown.contains(&raw) {
                unknown.push(raw);
            }
            i += 1;
            continue;
        }
        if t.len() > 1 && t.starts_with('-') && !is_negative_number(t) && !t.contains(char::is_whitespace) {
            let body = &t[1..];
            let (shorts, inline) = match body.split_once('=') {
                Some((n, v)) => (n, Some(v.to_string())),
                None => (body, None),
            };
            let chars: Vec<char> = shorts.chars().collect();
            let mut consumed_next = false;
            for (k, c) in chars.iter().enumerate() {
                if *c == 'h' && find_short('h').is_none() {
                    help = true;
                    continue;
                }
                if *c == 'v' && find_short('v').is_none() {
                    version = true;
                    continue;
                }
                let Some(a) = find_short(*c) else {
                    let raw = format!("-{c}");
                    if !unknown.contains(&raw) {
                        unknown.push(raw);
                    }
                    continue;
                };
                if matches!(a.kind, Kind::String | Kind::Number) {
                    let last = k == chars.len() - 1;
                    if let Some(v) = inline.clone().filter(|_| last) {
                        set(&mut ctx, a, Some(v), &mut bad_number);
                    } else if last {
                        let next = tokens.get(i + 1);
                        let takes = next.map(|n| !n.starts_with('-') || (a.kind == Kind::Number && is_negative_number(n))).unwrap_or(false);
                        if takes {
                            set(&mut ctx, a, next.cloned(), &mut bad_number);
                            consumed_next = true;
                        } else {
                            set(&mut ctx, a, Some(String::new()), &mut bad_number);
                        }
                    } else {
                        // `-n5`: the rest of the cluster is the value.
                        let v: String = chars[k + 1..].iter().collect();
                        set(&mut ctx, a, Some(v), &mut bad_number);
                        break;
                    }
                } else {
                    set(&mut ctx, a, None, &mut bad_number);
                }
            }
            i += if consumed_next { 2 } else { 1 };
            continue;
        }
        ctx.positionals.push(t.clone());
        i += 1;
    }

    if !unknown.is_empty() {
        return Parsed::Unknown(unknown_option_message(command_name, &unknown));
    }
    if help {
        return Parsed::Help;
    }
    if version {
        return Parsed::Version;
    }
    if let Some(n) = bad_number {
        return Parsed::Invalid(format!("Optional argument '--{n}' should be 'number'"));
    }
    // Defaults for what was not given.
    for a in args {
        if let (Some(d), false) = (a.default, ctx.values.contains_key(a.name)) {
            let v = match a.kind {
                Kind::Boolean => Value::Bool(d == "true"),
                Kind::Number => Value::Num(d.parse().unwrap_or(0.0)),
                Kind::String => Value::Str(d.to_string()),
                Kind::Positional => continue,
            };
            ctx.values.insert(a.name.to_string(), v);
        }
    }
    // Required positionals, in order.
    let mut idx = 1;
    for a in args.iter().filter(|a| a.kind == Kind::Positional) {
        if ctx.positionals.get(idx).is_none() && !a.optional {
            return Parsed::Invalid(format!("Positional argument '{}' is required", a.name));
        }
        idx += 1;
    }
    for a in args.iter().filter(|a| a.kind != Kind::Positional && a.required) {
        if !ctx.values.contains_key(a.name) {
            return Parsed::Invalid(format!("Optional argument '--{}' is required", a.name));
        }
    }
    Parsed::Run(ctx)
}

/// gunshi's per-command help.
pub fn command_help(cmd: &Command) -> String {
    let mut s = String::new();
    s.push_str(cmd.description);
    s.push_str("\n\nUSAGE:\n");
    let pos: Vec<&Arg> = cmd.args.iter().filter(|a| a.kind == Kind::Positional).collect();
    let opts: Vec<&Arg> = cmd.args.iter().filter(|a| a.kind != Kind::Positional).collect();
    let pos_names = pos.iter().map(|a| format!("<{}>", a.name)).collect::<Vec<_>>().join(" ");
    s.push_str(&format!("  {PACKAGE_NAME} {} <OPTIONS>{}{}\n", cmd.name, if pos.is_empty() { "" } else { " " }, pos_names));
    if !pos.is_empty() {
        s.push_str("\nARGUMENTS:\n");
        let w = pos.iter().map(|a| a.name.len()).max().unwrap_or(0) + 11;
        for a in &pos {
            s.push_str(&format!("  {:<w$}{}\n", a.name, a.description, w = w));
        }
    }
    s.push_str("\nOPTIONS:\n");
    let mut rows: Vec<(String, String)> = Vec::new();
    for a in &opts {
        let flag = match a.short {
            Some(c) => format!("-{c}, --{}", a.name),
            None => format!("--{}", a.name),
        };
        let left = match a.kind {
            Kind::String | Kind::Number => format!("{flag} <{}>", a.name),
            _ => flag,
        };
        rows.push((left, a.description.to_string()));
        if a.negatable {
            let neg = match a.short {
                Some(c) => format!("-{c}, --{}", a.name),
                None => format!("--{}", a.name),
            };
            rows.push((format!("--no-{}", a.name), format!("Negatable of {neg}")));
        }
    }
    rows.push(("-h, --help".into(), "Display this help message".into()));
    rows.push(("-v, --version".into(), "Display this version".into()));
    let w = rows.iter().map(|r| r.0.chars().count()).max().unwrap_or(0) + 10;
    for (l, d) in rows {
        let pad = w.saturating_sub(l.chars().count());
        s.push_str(&format!("  {l}{}{d}\n", " ".repeat(pad)));
    }
    // gunshi ends a command's help with one more empty line.
    s.push('\n');
    s
}

/// gunshi's top-level help: every command and its description.
pub fn top_help(commands: &[(&str, Command)]) -> String {
    let mut s = String::new();
    s.push_str(&format!("USAGE:\n  {PACKAGE_NAME} [cctabs] <OPTIONS>\n  {PACKAGE_NAME} <COMMANDS>\n\nCOMMANDS:\n"));
    for (name, c) in commands {
        s.push_str(&format!("  {:<30}{}  \n", name, c.description));
    }
    s.push_str(&format!("\nFor more info, run any command with the `--help` flag:\n"));
    for (name, _) in commands {
        s.push_str(&format!("  {PACKAGE_NAME} {name} --help\n"));
    }
    s
}

#[cfg(test)]
mod tests {
    use super::*;

    fn argv(v: &[&str]) -> Vec<String> {
        v.iter().map(|s| s.to_string()).collect()
    }

    const SEND: &[Arg] = &[
        Arg::positional("target", "t"),
        Arg::string("file", "f").short('f'),
        Arg::boolean("enter", "e").short('e').negatable(),
        Arg::boolean("no-confirm", "nc"),
        Arg::number("draft-wait", "dw"),
        Arg::boolean("wait-for-prompt", "w").short('w'),
    ];

    fn run(v: &[&str]) -> Ctx {
        match parse(v[0], SEND, &argv(v)) {
            Parsed::Run(c) => c,
            other => panic!("{other:?}"),
        }
    }

    #[test]
    fn positionals_start_with_the_command() {
        let c = run(&["send", "tab", "hello world"]);
        assert_eq!(c.positionals, vec!["send", "tab", "hello world"]);
    }

    #[test]
    fn values_and_shorts() {
        let c = run(&["send", "tab", "-f", "x.md", "--draft-wait", "0", "-ew"]);
        assert_eq!(c.str("file"), Some("x.md"));
        assert_eq!(c.num("draft-wait"), Some(0.0));
        assert!(c.flag("enter") && c.flag("wait-for-prompt"));
        let c = run(&["send", "tab", "--file=y", "--draft-wait=-3"]);
        assert_eq!(c.str("file"), Some("y"));
        assert_eq!(c.num("draft-wait"), Some(-3.0));
    }

    #[test]
    fn no_flag_and_declared_no_flag() {
        let c = run(&["send", "tab", "--no-enter", "--no-confirm"]);
        assert_eq!(c.bool_opt("enter"), Some(false));
        assert!(c.flag("no-confirm"));
    }

    #[test]
    fn text_containing_dashes_is_text() {
        let c = run(&["send", "tab", "fix the --force thing", "--file", "a b"]);
        assert_eq!(c.pos(2), Some("fix the --force thing"));
        assert_eq!(c.str("file"), Some("a b"));
        let c = run(&["send", "tab", "--", "--push", "-x"]);
        assert_eq!(c.rest, vec!["--push", "-x"]);
        assert_eq!(c.positionals.len(), 2);
    }

    #[test]
    fn unknown_options_are_refused() {
        match parse("send", SEND, &argv(&["send", "tab", "--path", "x", "-z"])) {
            Parsed::Unknown(m) => assert_eq!(
                m,
                "`--path`, `-z` are not options of `cctabs send`. Nothing was run. See `cctabs send --help`. If it is part of the message, put the message after `--`: cctabs send <tab> -- <text>."
            ),
            other => panic!("{other:?}"),
        }
    }

    #[test]
    fn required_positional_and_bad_number() {
        assert_eq!(parse("send", SEND, &argv(&["send"])), Parsed::Invalid("Positional argument 'target' is required".into()));
        assert_eq!(
            parse("send", SEND, &argv(&["send", "t", "--draft-wait", "abc"])),
            Parsed::Invalid("Optional argument '--draft-wait' should be 'number'".into())
        );
        assert_eq!(parse("send", SEND, &argv(&["send", "--help"])), Parsed::Help);
    }
}
