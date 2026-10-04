//! Safe wrappers around libc / unsafe OS primitives.
//!
//! All `unsafe` code outside `pty.rs` is consolidated here so that every
//! other module can `#![forbid(unsafe_code)]`.

#![allow(unsafe_code)]

/// Get the current user's UID.
#[must_use]
pub fn getuid() -> u32 {
    unsafe { libc::getuid() }
}

/// Send a signal to a single process, rejecting process-group selectors.
pub fn kill(pid: i32, sig: i32) -> std::io::Result<()> {
    if pid <= 0 {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidInput,
            "process ID must be positive",
        ));
    }
    let ret = unsafe { libc::kill(pid as libc::pid_t, sig) };
    if ret == 0 {
        Ok(())
    } else {
        Err(std::io::Error::last_os_error())
    }
}

/// Get the system page size.
#[must_use]
pub fn page_size() -> u64 {
    // `sysconf(_SC_PAGESIZE)` always returns a positive page size on any system
    // we run on, so the sign is never lost.
    #[allow(clippy::cast_sign_loss)]
    let size = unsafe { libc::sysconf(libc::_SC_PAGESIZE) as u64 };
    size
}

/// Query the terminal size (rows, cols) of stdout.
#[must_use]
pub fn terminal_size() -> Option<(u16, u16)> {
    use libc::{TIOCGWINSZ, winsize};
    use std::os::unix::io::AsRawFd;

    let fd = std::io::stdout().as_raw_fd();
    let mut ws: winsize = unsafe { std::mem::zeroed() };
    let result = unsafe { libc::ioctl(fd, TIOCGWINSZ, &mut ws) };
    if result == 0 && ws.ws_row > 0 && ws.ws_col > 0 {
        Some((ws.ws_row, ws.ws_col))
    } else {
        None
    }
}

#[cfg(test)]
mod tests {
    use super::kill;

    #[test]
    fn rejects_process_group_selectors() {
        // Signal zero probes existence without delivering any signal, even if
        // this regression accidentally reaches libc.
        for pid in [i32::MIN, -1, 0] {
            assert_eq!(
                kill(pid, 0)
                    .expect_err("group selectors must be rejected")
                    .kind(),
                std::io::ErrorKind::InvalidInput
            );
        }
    }

    #[test]
    fn signals_single_child() {
        use std::os::unix::process::ExitStatusExt;

        let mut child = std::process::Command::new("sleep")
            .arg("30")
            .spawn()
            .expect("spawn signal test child");
        let pid = i32::try_from(child.id()).expect("child PID fits i32");
        kill(pid, 0).expect("child exists before signalling");
        let result = kill(pid, libc::SIGTERM);
        if result.is_err() {
            let _ = child.kill();
        }
        let status = child.wait().expect("reap signal test child");
        result.expect("deliver SIGTERM to the child");
        assert_eq!(status.signal(), Some(libc::SIGTERM));
    }
}
