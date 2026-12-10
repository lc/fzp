//! Minimal Unix `poll(2)` and `read(2)` wrappers shared by `process`, `ingest::stream`, and `tui::raw_tty`.

use std::ffi::{c_int, c_short, c_void};
use std::io;
use std::os::fd::RawFd;

const POLLIN: c_short = 0x0001;
const POLLNVAL: c_short = 0x0020;

#[cfg(any(
    target_os = "macos",
    target_os = "freebsd",
    target_os = "openbsd",
    target_os = "netbsd",
    target_os = "ios"
))]
type Nfds = std::ffi::c_uint;

#[cfg(not(any(
    target_os = "macos",
    target_os = "freebsd",
    target_os = "openbsd",
    target_os = "netbsd",
    target_os = "ios"
)))]
type Nfds = std::ffi::c_ulong;

#[repr(C)]
#[derive(Clone, Copy)]
struct PollFd {
    fd: c_int,
    events: c_short,
    revents: c_short,
}

const _: () = {
    assert!(std::mem::size_of::<PollFd>() == 8);
};

extern "C" {
    fn poll(fds: *mut PollFd, nfds: Nfds, timeout: c_int) -> c_int;
    fn read(fd: c_int, buf: *mut c_void, count: usize) -> isize;
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PollOutcome {
    Ready,
    Timeout,
    Interrupted,
    Closed,
}

/// Polls a single Unix file descriptor for readability (`POLLIN`) up to `timeout_ms`.
///
/// Treats `POLLHUP` as `Ready` so callers drain any buffered pipe bytes before observing EOF.
pub fn poll_readable(fd: RawFd, timeout_ms: i32) -> io::Result<PollOutcome> {
    let mut pfd = PollFd {
        fd,
        events: POLLIN,
        revents: 0,
    };
    // SAFETY: `pfd` is a valid, stack-allocated 1-element `PollFd` array matching the
    // platform POSIX `struct pollfd` ABI, and `nfds == 1`.
    let rc = unsafe { poll(&mut pfd, 1, timeout_ms) };
    if rc < 0 {
        let err = io::Error::last_os_error();
        if err.kind() == io::ErrorKind::Interrupted {
            return Ok(PollOutcome::Interrupted);
        }
        return Err(err);
    }
    if rc == 0 {
        return Ok(PollOutcome::Timeout);
    }
    if (pfd.revents & POLLNVAL) != 0 {
        return Ok(PollOutcome::Closed);
    }
    Ok(PollOutcome::Ready)
}

/// Reads up to `buf.len()` bytes from a borrowed Unix file descriptor without taking ownership.
pub fn read_fd(fd: RawFd, buf: &mut [u8]) -> io::Result<usize> {
    // SAFETY: `buf` is an exclusively borrowed writable slice of `buf.len()` bytes, and
    // `read(2)` validates `fd` in the kernel without taking ownership of it.
    let n = unsafe { read(fd as c_int, buf.as_mut_ptr() as *mut c_void, buf.len()) };
    if n < 0 {
        Err(io::Error::last_os_error())
    } else {
        Ok(n as usize)
    }
}
