use std::io;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct TermSize {
    pub cols: u16,
    pub rows: u16,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum KeyCode {
    Char(char),
    Enter,
    Esc,
    Backspace,
    Delete,
    Tab,
    BackTab,
    Up,
    Down,
    Left,
    Right,
    Home,
    End,
    PageUp,
    PageDown,
    CtrlC,
    CtrlD,
    CtrlG,
    CtrlJ,
    CtrlK,
    CtrlN,
    CtrlP,
    CtrlU,
    CtrlW,
    CtrlA,
    CtrlE,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TermEvent {
    Key(KeyCode),
    Resize(TermSize),
}

/// Raw terminal I/O interface (implemented by `RawTtyBackend` and `MockTerminalBackend`).
pub trait TerminalBackend {
    fn enter_raw_mode(&mut self) -> io::Result<()>;
    fn leave_raw_mode(&mut self) -> io::Result<()>;
    fn size(&self) -> TermSize;
    /// Poll for a terminal event up to `timeout_ms` milliseconds.
    fn poll_event(&mut self, timeout_ms: i32) -> io::Result<Option<TermEvent>>;
    fn write_frame(&mut self, frame: &[u8]) -> io::Result<()>;
}
