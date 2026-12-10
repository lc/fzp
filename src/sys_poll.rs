//! Minimal Unix `poll(2)`, `select(2)`, `read(2)`, and `WakePipe` wrappers shared by
//! `process`, `ingest::stream`, `tui::raw_tty`, and `pipeline::interactive`.

use std::ffi::{c_int, c_short, c_void};
use std::io;
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd, RawFd};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;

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
    fn write(fd: c_int, buf: *const c_void, count: usize) -> isize;
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PollOutcome {
    Ready,
    Timeout,
    Interrupted,
    Closed,
}

/// Multiplexed readiness outcome distinguishing `/dev/tty` readability from cross-thread
/// `WakePipe` wakeups (required under `VMIN=0, VTIME=0` so async wakeups never read `tty_fd`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TtyPollOutcome {
    Ready { tty: bool, wake: bool },
    Timeout,
    Interrupted,
    Closed,
}

struct WakeInner {
    /// Both pipe ends live inside the same `Arc` so `write_fd` never observes a closed
    /// `read_fd` (`EPIPE` / `SIGPIPE` is structurally impossible during teardown).
    read_fd: OwnedFd,
    write_fd: OwnedFd,
    pending: AtomicBool,
}

/// Consumer-side handle to a non-blocking, close-on-exec cross-thread wakeup self-pipe.
#[derive(Clone)]
pub struct WakePipe {
    inner: Arc<WakeInner>,
}

/// Producer-side handle to signal the UI thread's `select(2)` / `poll(2)` wait.
#[derive(Clone)]
pub struct WakeHandle {
    inner: Arc<WakeInner>,
}

#[cfg(all(
    target_os = "linux",
    any(
        target_arch = "x86_64",
        target_arch = "aarch64",
        target_arch = "riscv64",
        target_arch = "arm",
        target_arch = "x86"
    )
))]
fn create_nonblocking_cloexec_pipe() -> io::Result<(OwnedFd, OwnedFd)> {
    const O_CLOEXEC: c_int = 0o2000000;
    const O_NONBLOCK: c_int = 0o4000;
    extern "C" {
        fn pipe2(fds: *mut c_int, flags: c_int) -> c_int;
    }
    let mut fds = [-1 as c_int; 2];
    // SAFETY: `fds` is a writable 2-element `c_int` array matching Linux `pipe2(2)`.
    if unsafe { pipe2(fds.as_mut_ptr(), O_CLOEXEC | O_NONBLOCK) } != 0 {
        return Err(io::Error::last_os_error());
    }
    // SAFETY: `pipe2` succeeded and returned two freshly opened, uniquely owned descriptors.
    unsafe { Ok((OwnedFd::from_raw_fd(fds[0]), OwnedFd::from_raw_fd(fds[1]))) }
}

#[cfg(not(all(
    target_os = "linux",
    any(
        target_arch = "x86_64",
        target_arch = "aarch64",
        target_arch = "riscv64",
        target_arch = "arm",
        target_arch = "x86"
    )
)))]
fn create_nonblocking_cloexec_pipe() -> io::Result<(OwnedFd, OwnedFd)> {
    const F_SETFD: c_int = 2;
    const FD_CLOEXEC: c_int = 1;
    const F_GETFL: c_int = 3;
    const F_SETFL: c_int = 4;
    #[cfg(any(
        target_os = "macos",
        target_os = "freebsd",
        target_os = "openbsd",
        target_os = "netbsd",
        target_os = "ios"
    ))]
    const O_NONBLOCK: c_int = 0x0004;
    #[cfg(not(any(
        target_os = "macos",
        target_os = "freebsd",
        target_os = "openbsd",
        target_os = "netbsd",
        target_os = "ios"
    )))]
    const O_NONBLOCK: c_int = 0o4000;

    extern "C" {
        fn pipe(fds: *mut c_int) -> c_int;
        fn fcntl(fd: c_int, cmd: c_int, ...) -> c_int;
        fn close(fd: c_int) -> c_int;
    }

    let mut fds = [-1 as c_int; 2];
    // SAFETY: `fds` is a writable 2-element `c_int` array matching POSIX `pipe(2)`.
    if unsafe { pipe(fds.as_mut_ptr()) } != 0 {
        return Err(io::Error::last_os_error());
    }
    for &fd in &fds {
        // SAFETY: `fd` is an open pipe descriptor just returned by `pipe(2)`.
        let set_cloexec_ok = unsafe { fcntl(fd, F_SETFD, FD_CLOEXEC) } == 0;
        // SAFETY: `F_GETFL` takes no extra variadic argument on an open descriptor.
        let flags = unsafe { fcntl(fd, F_GETFL) };
        let set_nb_ok = if set_cloexec_ok && flags >= 0 {
            // SAFETY: `F_SETFL` takes a single `c_int` flags argument.
            let rc = unsafe { fcntl(fd, F_SETFL, flags | O_NONBLOCK) };
            rc == 0
        } else {
            false
        };
        if !set_nb_ok {
            let err = io::Error::last_os_error();
            // SAFETY: Both descriptors are uniquely owned here and not yet wrapped in `OwnedFd`.
            unsafe {
                let _ = close(fds[0]);
                let _ = close(fds[1]);
            }
            return Err(err);
        }
    }
    // SAFETY: Both descriptors are valid, uniquely owned, non-blocking, and close-on-exec.
    unsafe { Ok((OwnedFd::from_raw_fd(fds[0]), OwnedFd::from_raw_fd(fds[1]))) }
}

impl WakePipe {
    pub fn new() -> io::Result<Self> {
        let (read_fd, write_fd) = create_nonblocking_cloexec_pipe()?;
        Ok(Self {
            inner: Arc::new(WakeInner {
                read_fd,
                write_fd,
                pending: AtomicBool::new(false),
            }),
        })
    }

    #[inline]
    pub fn handle(&self) -> WakeHandle {
        WakeHandle {
            inner: Arc::clone(&self.inner),
        }
    }

    #[inline]
    pub fn read_raw_fd(&self) -> RawFd {
        self.inner.read_fd.as_raw_fd()
    }

    /// Drains all queued wakeup bytes until `EAGAIN`, then clears the `SeqCst` pending latch.
    ///
    /// Draining strictly BEFORE clearing `pending` guarantees zero lost wakeups when callers
    /// inspect their latest-wins slots immediately after `drain()`.
    pub fn drain(&self) {
        let fd = self.inner.read_fd.as_raw_fd();
        let mut buf = [0u8; 64];
        loop {
            match read_fd(fd, &mut buf) {
                Ok(0) => break,
                Ok(_) => continue,
                Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
                Err(e) if e.kind() == io::ErrorKind::WouldBlock => break,
                Err(_) => break,
            }
        }
        self.inner.pending.store(false, Ordering::SeqCst);
    }
}

impl WakeHandle {
    /// Signals the consumer thread if no wakeup byte is currently latched.
    /// Call strictly AFTER publishing state into the target mutex/slot.
    #[inline]
    pub fn wake(&self) {
        if !self.inner.pending.swap(true, Ordering::SeqCst) {
            let fd = self.inner.write_fd.as_raw_fd();
            let byte = [1u8; 1];
            loop {
                // SAFETY: `fd` is owned by `self.inner.write_fd` for the entire lifetime of
                // `WakeInner`, and `byte` is a valid 1-byte readable buffer.
                let rc = unsafe { write(fd as c_int, byte.as_ptr() as *const c_void, 1) };
                if rc >= 0 {
                    break;
                }
                let err = io::Error::last_os_error();
                if err.kind() == io::ErrorKind::Interrupted {
                    continue;
                }
                // `WouldBlock` means the pipe buffer is already non-empty (consumer will wake).
                break;
            }
        }
    }
}

/// Normalizes negative timeouts below `-1` to `-1` (infinite wait) so BSD/macOS `poll(2)`
/// (which rejects `timeout < -1` with `EINVAL`), Linux `poll(2)`, and `select(2)` agree.
#[inline]
fn clamp_timeout_ms(timeout_ms: i32) -> i32 {
    timeout_ms.max(-1)
}

/// Polls a single Unix file descriptor for readability (`POLLIN`) up to `timeout_ms`.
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

/// Polls `/dev/tty` and an optional `WakePipe` read descriptor for readability up to `timeout_ms`.
///
/// On macOS, XNU `/dev/tty` returns `POLLNVAL` under `poll(2)`, so Darwin uses `select(2)`.
/// If `wake_fd >= FD_SETSIZE (1024)` while `tty_fd < 1024`, falls back to non-blocking
/// `poll_readable(wake_fd, 0)` with a bounded `<= 10 ms` `select` slice.
#[cfg(target_os = "macos")]
pub fn poll_tty_or_wake_readable(
    tty_fd: RawFd,
    wake_fd: Option<RawFd>,
    timeout_ms: i32,
) -> io::Result<TtyPollOutcome> {
    const FD_SETSIZE: usize = 1024;
    const HIGH_WAKE_FD_SLICE_MS: i32 = 10;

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

    if tty_fd < 0 {
        return Ok(TtyPollOutcome::Closed);
    }
    let tty_usize = tty_fd as usize;
    if tty_usize >= FD_SETSIZE {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            format!("/dev/tty fd {tty_fd} exceeds macOS FD_SETSIZE ({FD_SETSIZE})"),
        ));
    }

    let valid_wake = wake_fd.filter(|&fd| fd >= 0);
    let wake_in_select = valid_wake.filter(|&fd| (fd as usize) < FD_SETSIZE);
    let wake_fallback = valid_wake.filter(|&fd| (fd as usize) >= FD_SETSIZE);

    if let Some(wfd) = wake_fallback {
        if matches!(poll_readable(wfd, 0), Ok(PollOutcome::Ready)) {
            return Ok(TtyPollOutcome::Ready {
                tty: false,
                wake: true,
            });
        }
    }

    let mut readfds = FdSet {
        fds_bits: [0; FD_SETSIZE / 32],
    };
    readfds.fds_bits[tty_usize / 32] |= 1i32 << (tty_usize % 32);
    let mut max_fd = tty_fd;
    if let Some(wfd) = wake_in_select {
        let wu = wfd as usize;
        readfds.fds_bits[wu / 32] |= 1i32 << (wu % 32);
        if wfd > max_fd {
            max_fd = wfd;
        }
    }

    let mut timeout = clamp_timeout_ms(timeout_ms);
    if wake_fallback.is_some() && !(0..=HIGH_WAKE_FD_SLICE_MS).contains(&timeout) {
        timeout = HIGH_WAKE_FD_SLICE_MS;
    }

    let mut tv = Timeval {
        tv_sec: (timeout.max(0) / 1000) as std::ffi::c_long,
        tv_usec: (timeout.max(0) % 1000) * 1000,
    };
    let tv_ptr = if timeout < 0 {
        std::ptr::null_mut()
    } else {
        &mut tv as *mut Timeval
    };

    // SAFETY: Every set bit is `< FD_SETSIZE`, `max_fd + 1 <= FD_SETSIZE`, `writefds`/`errorfds`
    // are null, and `tv_ptr` is null or points to a valid `Timeval`.
    let rc = unsafe {
        select(
            max_fd + 1,
            &mut readfds,
            std::ptr::null_mut(),
            std::ptr::null_mut(),
            tv_ptr,
        )
    };
    if rc < 0 {
        let err = io::Error::last_os_error();
        if err.kind() == io::ErrorKind::Interrupted {
            return Ok(TtyPollOutcome::Interrupted);
        }
        if err.raw_os_error() == Some(9) {
            return Ok(TtyPollOutcome::Closed);
        }
        return Err(err);
    }
    if rc == 0 {
        if let Some(wfd) = wake_fallback {
            if matches!(poll_readable(wfd, 0), Ok(PollOutcome::Ready)) {
                return Ok(TtyPollOutcome::Ready {
                    tty: false,
                    wake: true,
                });
            }
        }
        return Ok(TtyPollOutcome::Timeout);
    }

    let tty_ready = (readfds.fds_bits[tty_usize / 32] & (1i32 << (tty_usize % 32))) != 0;
    let wake_ready = if let Some(wfd) = wake_in_select {
        let wu = wfd as usize;
        (readfds.fds_bits[wu / 32] & (1i32 << (wu % 32))) != 0
    } else if let Some(wfd) = wake_fallback {
        matches!(poll_readable(wfd, 0), Ok(PollOutcome::Ready))
    } else {
        false
    };
    Ok(TtyPollOutcome::Ready {
        tty: tty_ready,
        wake: wake_ready,
    })
}

/// Polls `/dev/tty` and an optional `WakePipe` read descriptor via POSIX `poll(2)`.
#[cfg(not(target_os = "macos"))]
pub fn poll_tty_or_wake_readable(
    tty_fd: RawFd,
    wake_fd: Option<RawFd>,
    timeout_ms: i32,
) -> io::Result<TtyPollOutcome> {
    if tty_fd < 0 {
        return Ok(TtyPollOutcome::Closed);
    }
    let timeout = clamp_timeout_ms(timeout_ms);
    let mut pfds = [
        PollFd {
            fd: tty_fd,
            events: POLLIN,
            revents: 0,
        },
        PollFd {
            fd: wake_fd.unwrap_or(-1),
            events: POLLIN,
            revents: 0,
        },
    ];
    let nfds: Nfds = if wake_fd.is_some_and(|fd| fd >= 0) {
        2
    } else {
        1
    };
    // SAFETY: `pfds` is a valid stack array of 2 `PollFd`s and `nfds <= 2`.
    let rc = unsafe { poll(pfds.as_mut_ptr(), nfds, timeout) };
    if rc < 0 {
        let err = io::Error::last_os_error();
        if err.kind() == io::ErrorKind::Interrupted {
            return Ok(TtyPollOutcome::Interrupted);
        }
        return Err(err);
    }
    if rc == 0 {
        return Ok(TtyPollOutcome::Timeout);
    }
    if (pfds[0].revents & POLLNVAL) != 0 {
        return Ok(TtyPollOutcome::Closed);
    }
    let tty_ready = pfds[0].revents != 0;
    let wake_ready = nfds == 2 && pfds[1].revents != 0;
    Ok(TtyPollOutcome::Ready {
        tty: tty_ready,
        wake: wake_ready,
    })
}

/// Polls a controlling-terminal (`/dev/tty`) descriptor for readability up to `timeout_ms`.
pub fn poll_tty_readable(fd: RawFd, timeout_ms: i32) -> io::Result<PollOutcome> {
    match poll_tty_or_wake_readable(fd, None, timeout_ms)? {
        TtyPollOutcome::Ready { .. } => Ok(PollOutcome::Ready),
        TtyPollOutcome::Timeout => Ok(PollOutcome::Timeout),
        TtyPollOutcome::Interrupted => Ok(PollOutcome::Interrupted),
        TtyPollOutcome::Closed => Ok(PollOutcome::Closed),
    }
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
    use std::os::unix::net::UnixStream;
    use std::sync::atomic::AtomicUsize;
    use std::thread;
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

    #[test]
    fn wake_pipe_distinguishes_wake_from_tty_and_survives_10k_stress_cycles() {
        let (_tty_tx, tty_rx) = UnixStream::pair().expect("unix stream pair");
        let pipe = WakePipe::new().expect("create WakePipe");
        let handle = pipe.handle();

        // Empty non-blocking drain must never block.
        pipe.drain();
        assert_eq!(
            poll_tty_or_wake_readable(tty_rx.as_raw_fd(), Some(pipe.read_raw_fd()), 0).unwrap(),
            TtyPollOutcome::Timeout
        );

        // Waking sets wake=true while tty=false (preventing false EOF reads on VMIN=0 tty).
        handle.wake();
        assert_eq!(
            poll_tty_or_wake_readable(tty_rx.as_raw_fd(), Some(pipe.read_raw_fd()), 100).unwrap(),
            TtyPollOutcome::Ready {
                tty: false,
                wake: true
            }
        );
        pipe.drain();
        assert_eq!(
            poll_tty_or_wake_readable(tty_rx.as_raw_fd(), Some(pipe.read_raw_fd()), 0).unwrap(),
            TtyPollOutcome::Timeout
        );

        // 10,000-cycle concurrent producer/consumer stress test verifying zero lost wakeups.
        const TARGET: usize = 10_000;
        let published = Arc::new(AtomicUsize::new(0));
        let pub_c = Arc::clone(&published);
        let h_c = handle.clone();
        let producer = thread::spawn(move || {
            for i in 1..=TARGET {
                pub_c.store(i, Ordering::Release);
                h_c.wake();
                if i % 64 == 0 {
                    thread::yield_now();
                }
            }
        });

        let mut observed = 0usize;
        let deadline = Instant::now() + Duration::from_secs(10);
        while observed < TARGET {
            assert!(
                Instant::now() < deadline,
                "lost wakeup in WakePipe stress test at {observed}/{TARGET}"
            );
            let cur = published.load(Ordering::Acquire);
            if cur > observed {
                observed = cur;
                continue;
            }
            match poll_tty_or_wake_readable(tty_rx.as_raw_fd(), Some(pipe.read_raw_fd()), 500)
                .unwrap()
            {
                TtyPollOutcome::Ready { wake: true, .. } => {
                    pipe.drain();
                    observed = published.load(Ordering::Acquire);
                }
                TtyPollOutcome::Timeout => {
                    observed = published.load(Ordering::Acquire);
                }
                _ => {}
            }
        }
        producer.join().unwrap();
        assert_eq!(observed, TARGET);
    }
}
