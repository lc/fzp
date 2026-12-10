use std::io;
use std::os::raw::{c_char, c_int, c_short, c_ulong, c_ushort, c_void};
use std::sync::atomic::{AtomicBool, Ordering};

use crate::ports::{KeyCode, TermEvent, TermSize, TerminalBackend};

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
    pub const TCSAFLUSH: c_int = 2;
    pub const ICANON: c_ulong = 0x100;
    pub const ECHO: c_ulong = 0x8;
    pub const ISIG: c_ulong = 0x80;
    pub const IEXTEN: c_ulong = 0x400;
    pub const ICRNL: c_ulong = 0x100;
    pub const IXON: c_ulong = 0x200;
    pub const VMIN: usize = 16;
    pub const VTIME: usize = 17;
    pub const TIOCGWINSZ: c_ulong = 0x4008_7468;
    pub const SIGWINCH: c_int = 28;
    pub const POLLIN: c_short = 0x0001;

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
    pub const TCSAFLUSH: c_int = 2;
    pub const ICANON: u32 = 0o0000002;
    pub const ECHO: u32 = 0o0000010;
    pub const ISIG: u32 = 0o0000001;
    pub const IEXTEN: u32 = 0o0100000;
    pub const ICRNL: u32 = 0o0000400;
    pub const IXON: u32 = 0o0002000;
    pub const VMIN: usize = 6;
    pub const VTIME: usize = 5;
    pub const TIOCGWINSZ: c_ulong = 0x5413;
    pub const SIGWINCH: c_int = 28;
    pub const POLLIN: c_short = 0x0001;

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
}

#[cfg(any(target_os = "macos", target_os = "linux"))]
#[repr(C)]
#[derive(Clone, Copy, Default)]
struct Winsize {
    ws_row: c_ushort,
    ws_col: c_ushort,
    ws_xpixel: c_ushort,
    ws_ypixel: c_ushort,
}

#[cfg(any(target_os = "macos", target_os = "linux"))]
#[repr(C)]
#[derive(Clone, Copy)]
struct PollFd {
    fd: c_int,
    events: c_short,
    revents: c_short,
}

#[cfg(any(target_os = "macos", target_os = "linux"))]
extern "C" {
    fn open(path: *const c_char, oflag: c_int, ...) -> c_int;
    fn close(fd: c_int) -> c_int;
    fn read(fd: c_int, buf: *mut c_void, count: usize) -> isize;
    fn write(fd: c_int, buf: *const c_void, count: usize) -> isize;
    fn isatty(fd: c_int) -> c_int;
    fn tcgetattr(fd: c_int, termios_p: *mut os::Termios) -> c_int;
    fn tcsetattr(fd: c_int, optional_actions: c_int, termios_p: *const os::Termios) -> c_int;
    fn ioctl(fd: c_int, request: c_ulong, ...) -> c_int;
    fn poll(fds: *mut PollFd, nfds: u32, timeout: c_int) -> c_int;
    fn signal(sig: c_int, handler: extern "C" fn(c_int)) -> usize;
}

pub fn stdin_is_tty() -> bool {
    #[cfg(any(target_os = "macos", target_os = "linux"))]
    unsafe {
        isatty(0) != 0
    }
    #[cfg(not(any(target_os = "macos", target_os = "linux")))]
    {
        false
    }
}

pub fn stdout_is_tty() -> bool {
    #[cfg(any(target_os = "macos", target_os = "linux"))]
    unsafe {
        isatty(1) != 0
    }
    #[cfg(not(any(target_os = "macos", target_os = "linux")))]
    {
        false
    }
}

/// POSIX raw `/dev/tty` implementation of `TerminalBackend`.
pub struct RawTtyBackend {
    #[cfg(any(target_os = "macos", target_os = "linux"))]
    fd: c_int,
    #[cfg(any(target_os = "macos", target_os = "linux"))]
    orig_termios: Option<os::Termios>,
    in_raw: bool,
    pending_bytes: Vec<u8>,
}

impl RawTtyBackend {
    pub fn open() -> io::Result<Self> {
        #[cfg(any(target_os = "macos", target_os = "linux"))]
        {
            let fd = unsafe { open(b"/dev/tty\0".as_ptr() as *const c_char, os::O_RDWR | os::O_CLOEXEC) };
            if fd < 0 {
                return Err(io::Error::last_os_error());
            }
            Ok(Self {
                fd,
                orig_termios: None,
                in_raw: false,
                pending_bytes: Vec::with_capacity(64),
            })
        }
        #[cfg(not(any(target_os = "macos", target_os = "linux")))]
        {
            Err(io::Error::new(
                io::ErrorKind::Unsupported,
                "RawTtyBackend is only supported on Unix systems",
            ))
        }
    }

    fn write_all_tty(&self, mut data: &[u8]) -> io::Result<()> {
        #[cfg(any(target_os = "macos", target_os = "linux"))]
        {
            while !data.is_empty() {
                let n = unsafe { write(self.fd, data.as_ptr() as *const c_void, data.len()) };
                if n < 0 {
                    let err = io::Error::last_os_error();
                    if err.kind() == io::ErrorKind::Interrupted {
                        continue;
                    }
                    return Err(err);
                }
                if n == 0 {
                    break;
                }
                data = &data[n as usize..];
            }
            Ok(())
        }
        #[cfg(not(any(target_os = "macos", target_os = "linux")))]
        {
            let _ = data;
            Ok(())
        }
    }

    fn decode_next_key(&mut self) -> Option<KeyCode> {
        if self.pending_bytes.is_empty() {
            return None;
        }
        let b0 = self.pending_bytes[0];
        if b0 == 0x1b {
            if self.pending_bytes.len() == 1 {
                self.pending_bytes.clear();
                return Some(KeyCode::Esc);
            }
            if self.pending_bytes[1] == b'[' {
                if self.pending_bytes.len() >= 3 {
                    let b2 = self.pending_bytes[2];
                    match b2 {
                        b'A' => {
                            self.pending_bytes.drain(..3);
                            return Some(KeyCode::Up);
                        }
                        b'B' => {
                            self.pending_bytes.drain(..3);
                            return Some(KeyCode::Down);
                        }
                        b'C' => {
                            self.pending_bytes.drain(..3);
                            return Some(KeyCode::Right);
                        }
                        b'D' => {
                            self.pending_bytes.drain(..3);
                            return Some(KeyCode::Left);
                        }
                        b'H' => {
                            self.pending_bytes.drain(..3);
                            return Some(KeyCode::Home);
                        }
                        b'F' => {
                            self.pending_bytes.drain(..3);
                            return Some(KeyCode::End);
                        }
                        b'Z' => {
                            self.pending_bytes.drain(..3);
                            return Some(KeyCode::BackTab);
                        }
                        b'3' | b'5' | b'6' | b'1' | b'4' if self.pending_bytes.len() >= 4 => {
                            if self.pending_bytes[3] == b'~' {
                                self.pending_bytes.drain(..4);
                                return match b2 {
                                    b'3' => Some(KeyCode::Delete),
                                    b'5' => Some(KeyCode::PageUp),
                                    b'6' => Some(KeyCode::PageDown),
                                    b'1' => Some(KeyCode::Home),
                                    b'4' => Some(KeyCode::End),
                                    _ => None,
                                };
                            }
                        }
                        _ => {}
                    }
                }
            }
            self.pending_bytes.remove(0);
            return Some(KeyCode::Esc);
        }

        self.pending_bytes.remove(0);
        match b0 {
            b'\r' => Some(KeyCode::Enter),
            b'\n' => Some(KeyCode::CtrlJ),
            0x7f | 0x08 => Some(KeyCode::Backspace),
            b'\t' => Some(KeyCode::Tab),
            0x01 => Some(KeyCode::CtrlA),
            0x03 => Some(KeyCode::CtrlC),
            0x04 => Some(KeyCode::CtrlD),
            0x05 => Some(KeyCode::CtrlE),
            0x07 => Some(KeyCode::CtrlG),
            0x0b => Some(KeyCode::CtrlK),
            0x0e => Some(KeyCode::CtrlN),
            0x10 => Some(KeyCode::CtrlP),
            0x15 => Some(KeyCode::CtrlU),
            0x17 => Some(KeyCode::CtrlW),
            0x20..=0x7e => Some(KeyCode::Char(b0 as char)),
            _ if b0 >= 0x80 => {
                // Multi-byte UTF-8 sequence
                let width = if b0 & 0xe0 == 0xc0 {
                    2
                } else if b0 & 0xf0 == 0xe0 {
                    3
                } else if b0 & 0xf8 == 0xf0 {
                    4
                } else {
                    1
                };
                let mut seq = [0u8; 4];
                seq[0] = b0;
                let extra = width - 1;
                if self.pending_bytes.len() >= extra {
                    for i in 0..extra {
                        seq[1 + i] = self.pending_bytes[i];
                    }
                    self.pending_bytes.drain(..extra);
                    if let Ok(s) = std::str::from_utf8(&seq[..width]) {
                        return s.chars().next().map(KeyCode::Char);
                    }
                }
                None
            }
            _ => None,
        }
    }
}

impl TerminalBackend for RawTtyBackend {
    fn enter_raw_mode(&mut self) -> io::Result<()> {
        if self.in_raw {
            return Ok(());
        }
        #[cfg(any(target_os = "macos", target_os = "linux"))]
        {
            let mut orig = unsafe { std::mem::zeroed::<os::Termios>() };
            if unsafe { tcgetattr(self.fd, &mut orig) } != 0 {
                return Err(io::Error::last_os_error());
            }
            self.orig_termios = Some(orig);
            let mut raw = orig;
            raw.c_iflag &= !(os::ICRNL | os::IXON);
            raw.c_lflag &= !(os::ICANON | os::ECHO | os::ISIG | os::IEXTEN);
            raw.c_cc[os::VMIN] = 0;
            raw.c_cc[os::VTIME] = 0;
            if unsafe { tcsetattr(self.fd, os::TCSAFLUSH, &raw) } != 0 {
                return Err(io::Error::last_os_error());
            }
            unsafe {
                signal(os::SIGWINCH, handle_sigwinch);
            }
            self.in_raw = true;
            // Alternate screen buffer + hide cursor during draw
            self.write_all_tty(b"\x1b[?1049h\x1b[?25l\x1b[2J\x1b[H")?;
        }
        Ok(())
    }

    fn leave_raw_mode(&mut self) -> io::Result<()> {
        if !self.in_raw {
            return Ok(());
        }
        self.in_raw = false;
        let _ = self.write_all_tty(b"\x1b[0m\x1b[?25h\x1b[?1049l");
        #[cfg(any(target_os = "macos", target_os = "linux"))]
        {
            if let Some(orig) = self.orig_termios.take() {
                unsafe {
                    tcsetattr(self.fd, os::TCSAFLUSH, &orig);
                }
            }
        }
        Ok(())
    }

    fn size(&self) -> TermSize {
        #[cfg(any(target_os = "macos", target_os = "linux"))]
        {
            let mut ws = Winsize::default();
            if unsafe { ioctl(self.fd, os::TIOCGWINSZ, &mut ws) } == 0
                && ws.ws_col > 0
                && ws.ws_row > 0
            {
                return TermSize {
                    cols: ws.ws_col,
                    rows: ws.ws_row,
                };
            }
        }
        TermSize { cols: 80, rows: 24 }
    }

    fn poll_event(&mut self, timeout_ms: i32) -> io::Result<Option<TermEvent>> {
        if RESIZE_PENDING.swap(false, Ordering::Relaxed) {
            return Ok(Some(TermEvent::Resize(self.size())));
        }
        if let Some(key) = self.decode_next_key() {
            return Ok(Some(TermEvent::Key(key)));
        }
        #[cfg(any(target_os = "macos", target_os = "linux"))]
        {
            let mut pfd = PollFd {
                fd: self.fd,
                events: os::POLLIN,
                revents: 0,
            };
            let ret = unsafe { poll(&mut pfd, 1, timeout_ms) };
            if ret < 0 {
                let err = io::Error::last_os_error();
                if err.kind() == io::ErrorKind::Interrupted {
                    if RESIZE_PENDING.swap(false, Ordering::Relaxed) {
                        return Ok(Some(TermEvent::Resize(self.size())));
                    }
                    return Ok(None);
                }
                return Err(err);
            }
            if ret == 0 {
                return Ok(None);
            }
            let mut buf = [0u8; 64];
            let n = unsafe { read(self.fd, buf.as_mut_ptr() as *mut c_void, buf.len()) };
            if n > 0 {
                self.pending_bytes.extend_from_slice(&buf[..n as usize]);
                return Ok(self.decode_next_key().map(TermEvent::Key));
            }
        }
        let _ = timeout_ms;
        Ok(None)
    }

    fn write_frame(&mut self, frame: &[u8]) -> io::Result<()> {
        self.write_all_tty(frame)
    }
}

impl Drop for RawTtyBackend {
    fn drop(&mut self) {
        let _ = self.leave_raw_mode();
        #[cfg(any(target_os = "macos", target_os = "linux"))]
        unsafe {
            close(self.fd);
        }
    }
}
