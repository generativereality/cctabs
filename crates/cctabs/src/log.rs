//! What `consola` did for the TypeScript cctabs, with `core/log-format.ts`'s tightening built in.
//!
//! Measured on consola 3 without a TTY (how agents run cctabs):
//! - `success` → stdout `✔ msg`, `info` → stdout `ℹ msg`, `log` → stdout `msg`, `start` → stdout `◐ msg`
//! - `warn` → stderr ` WARN  msg`, `error` → stderr ` ERROR  msg`
//!
//! consola pads a badge with blank lines; cctabs removed them (`log-format.ts`) so an error is the LAST line a
//! caller sees (`cctabs send … 2>&1 | tail -1`). Inline `` `code` `` loses its backticks, as consola renders it.
//! The ` ERROR ` badge stays: it is what people grep.

use std::io::Write;

/// consola's inline markdown: `` `x` `` is shown as `x`.
pub fn render(msg: &str) -> String {
    let mut out = String::with_capacity(msg.len());
    let mut chars = msg.chars().peekable();
    while let Some(c) = chars.next() {
        if c == '`' {
            // Only a closed pair loses its backticks.
            let rest: String = chars.clone().collect();
            if let Some(end) = rest.find('`') {
                if end > 0 {
                    out.push_str(&rest[..end]);
                    for _ in 0..rest[..end].chars().count() + 1 {
                        chars.next();
                    }
                    continue;
                }
            }
        }
        out.push(c);
    }
    out
}

/// `log-format.ts`'s `unpadBadge`, applied to the whole formatted line as cctabs did: one leading and one
/// trailing newline go (so `consola.log('Available backends:\n')` printed no blank line after it).
fn unpad(line: String) -> String {
    let s = line.strip_prefix('\n').unwrap_or(&line);
    let s = s.strip_suffix('\n').unwrap_or(s);
    s.to_string()
}

fn out(line: String) {
    let line = unpad(line);
    let mut o = std::io::stdout().lock();
    let _ = writeln!(o, "{line}");
}

fn err(line: String) {
    let line = unpad(line);
    let mut e = std::io::stderr().lock();
    let _ = writeln!(e, "{line}");
}

pub fn success(msg: impl AsRef<str>) {
    out(format!("✔ {}", render(msg.as_ref())));
}
pub fn info(msg: impl AsRef<str>) {
    out(format!("ℹ {}", render(msg.as_ref())));
}
pub fn start(msg: impl AsRef<str>) {
    out(format!("◐ {}", render(msg.as_ref())));
}
/// `consola.log`: the message as given, on stdout.
pub fn log(msg: impl AsRef<str>) {
    out(render(msg.as_ref()));
}
pub fn warn(msg: impl AsRef<str>) {
    err(format!(" WARN  {}", render(msg.as_ref())));
}
pub fn error(msg: impl AsRef<str>) {
    err(format!(" ERROR  {}", render(msg.as_ref())));
}

/// `consola.error(msg); process.exit(1)`, the commonest pair in the TypeScript.
pub fn fail(msg: impl AsRef<str>) -> ! {
    error(msg);
    std::process::exit(1)
}

#[cfg(test)]
mod tests {
    use super::render;

    #[test]
    fn backtick_pairs_are_dropped() {
        assert_eq!(render("see `cctabs send --help`."), "see cctabs send --help.");
        assert_eq!(render("a lone ` stays"), "a lone ` stays");
        assert_eq!(render("``"), "``");
    }
}
