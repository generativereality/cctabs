//! The cases of `src/core/log-format.test.ts`, against the built program. `log-format.ts` stripped the blank lines
//! consola padded a badge with; `log.rs` never writes them, so its `unpadBadge` cases have no function left to call.
//! What they protected is checked here: an error is the LAST line a caller sees (`cctabs … 2>&1 | tail -1`).

use std::process::Command;

#[test]
fn an_error_is_the_last_non_empty_line_of_stderr() {
    let home = tempfile::tempdir().unwrap();
    let mut cmd = Command::new(env!("CARGO_BIN_EXE_cctabs"));
    cmd.arg("no-such-command");
    for (k, v) in [("NO_UPDATE_NOTIFIER", std::ffi::OsStr::new("1")), ("HOME", home.path().as_os_str()), ("USERPROFILE", home.path().as_os_str())] {
        cmd.env(k, v);
    }
    let out = cmd.output().unwrap();
    assert_eq!(out.status.code(), Some(1));
    let err = String::from_utf8(out.stderr).unwrap();
    let lines: Vec<&str> = err.split('\n').collect();
    assert_eq!(lines.last(), Some(&"")); // the newline that ends the line
    assert!(lines[lines.len() - 2].starts_with(" ERROR  "), "{err:?}");
    assert!(lines[lines.len() - 2].contains("no-such-command"));
    assert!(!err.starts_with('\n'), "no blank line above the badge: {err:?}");
}
