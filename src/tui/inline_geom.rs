//! Shared inline `--height` geometry state and calculations for `RawTtyBackend`
//! and `MockTerminalBackend`.

use crate::ports::ScreenMode;

/// Terminal output operation required when resizing an active adaptive inline region.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum AdaptiveTransition {
    None,
    /// Clear 1-based rows in the inclusive range `start_row..=end_row`.
    ShrinkClear {
        start_row: u16,
        end_row: u16,
    },
    /// Scroll the terminal upward by emitting `scroll_lines` newlines from the bottom row.
    GrowScroll {
        scroll_lines: u16,
    },
}

/// Pure geometry plan computed before mutating terminal state on raw-mode entry.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) struct EnterPlan {
    pub origin_row: u16,
    pub allocated_rows: u16,
    pub scroll_lines: u16,
}

/// Pure geometry plan computed before mutating terminal state on adaptive resize.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) struct AdaptivePlan {
    pub origin_row: u16,
    pub allocated_rows: u16,
    pub transition: AdaptiveTransition,
}

/// Tracks active screen mode, 1-based inline origin row, and allocated row count.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) struct InlineGeometry {
    pub screen_mode: ScreenMode,
    pub origin_row: u16,
    pub allocated_rows: u16,
}

impl Default for InlineGeometry {
    fn default() -> Self {
        Self {
            screen_mode: ScreenMode::Alternate,
            origin_row: 1,
            allocated_rows: 0,
        }
    }
}

impl InlineGeometry {
    pub(super) fn set_screen_mode(&mut self, mode: ScreenMode) {
        self.screen_mode = mode;
        self.origin_row = 1;
        self.allocated_rows = 0;
    }

    pub(super) fn inline_origin_row(&self) -> u16 {
        match self.screen_mode {
            ScreenMode::Alternate => 1,
            ScreenMode::Inline { .. } => self.origin_row.max(1),
        }
    }

    pub(super) fn effective_rows(&self, term_rows: u16) -> u16 {
        let cap = term_rows.max(1);
        match self.screen_mode {
            ScreenMode::Alternate => cap,
            ScreenMode::Inline { min_rows, .. } => {
                let upper = self.screen_mode.resolved_max_rows(cap);
                let lower = min_rows.min(upper).max(1);
                if self.screen_mode.is_adaptive() {
                    if self.allocated_rows > 0 {
                        self.allocated_rows.clamp(lower, upper)
                    } else {
                        lower
                    }
                } else if self.allocated_rows > 0 {
                    self.allocated_rows.min(upper).max(1)
                } else {
                    upper
                }
            }
        }
    }

    /// Computes initial inline origin, row allocation, and scroll count without mutating state.
    ///
    /// Adaptive inline sessions start at `min_rows` on initial entry (preventing startup
    /// over-scroll) and preserve their current `allocated_rows` (clamped to the current terminal
    /// bounds) across suspend/resume cycles.
    pub(super) fn plan_enter(&self, term_rows: u16, cursor_row: Option<u16>) -> EnterPlan {
        let cap = term_rows.max(1);
        match self.screen_mode {
            ScreenMode::Alternate => EnterPlan {
                origin_row: 1,
                allocated_rows: cap,
                scroll_lines: 0,
            },
            ScreenMode::Inline { min_rows, .. } => {
                let upper = self.screen_mode.resolved_max_rows(cap);
                let lower = min_rows.min(upper).max(1);
                let alloc_rows = if self.screen_mode.is_adaptive() {
                    if self.allocated_rows > 0 {
                        self.allocated_rows.clamp(lower, upper)
                    } else {
                        lower
                    }
                } else {
                    upper
                };
                let fallback_row = cap.saturating_sub(alloc_rows) + 1;
                let cur_row = cursor_row.map(|r| r.clamp(1, cap)).unwrap_or(fallback_row);
                let avail = cap.saturating_sub(cur_row) + 1;
                if avail < alloc_rows {
                    EnterPlan {
                        origin_row: fallback_row,
                        allocated_rows: alloc_rows,
                        scroll_lines: alloc_rows - avail,
                    }
                } else {
                    EnterPlan {
                        origin_row: cur_row,
                        allocated_rows: alloc_rows,
                        scroll_lines: 0,
                    }
                }
            }
        }
    }

    pub(super) fn commit_enter(&mut self, plan: EnterPlan) {
        self.origin_row = plan.origin_row;
        self.allocated_rows = plan.allocated_rows;
    }

    pub(super) fn handle_resize(&mut self, term_rows: u16) {
        let cap = term_rows.max(1);
        match self.screen_mode {
            ScreenMode::Alternate => {
                self.origin_row = 1;
                self.allocated_rows = cap;
            }
            ScreenMode::Inline { min_rows, .. } => {
                let upper = self.screen_mode.resolved_max_rows(cap);
                let lower = min_rows.min(upper).max(1);
                self.allocated_rows = if self.screen_mode.is_adaptive() {
                    if self.allocated_rows > 0 {
                        self.allocated_rows.clamp(lower, upper)
                    } else {
                        lower
                    }
                } else {
                    upper
                };
                let max_origin = cap.saturating_sub(self.allocated_rows) + 1;
                if self.origin_row == 0 || self.origin_row > max_origin {
                    self.origin_row = max_origin;
                }
            }
        }
    }

    /// Computes target height, origin row, and clear/scroll transition for adaptive inline mode.
    pub(super) fn plan_adaptive_rows(&self, rows: u16, term_rows: u16) -> Option<AdaptivePlan> {
        let ScreenMode::Inline { min_rows, .. } = self.screen_mode else {
            return None;
        };
        if !self.screen_mode.is_adaptive() {
            return None;
        }

        let cap = term_rows.max(1);
        let upper = self.screen_mode.resolved_max_rows(cap);
        let lower = min_rows.min(upper).max(1);
        let target = rows.clamp(lower, upper);
        let prev = self.allocated_rows;
        let max_origin = cap.saturating_sub(target) + 1;

        if target == prev && self.origin_row > 0 && self.origin_row <= max_origin {
            return Some(AdaptivePlan {
                origin_row: self.origin_row,
                allocated_rows: target,
                transition: AdaptiveTransition::None,
            });
        }

        let cur_origin = self.origin_row.clamp(1, cap);
        if prev > 0 && target < prev {
            let start = u32::from(cur_origin) + u32::from(target);
            let end = (u32::from(cur_origin) + u32::from(prev) - 1).min(u32::from(cap));
            let transition = if start <= end {
                AdaptiveTransition::ShrinkClear {
                    start_row: start as u16,
                    end_row: end as u16,
                }
            } else {
                AdaptiveTransition::None
            };
            let origin_row = if self.origin_row == 0 || self.origin_row > max_origin {
                max_origin
            } else {
                self.origin_row
            };
            return Some(AdaptivePlan {
                origin_row,
                allocated_rows: target,
                transition,
            });
        }

        let avail = cap.saturating_sub(cur_origin) + 1;
        if avail < target {
            Some(AdaptivePlan {
                origin_row: max_origin,
                allocated_rows: target,
                transition: AdaptiveTransition::GrowScroll {
                    scroll_lines: target - avail,
                },
            })
        } else {
            let origin_row = if self.origin_row == 0 || self.origin_row > max_origin {
                max_origin
            } else {
                cur_origin
            };
            Some(AdaptivePlan {
                origin_row,
                allocated_rows: target,
                transition: AdaptiveTransition::None,
            })
        }
    }

    pub(super) fn commit_adaptive(&mut self, plan: AdaptivePlan) {
        self.origin_row = plan.origin_row;
        self.allocated_rows = plan.allocated_rows;
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::domain::HeightSpec;

    #[test]
    fn adaptive_enter_starts_at_min_rows_and_preserves_height_across_resume() {
        let mut geom = InlineGeometry::default();
        geom.set_screen_mode(ScreenMode::Inline {
            height: HeightSpec::AdaptivePercent(50),
            min_height: 4,
            min_rows: 2,
        });

        // Fresh entry near bottom of a 40-row screen allocates min_rows without over-scrolling.
        let enter = geom.plan_enter(40, Some(39));
        assert_eq!(
            enter,
            EnterPlan {
                origin_row: 39,
                allocated_rows: 2,
                scroll_lines: 0,
            }
        );
        geom.commit_enter(enter);
        assert_eq!(geom.effective_rows(40), 2);

        // Growing to 8 rows scrolls 6 lines upward.
        let grow = geom.plan_adaptive_rows(8, 40).expect("adaptive plan");
        assert_eq!(
            grow,
            AdaptivePlan {
                origin_row: 33,
                allocated_rows: 8,
                transition: AdaptiveTransition::GrowScroll { scroll_lines: 6 },
            }
        );
        geom.commit_adaptive(grow);

        // Resuming after a foreground command preserves allocated height (8) when terminal fits.
        let resume_same = geom.plan_enter(40, Some(30));
        assert_eq!(
            resume_same,
            EnterPlan {
                origin_row: 30,
                allocated_rows: 8,
                scroll_lines: 0,
            }
        );

        // Resuming after terminal shrank to 10 rows caps preserved height to resolved max (5).
        let resume_smaller = geom.plan_enter(10, Some(10));
        assert_eq!(
            resume_smaller,
            EnterPlan {
                origin_row: 6,
                allocated_rows: 5,
                scroll_lines: 4,
            }
        );
    }

    #[test]
    fn dynamic_resize_recomputes_percent_cap_and_clamps_origin() {
        let mut geom = InlineGeometry::default();
        geom.set_screen_mode(ScreenMode::Inline {
            height: HeightSpec::AdaptivePercent(50),
            min_height: 4,
            min_rows: 2,
        });
        let enter = geom.plan_enter(20, None);
        geom.commit_enter(enter);

        // At 20 rows, 50% caps adaptive height at 10.
        let capped_20 = geom.plan_adaptive_rows(40, 20).expect("adaptive plan");
        geom.commit_adaptive(capped_20);
        assert_eq!(geom.effective_rows(20), 10);

        // Growing terminal 20 -> 60 raises the 50% cap from 10 to 30.
        geom.handle_resize(60);
        let capped_60 = geom.plan_adaptive_rows(40, 60).expect("adaptive plan");
        geom.commit_adaptive(capped_60);
        assert_eq!(geom.effective_rows(60), 30);

        // Shrinking terminal 60 -> 14 lowers the 50% cap to 7 and clamps origin.
        geom.handle_resize(14);
        assert_eq!(geom.effective_rows(14), 7);
        assert!(geom.inline_origin_row() + geom.effective_rows(14) - 1 <= 14);
    }

    #[test]
    fn adaptive_shrink_clears_only_released_rows() {
        let mut geom = InlineGeometry::default();
        geom.set_screen_mode(ScreenMode::Inline {
            height: HeightSpec::AdaptiveFixed(10),
            min_height: 4,
            min_rows: 2,
        });
        geom.commit_enter(EnterPlan {
            origin_row: 11,
            allocated_rows: 10,
            scroll_lines: 0,
        });

        let shrink = geom.plan_adaptive_rows(4, 20).expect("adaptive plan");
        assert_eq!(
            shrink,
            AdaptivePlan {
                origin_row: 11,
                allocated_rows: 4,
                transition: AdaptiveTransition::ShrinkClear {
                    start_row: 15,
                    end_row: 20,
                },
            }
        );
    }

    #[test]
    fn set_screen_mode_resets_allocated_rows_across_mode_switches() {
        let mut geom = InlineGeometry::default();
        geom.set_screen_mode(ScreenMode::Inline {
            height: HeightSpec::Fixed(10),
            min_height: 4,
            min_rows: 2,
        });
        let enter = geom.plan_enter(24, None);
        geom.commit_enter(enter);
        assert_eq!(geom.allocated_rows, 10);

        geom.set_screen_mode(ScreenMode::Alternate);
        assert_eq!(geom.allocated_rows, 0);
        assert_eq!(geom.origin_row, 1);

        geom.set_screen_mode(ScreenMode::Inline {
            height: HeightSpec::AdaptiveFixed(10),
            min_height: 4,
            min_rows: 2,
        });
        assert_eq!(geom.allocated_rows, 0);
        assert_eq!(geom.effective_rows(24), 2);
    }
}
