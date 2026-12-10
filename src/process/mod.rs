//! Subprocess execution, process-group lifecycle safety, and async preview streaming.
//!
//! Centralizes POSIX process-control syscalls (`kill`, `pipe`, `isatty`, `open`, `dup2`, `close`)
//! in `mod sys` so `group`, `executor`, and `preview` remain free of raw FFI.

pub mod executor;
pub mod group;
pub mod preview;
#[cfg(test)]
mod tests;

pub use executor::{MockActionExecutor, PosixActionExecutor, RecordedAction};
pub use group::{ManagedProcessGroup, ProcessGroupRegistry};
pub use preview::{AsyncPreviewRunner, MockPreviewRunner, MAX_PREVIEW_BYTES, MAX_PREVIEW_LINES};

#[cfg(unix)]
use std::io;
use std::process::Command;

#[cfg(unix)]
mod sys {
    use std::ffi::{c_char, c_int};

    pub const SIGKILL: c_int = 9;
    pub const O_RDONLY: c_int = 0;

    extern "C" {
        pub fn kill(pid: c_int, sig: c_int) -> c_int;
        pub fn isatty(fd: c_int) -> c_int;
        pub fn open(path: *const c_char, oflag: c_int, ...) -> c_int;
        pub fn dup2(oldfd: c_int, newfd: c_int) -> c_int;
        pub fn close(fd: c_int) -> c_int;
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
    pub fn raw_cloexec_pipe(fds: &mut [c_int; 2]) -> std::io::Result<()> {
        const O_CLOEXEC: c_int = 0o2000000;
        extern "C" {
            fn pipe2(fds: *mut c_int, flags: c_int) -> c_int;
        }
        // SAFETY: `fds` is a writable 2-element `c_int` array matching the Linux `pipe2(2)` ABI.
        if unsafe { pipe2(fds.as_mut_ptr(), O_CLOEXEC) } != 0 {
            return Err(std::io::Error::last_os_error());
        }
        Ok(())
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
    pub fn raw_cloexec_pipe(fds: &mut [c_int; 2]) -> std::io::Result<()> {
        const F_SETFD: c_int = 2;
        const FD_CLOEXEC: c_int = 1;
        extern "C" {
            fn pipe(fds: *mut c_int) -> c_int;
            fn fcntl(fd: c_int, cmd: c_int, ...) -> c_int;
        }
        // SAFETY: `fds` is a writable 2-element `c_int` array matching the POSIX `pipe(2)` ABI.
        if unsafe { pipe(fds.as_mut_ptr()) } != 0 {
            return Err(std::io::Error::last_os_error());
        }
        for &fd in fds.iter() {
            // SAFETY: `fd` is an open descriptor just returned by `pipe(2)`, and `F_SETFD`
            // accepts a single `c_int` flag argument (`FD_CLOEXEC`).
            if unsafe { fcntl(fd, F_SETFD, FD_CLOEXEC) } != 0 {
                let err = std::io::Error::last_os_error();
                // SAFETY: Both descriptors were opened by `pipe(2)` and have not been wrapped
                // or closed yet; close each once without retrying on `EINTR`.
                unsafe {
                    let _ = close(fds[0]);
                    let _ = close(fds[1]);
                }
                return Err(err);
            }
        }
        Ok(())
    }
}

/// Builds a shell command executing `cmd` via `/bin/sh -c` on Unix (avoiding
/// interactive shell rc startup overhead and non-POSIX `$SHELL` syntax).
pub fn shell_command(cmd: &str) -> Command {
    #[cfg(unix)]
    {
        let mut c = Command::new("/bin/sh");
        c.arg("-c").arg(cmd);
        c
    }
    #[cfg(not(unix))]
    {
        let mut c = Command::new("cmd");
        c.arg("/C").arg(cmd);
        c
    }
}

/// Places the spawned child into its own process group (`pgid == pid`) so
/// `kill_process_group(child.id())` terminates the entire descendant tree.
pub fn set_new_process_group(cmd: &mut Command) {
    #[cfg(unix)]
    {
        use std::os::unix::process::CommandExt;
        cmd.process_group(0);
    }
    #[cfg(not(unix))]
    {
        let _ = cmd;
    }
}

/// Sends `SIGKILL` to process group `-pid`. Rejects `pid <= 1` and out-of-range
/// values so `kill(0, ...)` (caller's own group) and `kill(-1, ...)` (all user
/// processes) can never be invoked. Callers must invoke this before reaping the
/// child (`child.wait()`) to avoid signaling a reused PID.
pub fn kill_process_group(pid: u32) {
    #[cfg(unix)]
    {
        if pid <= 1 || pid > i32::MAX as u32 {
            return;
        }
        let pgid = -(pid as i32);
        // SAFETY: The guard above ensures `2 <= pid <= i32::MAX`, so `pgid <= -2` targets
        // only the child process group and never `0` or `-1`.
        unsafe {
            let _ = sys::kill(pgid, sys::SIGKILL);
        }
    }
    #[cfg(not(unix))]
    {
        let _ = pid;
    }
}

/// Reconnects stdin (fd 0) to `/dev/tty` (`O_RDONLY`) when fd 0 is not a TTY,
/// preserving stdout (fd 1) and stderr (fd 2) for `become(...)` replacement processes.
#[cfg(unix)]
pub(crate) fn reconnect_stdin_to_tty() {
    // SAFETY: `isatty(0)` takes no pointers and queries fd 0 in the kernel.
    if unsafe { sys::isatty(0) } != 0 {
        return;
    }
    // SAFETY: `c"/dev/tty"` is a static NUL-terminated C string and `O_RDONLY` does not
    // include `O_CREAT`, so no variadic `mode` argument is read.
    let tty_fd = unsafe { sys::open(c"/dev/tty".as_ptr(), sys::O_RDONLY) };
    if tty_fd < 0 {
        return;
    }
    if tty_fd != 0 {
        loop {
            // SAFETY: `tty_fd` is an open descriptor just returned by `open(2)`.
            if unsafe { sys::dup2(tty_fd, 0) } >= 0 {
                break;
            }
            if io::Error::last_os_error().kind() != io::ErrorKind::Interrupted {
                break;
            }
        }
        if tty_fd > 2 {
            // SAFETY: `tty_fd` is a freshly opened descriptor > 2 not shared elsewhere;
            // close once without retrying on `EINTR` (POSIX/Darwin close semantics).
            unsafe {
                let _ = sys::close(tty_fd);
            }
        }
    }
}

/// Creates a `(read_file, write_fd)` pipe with `FD_CLOEXEC` set on both ends.
#[cfg(unix)]
pub(crate) fn create_cloexec_pipe() -> io::Result<(std::fs::File, std::os::fd::OwnedFd)> {
    use std::os::fd::{FromRawFd, OwnedFd};

    let mut fds = [-1 as std::ffi::c_int; 2];
    sys::raw_cloexec_pipe(&mut fds)?;
    // SAFETY: `raw_cloexec_pipe` succeeded and returned `fds[0]` as a newly owned open read end.
    let read_file = unsafe { std::fs::File::from_raw_fd(fds[0]) };
    // SAFETY: `fds[1]` is the distinct, newly owned open write end returned by `raw_cloexec_pipe`.
    let write_fd = unsafe { OwnedFd::from_raw_fd(fds[1]) };
    Ok((read_file, write_fd))
}
