use std::collections::VecDeque;
use std::io;

use crate::ports::{ScreenMode, TermEvent, TermSize, TerminalBackend};

/// In-memory `TerminalBackend` for deterministic headless TUI tests.
pub struct MockTerminalBackend {
    pub term_size: TermSize,
    pub events: VecDeque<TermEvent>,
    pub frames: Vec<Vec<u8>>,
    pub raw_mode_active: bool,
    pub screen_mode: ScreenMode,
    pub origin_row: u16,
    pub allocated_rows: u16,
    pub suspend_count: usize,
    pub resume_count: usize,
}

impl MockTerminalBackend {
    pub fn new(cols: u16, rows: u16, events: impl IntoIterator<Item = TermEvent>) -> Self {
        Self {
            term_size: TermSize { cols, rows },
            events: events.into_iter().collect(),
            frames: Vec::new(),
            raw_mode_active: false,
            screen_mode: ScreenMode::Alternate,
            origin_row: 1,
            allocated_rows: rows,
            suspend_count: 0,
            resume_count: 0,
        }
    }

    fn sync_geometry(&mut self) {
        let cap = self.term_size.rows.max(1);
        match self.screen_mode {
            ScreenMode::Alternate => {
                self.origin_row = 1;
                self.allocated_rows = self.term_size.rows;
            }
            ScreenMode::Inline {
                max_rows,
                min_rows,
                adaptive,
            } => {
                let upper = max_rows.min(cap).max(1);
                let lower = min_rows.min(upper).max(1);
                self.allocated_rows = if adaptive && self.allocated_rows > 0 {
                    self.allocated_rows.clamp(lower, upper)
                } else {
                    upper
                };
                self.origin_row = cap.saturating_sub(self.allocated_rows) + 1;
            }
        }
    }
}

impl TerminalBackend for MockTerminalBackend {
    fn set_screen_mode(&mut self, mode: ScreenMode) {
        self.screen_mode = mode;
        match mode {
            ScreenMode::Alternate => {
                self.origin_row = 1;
                self.allocated_rows = self.term_size.rows;
            }
            ScreenMode::Inline { max_rows, .. } => {
                let cap = self.term_size.rows.max(1);
                let alloc = max_rows.min(cap).max(1);
                self.allocated_rows = alloc;
                self.origin_row = cap.saturating_sub(alloc) + 1;
            }
        }
    }

    fn inline_origin_row(&self) -> u16 {
        match self.screen_mode {
            ScreenMode::Alternate => 1,
            ScreenMode::Inline { .. } => self.origin_row.max(1),
        }
    }

    fn effective_rows(&self) -> u16 {
        match self.screen_mode {
            ScreenMode::Alternate => self.term_size.rows,
            ScreenMode::Inline { .. } => self.allocated_rows.min(self.term_size.rows.max(1)).max(1),
        }
    }

    fn set_adaptive_rows(&mut self, rows: u16) -> io::Result<()> {
        if let ScreenMode::Inline {
            max_rows,
            min_rows,
            adaptive: true,
        } = self.screen_mode
        {
            let cap = self.term_size.rows.max(1);
            let upper = max_rows.min(cap).max(1);
            let lower = min_rows.min(upper).max(1);
            self.allocated_rows = rows.clamp(lower, upper);
            let max_origin = cap.saturating_sub(self.allocated_rows) + 1;
            if self.origin_row == 0 || self.origin_row > max_origin {
                self.origin_row = max_origin;
            }
        }
        Ok(())
    }

    fn enter_raw_mode(&mut self) -> io::Result<()> {
        self.raw_mode_active = true;
        self.sync_geometry();
        Ok(())
    }

    fn leave_raw_mode(&mut self) -> io::Result<()> {
        self.raw_mode_active = false;
        Ok(())
    }

    fn suspend_for_command(&mut self) -> io::Result<()> {
        self.suspend_count += 1;
        self.leave_raw_mode()
    }

    fn resume_after_command(&mut self) -> io::Result<()> {
        self.resume_count += 1;
        self.enter_raw_mode()
    }

    fn size(&self) -> TermSize {
        self.term_size
    }

    fn poll_event(&mut self, _timeout_ms: i32) -> io::Result<Option<TermEvent>> {
        if let Some(ev) = self.events.pop_front() {
            if let TermEvent::Resize(sz) = ev {
                self.term_size = sz;
                self.sync_geometry();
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
