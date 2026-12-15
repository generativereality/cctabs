//! Port of `src/core/control-token.ts`: the Tabby plugin's control token.
//!
//! A random secret the plugin writes at startup to a file only this OS user can read, and requires on every API call
//! but /api/health. Same path as the plugin's `controlTokenPath()`; `CCTABS_CONTROL_TOKEN_FILE` overrides it on both
//! sides.
//!
//! Not ported from `control-token.test.ts`: the plugin request guard and `mintControlToken` cases. They test the
//! Tabby plugin's own code (`tabby-plugin/src/`), which stays JavaScript and keeps its tests there.

use std::path::PathBuf;

use crate::core::config::home_dir;

pub fn control_token_path() -> PathBuf {
    match std::env::var_os("CCTABS_CONTROL_TOKEN_FILE") {
        Some(p) => PathBuf::from(p),
        None => home_dir().join(".cctabs").join("control-token"),
    }
}

/// Read fresh on every call: the plugin mints a new token each time Tabby starts, and a long-running cctabs (`watch`)
/// outlives a Tabby restart. `None` when there is no file — an older plugin that wants no token, or a plugin that
/// could not write one.
pub fn read_control_token() -> Option<String> {
    let token = std::fs::read_to_string(control_token_path()).ok()?.trim().to_string();
    if token.is_empty() {
        None
    } else {
        Some(token)
    }
}

/// Headers for an HTTP request to the plugin: `[("authorization", "Bearer …")]`, or none.
pub fn auth_headers() -> Vec<(String, String)> {
    match read_control_token() {
        Some(t) => vec![("authorization".to_string(), format!("Bearer {t}"))],
        None => vec![],
    }
}

/// curl arguments plus stdin.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct CurlAuth {
    pub args: Vec<String>,
    pub input: Option<String>,
}

/// curl arguments plus stdin that send the token without putting it on the command line, where every process on the
/// machine could read it from `ps`. curl reads `--config -` from stdin; the header goes there.
pub fn curl_auth() -> CurlAuth {
    match read_control_token() {
        None => CurlAuth::default(),
        Some(t) => CurlAuth {
            args: vec!["--config".into(), "-".into()],
            input: Some(format!("header = \"Authorization: Bearer {t}\"\n")),
        },
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use std::sync::{Mutex, MutexGuard};

    /// Tests that set `CCTABS_CONTROL_TOKEN_FILE` take this, so they don't race.
    pub(crate) static ENV: Mutex<()> = Mutex::new(());

    const TOKEN: &str = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";

    struct TokenFile {
        _dir: tempfile::TempDir,
        path: PathBuf,
        _lock: MutexGuard<'static, ()>,
    }
    impl TokenFile {
        fn new(sub: &str) -> TokenFile {
            let lock = ENV.lock().unwrap_or_else(|e| e.into_inner());
            let dir = tempfile::tempdir().unwrap();
            let path = dir.path().join(sub).join("control-token");
            std::env::set_var("CCTABS_CONTROL_TOKEN_FILE", &path);
            TokenFile { _dir: dir, path, _lock: lock }
        }
    }
    impl Drop for TokenFile {
        fn drop(&mut self) {
            std::env::remove_var("CCTABS_CONTROL_TOKEN_FILE");
        }
    }

    #[test]
    fn is_read_back_by_the_cli() {
        // The plugin mints it (tabby-plugin's own test checks the 0600 file); here we only read it back.
        let f = TokenFile::new("sub");
        std::fs::create_dir_all(f.path.parent().unwrap()).unwrap();
        std::fs::write(&f.path, format!("{TOKEN}\n")).unwrap();
        assert_eq!(read_control_token().as_deref(), Some(TOKEN));
        assert_eq!(auth_headers(), vec![("authorization".to_string(), format!("Bearer {TOKEN}"))]);
    }

    #[test]
    fn reads_as_no_token_when_there_is_no_file_so_an_old_plugin_keeps_working() {
        let _f = TokenFile::new("sub");
        assert_eq!(read_control_token(), None);
        assert_eq!(auth_headers(), vec![]);
        assert_eq!(curl_auth(), CurlAuth { args: vec![], input: None });
    }

    #[test]
    fn reaches_the_server_through_curl_stdin_never_argv() {
        use std::io::{BufRead, BufReader, Write};
        use std::net::TcpListener;
        use std::process::{Command, Stdio};

        let f = TokenFile::new("");
        std::fs::write(&f.path, format!("{TOKEN}\n")).unwrap();
        let auth = curl_auth();
        assert!(!auth.args.join(" ").contains(TOKEN));

        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        let server = std::thread::spawn(move || {
            let (mut s, _) = listener.accept().unwrap();
            let mut seen = None;
            let mut r = BufReader::new(s.try_clone().unwrap());
            loop {
                let mut line = String::new();
                if r.read_line(&mut line).unwrap_or(0) == 0 || line == "\r\n" {
                    break;
                }
                if let Some((k, v)) = line.split_once(':') {
                    if k.eq_ignore_ascii_case("authorization") {
                        seen = Some(v.trim().to_string());
                    }
                }
            }
            let _ = s.write_all(b"HTTP/1.1 200 OK\r\ncontent-length: 2\r\nconnection: close\r\n\r\n{}");
            seen
        });
        let mut child = Command::new("curl")
            .args(&auth.args)
            .args(["-fsS", "--max-time", "5", &format!("http://127.0.0.1:{port}/api/tabs")])
            .stdin(Stdio::piped())
            .stdout(Stdio::null())
            .spawn()
            .expect("curl");
        child.stdin.take().unwrap().write_all(auth.input.unwrap().as_bytes()).unwrap();
        child.wait().unwrap();
        assert_eq!(server.join().unwrap(), Some(format!("Bearer {TOKEN}")));
    }
}
