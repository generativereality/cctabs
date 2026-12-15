//! Port of `src/core/tab-exit.ts`: waiting until a closed tab's process has actually exited.

use std::time::{Duration, Instant};

use crate::core::adapter::TerminalAdapter;

/// True while a pid exists and we're allowed to signal it.
#[cfg(unix)]
pub fn pid_alive(pid: u32) -> bool {
    // Signal 0 checks for existence without delivering anything.
    let Ok(p) = libc::pid_t::try_from(pid) else { return false };
    // SAFETY: kill with signal 0 sends nothing; it only checks the pid.
    if unsafe { libc::kill(p, 0) } == 0 {
        return true;
    }
    // EPERM means it exists but belongs to someone else — still alive.
    std::io::Error::last_os_error().raw_os_error() == Some(libc::EPERM)
}

/// True while a pid exists and we're allowed to signal it. What Node's `process.kill(pid, 0)` does on Windows (libuv's
/// `uv_kill`): open the process, and it is alive while its exit code is still `STILL_ACTIVE`; access denied (EPERM)
/// means it exists.
#[cfg(windows)]
pub fn pid_alive(pid: u32) -> bool {
    type Handle = *mut core::ffi::c_void;
    #[link(name = "kernel32")]
    extern "system" {
        fn OpenProcess(access: u32, inherit: i32, pid: u32) -> Handle;
        fn GetExitCodeProcess(h: Handle, code: *mut u32) -> i32;
        fn CloseHandle(h: Handle) -> i32;
        fn GetLastError() -> u32;
    }
    const PROCESS_QUERY_LIMITED_INFORMATION: u32 = 0x1000;
    const ERROR_ACCESS_DENIED: u32 = 5;
    const STILL_ACTIVE: u32 = 259;
    // SAFETY: plain Win32 calls on a handle we own and close.
    unsafe {
        let h = OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, 0, pid);
        if h.is_null() {
            return GetLastError() == ERROR_ACCESS_DENIED;
        }
        let mut code = 0u32;
        let ok = GetExitCodeProcess(h, &mut code) != 0;
        CloseHandle(h);
        !ok || code == STILL_ACTIVE
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct TabExitResult {
    /// The tab is gone from the terminal's tab list.
    pub tab_gone: bool,
    /// The process that was running in it is gone too.
    pub process_gone: bool,
}

/// Wait until a tab is closed *and* the process that was in it has actually exited.
///
/// Closing a tab is not the same event as its process finishing, and the gap is long enough to lose data in. A
/// closing Claude Code writes a metadata trailer — `custom-title`, `agent-name`, `permission-mode` — to its transcript
/// path on the way out. Anything that closes a tab and then immediately moves that transcript will find the trailer
/// recreated at the old path a moment later, with a fresh mtime and a `customTitle`: exactly the artefact that
/// shadows the session on the next resolve.
///
/// So both halves are checked. The tab disappearing is the terminal's answer; the pid disappearing is the process's,
/// and it is the one that matters. Returns what was actually observed rather than failing, so callers can decide
/// whether to proceed or bail. TS defaults: `timeout_ms = 20_000`, `poll_ms = 250`.
pub fn wait_for_tab_exit(adapter: &dyn TerminalAdapter, tab_id: &str, pid: Option<u32>, timeout_ms: u64, poll_ms: u64) -> TabExitResult {
    let deadline = Instant::now() + Duration::from_millis(timeout_ms);
    let mut tab_gone = false;

    while Instant::now() < deadline {
        if !tab_gone {
            // A tab list that couldn't be read is no evidence the tab is gone — keep waiting. (It used to come back
            // empty, which read as "closed".)
            if let Ok(blocks) = adapter.blocks_list() {
                tab_gone = !blocks.iter().any(|b| b.tabid == tab_id || b.blockid == tab_id);
            }
        }
        // No pid to watch (backend doesn't report one, or there was no process): the tab vanishing is all the
        // evidence available.
        if tab_gone && pid.map(|p| !pid_alive(p)).unwrap_or(true) {
            return TabExitResult { tab_gone: true, process_gone: true };
        }
        std::thread::sleep(Duration::from_millis(poll_ms));
    }

    TabExitResult { tab_gone, process_gone: match pid { None => tab_gone, Some(p) => !pid_alive(p) } }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::core::adapter::required_stubs;
    use crate::types::Block;
    use std::sync::Mutex;

    fn tab(id: &str) -> Block {
        Block { blockid: id.into(), tabid: id.into(), view: "term".into(), ..Default::default() }
    }

    /// An adapter whose tab list follows a script: a list, or `None` for a read that failed.
    struct Scripted {
        reads: Vec<Option<Vec<Block>>>,
        i: Mutex<usize>,
    }
    impl TerminalAdapter for Scripted {
        fn blocks_list(&self) -> anyhow::Result<Vec<Block>> {
            let mut i = self.i.lock().unwrap();
            let r = self.reads[(*i).min(self.reads.len() - 1)].clone();
            *i += 1;
            r.ok_or_else(|| anyhow::anyhow!("Reading the tab list: the Tabby plugin did not answer"))
        }
        fn send_input(&self, _: &str, _: &str) -> anyhow::Result<serde_json::Value> {
            unimplemented!()
        }
        required_stubs!();
    }

    fn scripted(reads: Vec<Option<Vec<Block>>>) -> Scripted {
        Scripted { reads, i: Mutex::new(0) }
    }

    #[test]
    fn never_reads_a_failed_tab_list_read_as_the_tab_is_gone() {
        // The old silent [] made a timeout look like a closed tab — and profile-copy moves the transcript on the
        // strength of this answer.
        let r = wait_for_tab_exit(&scripted(vec![None]), "t1", None, 60, 10);
        assert_eq!(r, TabExitResult { tab_gone: false, process_gone: false });
    }

    #[test]
    fn keeps_waiting_through_failed_reads_and_sees_the_close_when_it_comes() {
        let r = wait_for_tab_exit(&scripted(vec![None, Some(vec![tab("t1")]), None, Some(vec![])]), "t1", None, 1000, 5);
        assert_eq!(r, TabExitResult { tab_gone: true, process_gone: true });
    }
}
