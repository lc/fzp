use std::io;

pub use crate::domain::{KeyCode, ScreenMode, TermEvent, TermSize};

/// Raw terminal I/O interface (implemented by `RawTtyBackend` and `MockTerminalBackend`).
pub trait TerminalBackend {
    fn enter_raw_mode(&mut self) -> io::Result<()>;
    fn leave_raw_mode(&mut self) -> io::Result<()>;
    fn size(&self) -> TermSize;
    /// Poll for a terminal event up to `timeout_ms` milliseconds.
    fn poll_event(&mut self, timeout_ms: i32) -> io::Result<Option<TermEvent>>;
    fn write_frame(&mut self, frame: &[u8]) -> io::Result<()>;

    /// Selects alternate full-screen vs inline `--height` presentation before entering raw mode.
    fn set_screen_mode(&mut self, _mode: ScreenMode) {}

    /// 1-based terminal row where the TUI frame begins (`1` in alternate screen mode).
    fn inline_origin_row(&self) -> u16 {
        1
    }

    /// Number of rows allocated to the TUI frame (`size().rows` in alternate screen mode).
    fn effective_rows(&self) -> u16 {
        self.size().rows
    }

    /// Updates the allocated height for adaptive `--height=~N` mode.
    fn set_adaptive_rows(&mut self, _rows: u16) -> io::Result<()> {
        Ok(())
    }

    /// Temporarily restores cooked terminal state before running a foreground `execute(...)` command.
    fn suspend_for_command(&mut self) -> io::Result<()> {
        self.leave_raw_mode()
    }

    /// Re-enters raw TUI state after a foreground `execute(...)` command finishes.
    fn resume_after_command(&mut self) -> io::Result<()> {
        self.enter_raw_mode()
    }

    /// Non-blocking drain of an already-buffered terminal event without sleeping or splitting
    /// an incomplete escape/UTF-8 sequence. Used by async keystroke coalescing.
    fn try_poll_buffered_event(&mut self) -> io::Result<Option<TermEvent>> {
        Ok(None)
    }

    /// Attaches (or detaches when `None`) a cross-thread `WakePipe` for OS-multiplexed wakeups.
    /// Returns `true` iff this backend supports async wakeups (enabling `SessionEngine::Async`).
    #[cfg(unix)]
    fn attach_waker(&mut self, _waker: Option<crate::sys_poll::WakePipe>) -> bool {
        false
    }
}
