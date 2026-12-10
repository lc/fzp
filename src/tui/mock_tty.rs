use std::collections::VecDeque;
use std::io;

use crate::ports::{ScreenMode, TermEvent, TermSize, TerminalBackend};
use crate::tui::inline_geom::InlineGeometry;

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

    fn geom(&self) -> InlineGeometry {
        InlineGeometry {
            screen_mode: self.screen_mode,
            origin_row: self.origin_row,
            allocated_rows: self.allocated_rows,
        }
    }

    fn apply_geom(&mut self, geom: InlineGeometry) {
        self.screen_mode = geom.screen_mode;
        self.origin_row = geom.origin_row;
        self.allocated_rows = geom.allocated_rows;
    }
}

impl TerminalBackend for MockTerminalBackend {
    fn set_screen_mode(&mut self, mode: ScreenMode) {
        let mut geom = self.geom();
        geom.set_screen_mode(mode);
        self.apply_geom(geom);
    }

    fn inline_origin_row(&self) -> u16 {
        self.geom().inline_origin_row()
    }

    fn effective_rows(&self) -> u16 {
        self.geom().effective_rows(self.term_size.rows)
    }

    fn set_adaptive_rows(&mut self, rows: u16) -> io::Result<()> {
        let mut geom = self.geom();
        if let Some(plan) = geom.plan_adaptive_rows(rows, self.term_size.rows) {
            geom.commit_adaptive(plan);
            self.apply_geom(geom);
        }
        Ok(())
    }

    fn enter_raw_mode(&mut self) -> io::Result<()> {
        if self.raw_mode_active {
            return Ok(());
        }
        let mut geom = self.geom();
        let plan = geom.plan_enter(self.term_size.rows, None);
        geom.commit_enter(plan);
        self.apply_geom(geom);
        self.raw_mode_active = true;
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
                let mut geom = self.geom();
                geom.handle_resize(sz.rows);
                self.apply_geom(geom);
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

#[cfg(test)]
mod tests {
    use super::*;
    use crate::domain::HeightSpec;

    #[test]
    fn adaptive_percent_resize_updates_effective_rows_cap_from_10_to_30() {
        let mut tty = MockTerminalBackend::new(
            80,
            20,
            [
                TermEvent::Resize(TermSize { cols: 80, rows: 60 }),
                TermEvent::Resize(TermSize { cols: 80, rows: 16 }),
            ],
        );
        tty.set_screen_mode(ScreenMode::Inline {
            height: HeightSpec::AdaptivePercent(50),
            min_height: 4,
            min_rows: 2,
        });
        tty.enter_raw_mode().unwrap();
        assert_eq!(tty.effective_rows(), 2);

        // At 20 rows, AdaptivePercent(50) caps at 10 rows.
        tty.set_adaptive_rows(40).unwrap();
        assert_eq!(tty.effective_rows(), 10);

        // Resizing 20 -> 60 raises the dynamic cap from 10 to 30 rows.
        let ev = tty.poll_event(0).unwrap();
        assert_eq!(ev, Some(TermEvent::Resize(TermSize { cols: 80, rows: 60 })));
        tty.set_adaptive_rows(40).unwrap();
        assert_eq!(tty.effective_rows(), 30);

        // Shrinking 60 -> 16 clamps effective_rows down to 8 rows and keeps origin in bounds.
        let ev2 = tty.poll_event(0).unwrap();
        assert_eq!(ev2, Some(TermEvent::Resize(TermSize { cols: 80, rows: 16 })));
        assert_eq!(tty.effective_rows(), 8);
        assert!(tty.inline_origin_row() + tty.effective_rows() - 1 <= 16);
    }

    #[test]
    fn adaptive_height_preserved_and_clamped_across_suspend_resume() {
        let mut tty = MockTerminalBackend::new(80, 40, []);
        tty.set_screen_mode(ScreenMode::Inline {
            height: HeightSpec::AdaptivePercent(50),
            min_height: 4,
            min_rows: 2,
        });
        tty.enter_raw_mode().unwrap();
        assert_eq!(tty.effective_rows(), 2);

        tty.set_adaptive_rows(12).unwrap();
        assert_eq!(tty.effective_rows(), 12);

        // Suspend and resume at the same size preserves adaptive height 12.
        tty.suspend_for_command().unwrap();
        assert!(!tty.raw_mode_active);
        tty.resume_after_command().unwrap();
        assert!(tty.raw_mode_active);
        assert_eq!(tty.effective_rows(), 12);

        // Suspend, shrink terminal to 16 rows (50% cap = 8), then resume caps height to 8.
        tty.suspend_for_command().unwrap();
        tty.term_size = TermSize { cols: 80, rows: 16 };
        tty.resume_after_command().unwrap();
        assert_eq!(tty.effective_rows(), 8);
        assert_eq!(tty.inline_origin_row(), 9);
    }

    #[test]
    fn non_adaptive_percent_resize_and_mode_switch_reset() {
        let mut tty = MockTerminalBackend::new(
            80,
            20,
            [TermEvent::Resize(TermSize { cols: 80, rows: 60 })],
        );
        tty.set_screen_mode(ScreenMode::Inline {
            height: HeightSpec::Percent(50),
            min_height: 4,
            min_rows: 4,
        });
        tty.enter_raw_mode().unwrap();
        assert_eq!(tty.effective_rows(), 10);

        tty.poll_event(0).unwrap();
        assert_eq!(tty.effective_rows(), 30);

        // Switching back to Alternate then adaptive Inline resets prior allocated_rows.
        tty.set_screen_mode(ScreenMode::Alternate);
        assert_eq!(tty.allocated_rows, 0);
        tty.set_screen_mode(ScreenMode::Inline {
            height: HeightSpec::AdaptivePercent(50),
            min_height: 4,
            min_rows: 2,
        });
        assert_eq!(tty.allocated_rows, 0);
        assert_eq!(tty.effective_rows(), 2);
    }
}
