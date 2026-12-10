//! Raw `/dev/tty` implementation of `TerminalBackend` for macOS and Linux.
//!
//! Lifecycle:
//! - `open` opens `/dev/tty` directly (`O_RDWR | O_CLOEXEC`) so interactive I/O works even
//!   when stdin/stdout are pipes.
//! - `enter_raw_mode` is transactional: it saves the original `termios`, disables canonical
//!   mode, echo, signals, and XON/XOFF (`TCSADRAIN` with `EINTR` retries), installs a lock-free
//!   `SIGWINCH` handler, and initializes display geometry before marking `in_raw = true`. On
//!   failure, `SIGWINCH` and `termios` are rolled back so `Drop` never clears from stale state.
//!   - `ScreenMode::Alternate`: enters the alternate buffer (`\x1b[?1049h`), hides the
//!     cursor, and clears the full screen.
//!   - `ScreenMode::Inline`: queries the cursor row via DSR (`\x1b[6n`, falling back to the
//!     bottom of the screen on timeout), preserves any interleaved user keystrokes in
//!     `pending_bytes`, allocates `min_rows` (or preserved adaptive height) for adaptive specs,
//!     scrolls if needed, and clears from `origin_row` downward.
//! - `leave_raw_mode` restores cursor visibility, exits the alternate buffer or clears only the
//!   inline region without disturbing scrollback above `origin_row`, restores `SIGWINCH`, and
//!   restores `termios` with `TCSADRAIN` (retrying `EINTR` before clearing `orig_termios`) so
//!   unread user typeahead is preserved. `Drop` invokes `leave_raw_mode` and closes `/dev/tty`.

#[cfg(any(
    target_os = "macos",
    all(
        target_os = "linux",
        any(
            target_arch = "x86_64",
            target_arch = "aarch64",
            target_arch = "riscv64",
            target_arch = "arm"
        )
    )
))]
mod imp {
    use std::io;
    use std::os::fd::{AsRawFd, FromRawFd, OwnedFd, RawFd};
    use std::os::raw::{c_char, c_int, c_ulong, c_ushort, c_void};
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::time::{Duration, Instant};

    use crate::ports::{KeyCode, ScreenMode, TermEvent, TermSize, TerminalBackend};
    use crate::sys_poll::{
        poll_tty_or_wake_readable, poll_tty_readable, read_fd, PollOutcome, TtyPollOutcome,
        WakePipe,
    };
    use crate::tui::inline_geom::{AdaptiveTransition, EnterPlan, InlineGeometry};
    use crate::tui::key_decode::{
        decode_pending_bytes, decode_pending_nonblocking, extract_dsr_response, needs_followup,
    };

    static RESIZE_PENDING: AtomicBool = AtomicBool::new(false);

    extern "C" fn handle_sigwinch(_sig: c_int) {
        RESIZE_PENDING.store(true, Ordering::Relaxed);
    }

    #[cfg(target_os = "macos")]
    mod os {
        use super::*;
        pub const NCCS: usize = 20;
        pub const O_RDWR: c_int = 0x0002;
        pub const O_CLOEXEC: c_int = 0x1000000;
        pub const TCSADRAIN: c_int = 1;
        pub const ICANON: c_ulong = 0x100;
        pub const ECHO: c_ulong = 0x8;
        pub const ISIG: c_ulong = 0x80;
        pub const IEXTEN: c_ulong = 0x400;
        pub const ICRNL: c_ulong = 0x100;
        pub const IXON: c_ulong = 0x200;
        pub const VMIN: usize = 16;
        pub const VTIME: usize = 17;
        pub type IoctlReq = c_ulong;
        pub const TIOCGWINSZ: IoctlReq = 0x4008_7468;
        pub const SIGWINCH: c_int = 28;

        #[repr(C)]
        #[derive(Clone, Copy)]
        pub struct Termios {
            pub c_iflag: c_ulong,
            pub c_oflag: c_ulong,
            pub c_cflag: c_ulong,
            pub c_lflag: c_ulong,
            pub c_cc: [u8; NCCS],
            pub _pad: [u8; 4],
            pub c_ispeed: c_ulong,
            pub c_ospeed: c_ulong,
        }

        const _: () = assert!(std::mem::size_of::<Termios>() == 72);
    }

    #[cfg(target_os = "linux")]
    mod os {
        use super::*;
        pub const NCCS: usize = 32;
        pub const O_RDWR: c_int = 0x0002;
        pub const O_CLOEXEC: c_int = 0o2000000;
        pub const TCSADRAIN: c_int = 1;
        pub const ICANON: u32 = 0o0000002;
        pub const ECHO: u32 = 0o0000010;
        pub const ISIG: u32 = 0o0000001;
        pub const IEXTEN: u32 = 0o0100000;
        pub const ICRNL: u32 = 0o0000400;
        pub const IXON: u32 = 0o0002000;
        pub const VMIN: usize = 6;
        pub const VTIME: usize = 5;
        #[cfg(target_env = "musl")]
        pub type IoctlReq = c_int;
        #[cfg(not(target_env = "musl"))]
        pub type IoctlReq = c_ulong;
        pub const TIOCGWINSZ: IoctlReq = 0x5413;
        pub const SIGWINCH: c_int = 28;

        #[repr(C)]
        #[derive(Clone, Copy)]
        pub struct Termios {
            pub c_iflag: u32,
            pub c_oflag: u32,
            pub c_cflag: u32,
            pub c_lflag: u32,
            pub c_line: u8,
            pub c_cc: [u8; NCCS],
            pub _pad: [u8; 3],
            pub c_ispeed: u32,
            pub c_ospeed: u32,
        }

        const _: () = assert!(std::mem::size_of::<Termios>() == 60);
    }

    const SIG_ERR: usize = usize::MAX;
    const MAX_TCSETATTR_EINTR_RETRIES: usize = 16;

    #[repr(C)]
    #[derive(Clone, Copy, Default)]
    struct Winsize {
        ws_row: c_ushort,
        ws_col: c_ushort,
        ws_xpixel: c_ushort,
        ws_ypixel: c_ushort,
    }

    extern "C" {
        fn open(path: *const c_char, oflag: c_int, ...) -> c_int;
        fn write(fd: c_int, buf: *const c_void, count: usize) -> isize;
        fn isatty(fd: c_int) -> c_int;
        fn tcgetattr(fd: c_int, termios_p: *mut os::Termios) -> c_int;
        fn tcsetattr(fd: c_int, optional_actions: c_int, termios_p: *const os::Termios) -> c_int;
        fn ioctl(fd: c_int, request: os::IoctlReq, ...) -> c_int;
        fn signal(sig: c_int, handler: usize) -> usize;
    }

    pub fn stdin_is_tty() -> bool {
        // SAFETY: `isatty(0)` takes no pointers and queries the kernel for fd 0's TTY status.
        unsafe { isatty(0) != 0 }
    }

    fn set_termios_retry_eintr(fd: RawFd, action: c_int, termios: &os::Termios) -> io::Result<()> {
        for _ in 0..MAX_TCSETATTR_EINTR_RETRIES {
            // SAFETY: `fd` is an open `/dev/tty` descriptor owned by `RawTtyBackend` for the
            // duration of this call, and `termios` is a fully initialized platform `os::Termios`.
            if unsafe { tcsetattr(fd, action, termios) } == 0 {
                return Ok(());
            }
            let err = io::Error::last_os_error();
            if err.kind() == io::ErrorKind::Interrupted {
                continue;
            }
            return Err(err);
        }
        Err(io::Error::new(
            io::ErrorKind::Interrupted,
            "tcsetattr interrupted after maximum retries",
        ))
    }

    fn read_followup_bytes(raw_fd: RawFd, buf: &mut Vec<u8>, timeout_ms: u64) {
        let deadline = Instant::now() + Duration::from_millis(timeout_ms);
        while needs_followup(buf) {
            let now = Instant::now();
            if now >= deadline {
                break;
            }
            let rem_ms = (deadline - now).as_millis().min(timeout_ms as u128) as i32;
            match poll_tty_readable(raw_fd, rem_ms.max(1)) {
                Ok(PollOutcome::Ready) => {}
                Ok(PollOutcome::Interrupted) => continue,
                Ok(PollOutcome::Timeout | PollOutcome::Closed) | Err(_) => break,
            }
            let mut chunk = [0u8; 32];
            match read_fd(raw_fd, &mut chunk) {
                Ok(0) => break,
                Ok(n) => buf.extend_from_slice(&chunk[..n]),
                Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
                Err(_) => break,
            }
        }
    }

    /// Raw `/dev/tty` implementation of `TerminalBackend` for macOS and Linux.
    pub struct RawTtyBackend {
        fd: OwnedFd,
        orig_termios: Option<os::Termios>,
        prev_sigwinch: Option<usize>,
        in_raw: bool,
        geom: InlineGeometry,
        pending_bytes: Vec<u8>,
        consecutive_zero_reads: u8,
        wake_pipe: Option<WakePipe>,
    }

    impl RawTtyBackend {
        pub fn open() -> io::Result<Self> {
            // SAFETY: `c"/dev/tty"` is a static NUL-terminated C string and
            // `O_RDWR | O_CLOEXEC` does not set `O_CREAT`, so no `mode` vararg is read.
            let raw_fd = unsafe { open(c"/dev/tty".as_ptr(), os::O_RDWR | os::O_CLOEXEC) };
            if raw_fd < 0 {
                return Err(io::Error::last_os_error());
            }
            // SAFETY: `open` succeeded and returned a freshly opened, uniquely owned descriptor.
            let fd = unsafe { OwnedFd::from_raw_fd(raw_fd) };
            Ok(Self {
                fd,
                orig_termios: None,
                prev_sigwinch: None,
                in_raw: false,
                geom: InlineGeometry::default(),
                pending_bytes: Vec::with_capacity(1024),
                consecutive_zero_reads: 0,
                wake_pipe: None,
            })
        }

        fn write_all_tty(&self, mut data: &[u8]) -> io::Result<()> {
            let raw_fd = self.fd.as_raw_fd();
            while !data.is_empty() {
                // SAFETY: `raw_fd` is owned by `self.fd` for the duration of this call, and
                // `data` is readable for `data.len()` bytes.
                let n = unsafe { write(raw_fd, data.as_ptr() as *const c_void, data.len()) };
                if n < 0 {
                    let err = io::Error::last_os_error();
                    if err.kind() == io::ErrorKind::Interrupted {
                        continue;
                    }
                    return Err(err);
                }
                if n == 0 {
                    return Err(io::Error::new(
                        io::ErrorKind::WriteZero,
                        "zero-byte write to /dev/tty",
                    ));
                }
                data = &data[n as usize..];
            }
            Ok(())
        }

        fn query_cursor_position(&mut self) -> Option<(u16, u16)> {
            if self.write_all_tty(b"\x1b[6n").is_err() {
                return None;
            }
            let deadline = Instant::now() + Duration::from_millis(100);
            let mut buf = Vec::with_capacity(32);
            let mut result = None;
            let raw_fd = self.fd.as_raw_fd();

            while buf.len() < 4096 {
                let now = Instant::now();
                if now >= deadline {
                    break;
                }
                let rem_ms = (deadline - now).as_millis().min(100) as i32;
                match poll_tty_readable(raw_fd, rem_ms.max(1)) {
                    Ok(PollOutcome::Ready) => {}
                    Ok(PollOutcome::Interrupted) => continue,
                    Ok(PollOutcome::Timeout | PollOutcome::Closed) | Err(_) => break,
                }
                let mut chunk = [0u8; 64];
                let n = match read_fd(raw_fd, &mut chunk) {
                    Ok(0) => break,
                    Ok(n) => n,
                    Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
                    Err(_) => break,
                };
                buf.extend_from_slice(&chunk[..n]);
                if let Some(pos) = extract_dsr_response(&mut buf) {
                    result = Some(pos);
                    break;
                }
            }

            // Preserve any non-DSR user keystrokes read during the probe window.
            if !buf.is_empty() {
                self.pending_bytes.extend_from_slice(&buf);
            }
            result
        }

        fn init_display_for_raw_mode(&mut self) -> io::Result<EnterPlan> {
            let term_rows = self.size().rows.max(1);
            match self.geom.screen_mode {
                ScreenMode::Alternate => {
                    let plan = self.geom.plan_enter(term_rows, None);
                    self.write_all_tty(b"\x1b[?1049h\x1b[?25l\x1b[2J\x1b[H")?;
                    Ok(plan)
                }
                ScreenMode::Inline { .. } => {
                    let cur_row = self.query_cursor_position().map(|(r, _)| r);
                    let plan = self.geom.plan_enter(term_rows, cur_row);
                    if plan.scroll_lines > 0 {
                        let mut seq = Vec::with_capacity(40 + (plan.scroll_lines as usize) * 2);
                        // Move to bottom row so each CRLF scrolls upward by one line.
                        let _ =
                            io::Write::write_fmt(&mut seq, format_args!("\x1b[{};1H", term_rows));
                        for _ in 0..plan.scroll_lines {
                            seq.extend_from_slice(b"\r\n");
                        }
                        let _ = io::Write::write_fmt(
                            &mut seq,
                            format_args!("\x1b[{};1H\x1b[J\x1b[?25l", plan.origin_row),
                        );
                        self.write_all_tty(&seq)?;
                    } else {
                        let seq = format!("\x1b[{};1H\x1b[J\x1b[?25l", plan.origin_row);
                        self.write_all_tty(seq.as_bytes())?;
                    }
                    Ok(plan)
                }
            }
        }

        fn take_pending_resize(&mut self) -> Option<TermEvent> {
            if RESIZE_PENDING.swap(false, Ordering::Relaxed) {
                let sz = self.size();
                self.geom.handle_resize(sz.rows);
                Some(TermEvent::Resize(sz))
            } else {
                None
            }
        }

        fn decode_next_key(&mut self) -> Option<KeyCode> {
            let raw_fd = self.fd.as_raw_fd();
            decode_pending_bytes(&mut self.pending_bytes, |buf| {
                // Keep bare `Esc` snappy (10 ms), while allowing up to 60 ms for
                // mid-sequence multi-byte escapes (e.g. long CSI sequences split over SSH).
                let timeout_ms = if buf.len() >= 3 && buf[0] == 0x1b {
                    60
                } else {
                    10
                };
                read_followup_bytes(raw_fd, buf, timeout_ms);
            })
        }
    }

    impl TerminalBackend for RawTtyBackend {
        fn set_screen_mode(&mut self, mode: ScreenMode) {
            self.geom.set_screen_mode(mode);
        }

        fn inline_origin_row(&self) -> u16 {
            self.geom.inline_origin_row()
        }

        fn effective_rows(&self) -> u16 {
            self.geom.effective_rows(self.size().rows)
        }

        fn set_adaptive_rows(&mut self, rows: u16) -> io::Result<()> {
            let term_rows = self.size().rows.max(1);
            let Some(plan) = self.geom.plan_adaptive_rows(rows, term_rows) else {
                return Ok(());
            };

            if self.in_raw {
                match plan.transition {
                    AdaptiveTransition::None => {}
                    AdaptiveTransition::ShrinkClear { start_row, end_row } => {
                        let count = (end_row - start_row + 1) as usize;
                        let mut clear_buf = Vec::with_capacity(count * 16);
                        for r in start_row..=end_row {
                            let _ = io::Write::write_fmt(
                                &mut clear_buf,
                                format_args!("\x1b[{};1H\x1b[0m\x1b[K", r),
                            );
                        }
                        self.write_all_tty(&clear_buf)?;
                    }
                    AdaptiveTransition::GrowScroll { scroll_lines } => {
                        let mut scroll_buf = Vec::with_capacity(24 + (scroll_lines as usize) * 2);
                        let _ = io::Write::write_fmt(
                            &mut scroll_buf,
                            format_args!("\x1b[{};1H", term_rows),
                        );
                        for _ in 0..scroll_lines {
                            scroll_buf.extend_from_slice(b"\r\n");
                        }
                        self.write_all_tty(&scroll_buf)?;
                    }
                }
            }

            self.geom.commit_adaptive(plan);
            Ok(())
        }

        fn enter_raw_mode(&mut self) -> io::Result<()> {
            if self.in_raw {
                return Ok(());
            }
            let raw_fd = self.fd.as_raw_fd();
            let orig = if let Some(saved) = self.orig_termios {
                saved
            } else {
                // SAFETY: `os::Termios` is a `#[repr(C)]` POD struct of integer and byte-array
                // fields, so an all-zero bit pattern is valid.
                let mut saved = unsafe { std::mem::zeroed::<os::Termios>() };
                // SAFETY: `raw_fd` is owned by `self.fd` and `&mut saved` points to a valid,
                // aligned `os::Termios` matching the compile-time verified platform libc ABI.
                if unsafe { tcgetattr(raw_fd, &mut saved) } != 0 {
                    return Err(io::Error::last_os_error());
                }
                saved
            };

            let mut raw = orig;
            raw.c_iflag &= !(os::ICRNL | os::IXON);
            raw.c_lflag &= !(os::ICANON | os::ECHO | os::ISIG | os::IEXTEN);
            raw.c_cc[os::VMIN] = 0;
            raw.c_cc[os::VTIME] = 0;
            set_termios_retry_eintr(raw_fd, os::TCSADRAIN, &raw)?;

            // SAFETY: `handle_sigwinch` is an `extern "C"` function that performs only a
            // lock-free `AtomicBool::store`, which is async-signal-safe.
            let prev = unsafe { signal(os::SIGWINCH, handle_sigwinch as *const () as usize) };
            let installed_sigwinch = if prev == SIG_ERR { None } else { Some(prev) };

            match self.init_display_for_raw_mode() {
                Ok(plan) => {
                    self.orig_termios = Some(orig);
                    self.prev_sigwinch = installed_sigwinch;
                    self.geom.commit_enter(plan);
                    self.in_raw = true;
                    Ok(())
                }
                Err(err) => {
                    if let Some(prev_handler) = installed_sigwinch {
                        // SAFETY: `prev_handler` was returned by `signal(SIGWINCH, ...)` above
                        // and verified not to equal `SIG_ERR`.
                        unsafe {
                            let _ = signal(os::SIGWINCH, prev_handler);
                        }
                    }
                    if set_termios_retry_eintr(raw_fd, os::TCSADRAIN, &orig).is_ok() {
                        self.orig_termios = None;
                    } else {
                        self.orig_termios = Some(orig);
                    }
                    Err(err)
                }
            }
        }

        fn leave_raw_mode(&mut self) -> io::Result<()> {
            if !self.in_raw && self.orig_termios.is_none() && self.prev_sigwinch.is_none() {
                return Ok(());
            }
            if self.in_raw {
                self.in_raw = false;
                match self.geom.screen_mode {
                    ScreenMode::Alternate => {
                        let _ = self.write_all_tty(b"\x1b[0m\x1b[?25h\x1b[?1049l");
                    }
                    ScreenMode::Inline { .. } => {
                        // Clear only the inline region so scrollback above origin_row remains intact.
                        let seq = format!(
                            "\x1b[{};1H\x1b[0m\x1b[J\x1b[?25h",
                            self.geom.inline_origin_row()
                        );
                        let _ = self.write_all_tty(seq.as_bytes());
                    }
                }
            }
            if let Some(prev) = self.prev_sigwinch.take() {
                // SAFETY: `prev` was returned by `signal(SIGWINCH, ...)` when entering raw mode
                // and verified not to equal `SIG_ERR`.
                unsafe {
                    let _ = signal(os::SIGWINCH, prev);
                }
            }
            if let Some(orig) = self.orig_termios {
                set_termios_retry_eintr(self.fd.as_raw_fd(), os::TCSADRAIN, &orig)?;
                self.orig_termios = None;
            }
            Ok(())
        }

        fn suspend_for_command(&mut self) -> io::Result<()> {
            self.pending_bytes.clear();
            self.leave_raw_mode()
        }

        fn resume_after_command(&mut self) -> io::Result<()> {
            self.enter_raw_mode()
        }

        fn size(&self) -> TermSize {
            let mut ws = Winsize::default();
            // SAFETY: `TIOCGWINSZ` writes a `struct winsize` into its pointer vararg, and
            // `&mut ws` is a valid, aligned stack `Winsize` matching the platform ABI.
            if unsafe { ioctl(self.fd.as_raw_fd(), os::TIOCGWINSZ, &mut ws) } == 0
                && ws.ws_col > 0
                && ws.ws_row > 0
            {
                return TermSize {
                    cols: ws.ws_col,
                    rows: ws.ws_row,
                };
            }
            TermSize { cols: 80, rows: 24 }
        }

        fn poll_event(&mut self, timeout_ms: i32) -> io::Result<Option<TermEvent>> {
            if let Some(ev) = self.take_pending_resize() {
                return Ok(Some(ev));
            }
            if let Some(key) = self.decode_next_key() {
                return Ok(Some(TermEvent::Key(key)));
            }
            let raw_fd = self.fd.as_raw_fd();
            let wake_fd = self.wake_pipe.as_ref().map(WakePipe::read_raw_fd);
            match poll_tty_or_wake_readable(raw_fd, wake_fd, timeout_ms)? {
                TtyPollOutcome::Interrupted => {
                    self.consecutive_zero_reads = 0;
                    Ok(self.take_pending_resize())
                }
                TtyPollOutcome::Timeout => {
                    self.consecutive_zero_reads = 0;
                    Ok(None)
                }
                TtyPollOutcome::Closed => Err(io::Error::new(
                    io::ErrorKind::BrokenPipe,
                    "/dev/tty descriptor closed",
                )),
                TtyPollOutcome::Ready { tty, wake } => {
                    if wake {
                        if let Some(ref wp) = self.wake_pipe {
                            wp.drain();
                        }
                    }
                    if !tty {
                        return Ok(None);
                    }
                    let mut buf = [0u8; 1024];
                    match read_fd(raw_fd, &mut buf) {
                        Ok(0) => {
                            // Guard against a single spurious wakeup under VMIN=0/VTIME=0 while
                            // still exiting promptly (without spinning) on true PTY hangup/EOF.
                            self.consecutive_zero_reads =
                                self.consecutive_zero_reads.saturating_add(1);
                            if self.consecutive_zero_reads >= 2 {
                                Err(io::Error::new(
                                    io::ErrorKind::UnexpectedEof,
                                    "/dev/tty closed",
                                ))
                            } else {
                                Ok(None)
                            }
                        }
                        Ok(n) => {
                            self.consecutive_zero_reads = 0;
                            self.pending_bytes.extend_from_slice(&buf[..n]);
                            Ok(self.decode_next_key().map(TermEvent::Key))
                        }
                        Err(e) if e.kind() == io::ErrorKind::Interrupted => {
                            self.consecutive_zero_reads = 0;
                            Ok(self.take_pending_resize())
                        }
                        Err(e) if e.kind() == io::ErrorKind::WouldBlock => Ok(None),
                        Err(e) => Err(e),
                    }
                }
            }
        }

        fn try_poll_buffered_event(&mut self) -> io::Result<Option<TermEvent>> {
            if let Some(ev) = self.take_pending_resize() {
                return Ok(Some(ev));
            }
            if let Some(key) = decode_pending_nonblocking(&mut self.pending_bytes) {
                return Ok(Some(TermEvent::Key(key)));
            }
            if !self.pending_bytes.is_empty() {
                // Incomplete escape or UTF-8 prefix awaits follow-up in `poll_event`.
                return Ok(None);
            }
            let raw_fd = self.fd.as_raw_fd();
            if matches!(poll_tty_readable(raw_fd, 0), Ok(PollOutcome::Ready)) {
                let mut buf = [0u8; 1024];
                if let Ok(n) = read_fd(raw_fd, &mut buf) {
                    if n > 0 {
                        self.consecutive_zero_reads = 0;
                        self.pending_bytes.extend_from_slice(&buf[..n]);
                        return Ok(
                            decode_pending_nonblocking(&mut self.pending_bytes).map(TermEvent::Key)
                        );
                    }
                }
            }
            Ok(None)
        }

        fn attach_waker(&mut self, waker: Option<WakePipe>) -> bool {
            self.wake_pipe = waker;
            true
        }

        fn write_frame(&mut self, frame: &[u8]) -> io::Result<()> {
            self.write_all_tty(frame)
        }
    }

    impl Drop for RawTtyBackend {
        fn drop(&mut self) {
            let _ = self.leave_raw_mode();
        }
    }
}

#[cfg(not(any(
    target_os = "macos",
    all(
        target_os = "linux",
        any(
            target_arch = "x86_64",
            target_arch = "aarch64",
            target_arch = "riscv64",
            target_arch = "arm"
        )
    )
)))]
mod imp {
    use std::io;

    use crate::ports::{ScreenMode, TermEvent, TermSize, TerminalBackend};

    pub fn stdin_is_tty() -> bool {
        false
    }

    /// Unsupported platform stub for `TerminalBackend`.
    pub struct RawTtyBackend;

    impl RawTtyBackend {
        pub fn open() -> io::Result<Self> {
            Err(io::Error::new(
                io::ErrorKind::Unsupported,
                "RawTtyBackend is only supported on macOS and Linux",
            ))
        }
    }

    impl TerminalBackend for RawTtyBackend {
        fn set_screen_mode(&mut self, _mode: ScreenMode) {}
        fn enter_raw_mode(&mut self) -> io::Result<()> {
            Ok(())
        }
        fn leave_raw_mode(&mut self) -> io::Result<()> {
            Ok(())
        }
        fn size(&self) -> TermSize {
            TermSize { cols: 80, rows: 24 }
        }
        fn poll_event(&mut self, _timeout_ms: i32) -> io::Result<Option<TermEvent>> {
            Ok(None)
        }
        fn write_frame(&mut self, _frame: &[u8]) -> io::Result<()> {
            Ok(())
        }
    }
}

pub use imp::{stdin_is_tty, RawTtyBackend};
