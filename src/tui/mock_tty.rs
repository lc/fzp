use std::collections::VecDeque;
use std::io;

use crate::ports::{TermEvent, TermSize, TerminalBackend};

/// In-memory `TerminalBackend` for deterministic headless TUI tests.
pub struct MockTerminalBackend {
    pub term_size: TermSize,
    pub events: VecDeque<TermEvent>,
    pub frames: Vec<Vec<u8>>,
    pub raw_mode_active: bool,
}

impl MockTerminalBackend {
    pub fn new(cols: u16, rows: u16, events: impl IntoIterator<Item = TermEvent>) -> Self {
        Self {
            term_size: TermSize { cols, rows },
            events: events.into_iter().collect(),
            frames: Vec::new(),
            raw_mode_active: false,
        }
    }
}

impl TerminalBackend for MockTerminalBackend {
    fn enter_raw_mode(&mut self) -> io::Result<()> {
        self.raw_mode_active = true;
        Ok(())
    }

    fn leave_raw_mode(&mut self) -> io::Result<()> {
        self.raw_mode_active = false;
        Ok(())
    }

    fn size(&self) -> TermSize {
        self.term_size
    }

    fn poll_event(&mut self, _timeout_ms: i32) -> io::Result<Option<TermEvent>> {
        if let Some(ev) = self.events.pop_front() {
            if let TermEvent::Resize(sz) = ev {
                self.term_size = sz;
            }
            Ok(Some(ev))
        } else {
            Ok(None)
        }
    }

    fn write_frame(&mut self, frame: &[u8]) -> io::Result<()> {
        self.frames.push(frame.to_vec());
        Ok(())
    }
}
