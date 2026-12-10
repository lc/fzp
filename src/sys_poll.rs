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

/// Normalizes negative timeouts below `-1` to `-1` (infinite wait) so BSD/macOS `poll(2)`
/// (which rejects `timeout < -1` with `EINVAL`), Linux `poll(2)`, and `select(2)` agree.
#[inline]
fn clamp_timeout_ms(timeout_ms: i32) -> i32 {
    timeout_ms.max(-1)
}

/// Polls a single Unix file descriptor for readability (`POLLIN`) up to `timeout_ms`.
///
/// Returns `Ok(PollOutcome::Closed)` immediately if `fd < 0` (POSIX `poll(2)` otherwise
/// ignores negative descriptors and sleeps for `timeout_ms`). Treats `POLLHUP` as `Ready`
/// so callers drain any buffered pipe bytes before observing EOF.
pub fn poll_readable(fd: RawFd, timeout_ms: i32) -> io::Result<PollOutcome> {
    if fd < 0 {
        return Ok(PollOutcome::Closed);
    }
    let timeout = clamp_timeout_ms(timeout_ms);
    let mut pfd = PollFd {
        fd,
        events: POLLIN,
        revents: 0,
    };
    // SAFETY: `pfd` is a valid, stack-allocated 1-element `PollFd` array matching the
    // platform POSIX `struct pollfd` ABI, and `nfds == 1`.
    let rc = unsafe { poll(&mut pfd, 1, timeout) };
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

/// Polls a controlling-terminal (`/dev/tty`) descriptor for readability up to `timeout_ms`.
///
/// On macOS, XNU's cloning `/dev/tty` (`ctty`) device does not support `poll(2)` and always
/// reports `POLLNVAL`, so Darwin must wait with `select(2)` instead.
#[cfg(target_os = "macos")]
pub fn poll_tty_readable(fd: RawFd, timeout_ms: i32) -> io::Result<PollOutcome> {
    const FD_SETSIZE: usize = 1024;

    #[repr(C)]
    struct FdSet {
        fds_bits: [i32; FD_SETSIZE / 32],
    }

    #[repr(C)]
    struct Timeval {
        tv_sec: std::ffi::c_long,
        tv_usec: i32,
    }

    const _: () = {
        assert!(std::mem::size_of::<FdSet>() == 128);
        assert!(std::mem::size_of::<Timeval>() == 16);
    };

    extern "C" {
        fn select(
            nfds: c_int,
            readfds: *mut FdSet,
            writefds: *mut FdSet,
            errorfds: *mut FdSet,
            timeout: *mut Timeval,
        ) -> c_int;
    }

    if fd < 0 {
        return Ok(PollOutcome::Closed);
    }
    let fd_usize = fd as usize;
    if fd_usize >= FD_SETSIZE {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            format!("/dev/tty fd {fd} exceeds macOS FD_SETSIZE ({FD_SETSIZE})"),
        ));
    }

    let mut readfds = FdSet {
        fds_bits: [0; FD_SETSIZE / 32],
    };
    readfds.fds_bits[fd_usize / 32] |= 1i32 << (fd_usize % 32);

    let timeout = clamp_timeout_ms(timeout_ms);
    let mut tv = Timeval {
        tv_sec: (timeout.max(0) / 1000) as std::ffi::c_long,
        tv_usec: (timeout.max(0) % 1000) * 1000,
    };
    let tv_ptr = if timeout < 0 {
        std::ptr::null_mut()
    } else {
        &mut tv as *mut Timeval
    };

    // SAFETY: `fd < FD_SETSIZE` bounds the bit set in `readfds`, `nfds == fd + 1`,
    // `writefds`/`errorfds` are null, and `tv_ptr` is either null or points to a valid `Timeval`.
    let rc = unsafe {
        select(
            fd + 1,
            &mut readfds,
            std::ptr::null_mut(),
            std::ptr::null_mut(),
            tv_ptr,
        )
    };
    if rc < 0 {
        let err = io::Error::last_os_error();
        if err.kind() == io::ErrorKind::Interrupted {
            return Ok(PollOutcome::Interrupted);
        }
        if err.raw_os_error() == Some(9) {
            return Ok(PollOutcome::Closed);
        }
        return Err(err);
    }
    if rc == 0 {
        return Ok(PollOutcome::Timeout);
    }
    Ok(PollOutcome::Ready)
}

/// Polls a controlling-terminal (`/dev/tty`) descriptor for readability up to `timeout_ms`.
#[cfg(not(target_os = "macos"))]
pub fn poll_tty_readable(fd: RawFd, timeout_ms: i32) -> io::Result<PollOutcome> {
    poll_readable(fd, timeout_ms)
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

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Write;
    use std::os::fd::AsRawFd;
    use std::os::unix::net::UnixStream;
    use std::time::{Duration, Instant};

    #[test]
    fn negative_fd_returns_closed_immediately_without_sleeping() {
        let start = Instant::now();
        assert_eq!(poll_readable(-1, 5_000).unwrap(), PollOutcome::Closed);
        assert_eq!(poll_readable(-1, -1).unwrap(), PollOutcome::Closed);
        assert_eq!(poll_readable(-42, -500).unwrap(), PollOutcome::Closed);
        assert_eq!(poll_tty_readable(-1, 5_000).unwrap(), PollOutcome::Closed);
        assert_eq!(poll_tty_readable(-1, -1).unwrap(), PollOutcome::Closed);
        assert_eq!(poll_tty_readable(-42, -500).unwrap(), PollOutcome::Closed);
        assert!(start.elapsed() < Duration::from_secs(1));
    }

    #[test]
    fn timeout_below_minus_one_clamps_to_infinite_wait() {
        assert_eq!(clamp_timeout_ms(i32::MIN), -1);
        assert_eq!(clamp_timeout_ms(-500), -1);
        assert_eq!(clamp_timeout_ms(-1), -1);
        assert_eq!(clamp_timeout_ms(0), 0);
        assert_eq!(clamp_timeout_ms(25), 25);

        let (mut tx, rx) = UnixStream::pair().expect("create unix stream pair");
        tx.write_all(b"x").expect("write readiness byte");
        assert_eq!(
            poll_readable(rx.as_raw_fd(), -500).unwrap(),
            PollOutcome::Ready
        );
        assert_eq!(
            poll_tty_readable(rx.as_raw_fd(), -500).unwrap(),
            PollOutcome::Ready
        );
        assert_eq!(
            poll_readable(rx.as_raw_fd(), i32::MIN).unwrap(),
            PollOutcome::Ready
        );
        assert_eq!(
            poll_tty_readable(rx.as_raw_fd(), i32::MIN).unwrap(),
            PollOutcome::Ready
        );
    }

    #[test]
    fn zero_timeout_reports_timeout_when_descriptor_not_readable() {
        let (_tx, rx) = UnixStream::pair().expect("create unix stream pair");
        assert_eq!(
            poll_readable(rx.as_raw_fd(), 0).unwrap(),
            PollOutcome::Timeout
        );
        assert_eq!(
            poll_tty_readable(rx.as_raw_fd(), 0).unwrap(),
            PollOutcome::Timeout
        );
    }
}
