//! Zero-gather `b_carry` rolling `i16` Smith-Waterman DP kernel (`m <= 1024`).

use crate::domain::TermMatch;
use crate::ports::MatcherScratch;

use super::dp_ascii::dp_ascii_matrix_i16;
use super::scoring::{
    BONUS_BOUNDARY, BONUS_CONSECUTIVE, BONUS_FIRST_CHAR_MULTIPLIER, MAX_TRACE_MATRIX_CELLS,
    SCORE_GAP_EXTENSION, SCORE_GAP_START, SCORE_MATCH,
};

/// Compact storage encoding for the `begin` column tracked in rolling `i16` DP:
/// `()` for score-only, `i16` for relative `u16` (`w <= 65535`), `usize` for absolute `sidx + col`.
trait BeginSlot: Copy {
    fn encode(sidx: usize, col: usize) -> Self;
    fn decode(self, sidx: usize) -> usize;
}

impl BeginSlot for () {
    #[inline(always)]
    fn encode(_sidx: usize, _col: usize) -> Self {}

    #[inline(always)]
    fn decode(self, _sidx: usize) -> usize {
        0
    }
}

impl BeginSlot for i16 {
    #[inline(always)]
    fn encode(_sidx: usize, col: usize) -> Self {
        col as u16 as i16
    }

    #[inline(always)]
    fn decode(self, sidx: usize) -> usize {
        sidx + (self as u16 as usize)
    }
}

impl BeginSlot for usize {
    #[inline(always)]
    fn encode(sidx: usize, col: usize) -> Self {
        sidx + col
    }

    #[inline(always)]
    fn decode(self, _sidx: usize) -> usize {
        self
    }
}

/// Zero-gather `b_carry` rolling `i16` DP (`m <= 1024`), specialized at compile time
/// for score-only (`WITH_SPAN == false`) and exact `(begin, end)` span tracking (`WITH_SPAN == true`).
///
/// `bc_row[col]` carries the active consecutive run's effective first-char bonus (`>= BONUS_CONSECUTIVE`),
/// or `0` when the previous column was a gap, eliminating random `bonus[col + 1 - c]` gathers.
/// A new run or a stronger boundary (`b >= BONUS_BOUNDARY && b > prev_diag_bc`) resets the carry
/// to `b.max(BONUS_CONSECUTIVE)`. The final row performs zero writes to `h_row`/`bc_row`/`b_row`.
///
/// When `WITH_SPAN` is true, tracks `fzf v0.70.0` traceback equivalence (`s1 > left_h` takes
/// `prev_diag_b`, `s1 < left_h` walks left) and returns `None` on the rare `s1 == left_h` tie
/// so the caller falls back to full matrix backtrace.
#[allow(clippy::too_many_arguments)]
#[inline(always)]
fn run_rolling_i16<B: BeginSlot, const WITH_SPAN: bool>(
    win: &[u8],
    pat: &[u8],
    cs: bool,
    sidx: usize,
    forward: bool,
    can_fallback_matrix: bool,
    bonus: &[i16],
    f_idx: &[usize],
    l_idx: &[usize],
    h_row: &mut [i16],
    bc_row: &mut [i16],
    b_row: &mut [B],
) -> Option<TermMatch> {
    let m = pat.len();
    let mut ambig = false;

    let row0_end_col = l_idx[1] - 1 - sidx;
    let p0 = pat[0];
    let mask0: u8 = if !cs && p0.is_ascii_lowercase() {
        0x20
    } else {
        0x00
    };
    let mut left_h: i16 = 0;
    let mut left_bc: i16 = 0;
    let mut left_b = B::encode(sidx, 0);

    for col in 0..=row0_end_col {
        if (win[col] | mask0) == p0 {
            let b = bonus[col];
            let score = SCORE_MATCH + b * BONUS_FIRST_CHAR_MULTIPLIER;
            let bc = b.max(BONUS_CONSECUTIVE);
            if WITH_SPAN {
                if score > left_h {
                    left_b = B::encode(sidx, col);
                } else if score == left_h {
                    ambig = true;
                }
                b_row[col] = left_b;
            }
            h_row[col] = score;
            bc_row[col] = bc;
            left_h = score;
            left_bc = bc;
        } else {
            let gap = if left_bc == 0 {
                SCORE_GAP_EXTENSION
            } else {
                SCORE_GAP_START
            };
            let score = (left_h + gap).max(0);
            h_row[col] = score;
            bc_row[col] = 0;
            if WITH_SPAN {
                b_row[col] = left_b;
            }
            left_h = score;
            left_bc = 0;
        }
    }

    for i in 1..m - 1 {
        let p_byte = pat[i];
        let p_mask: u8 = if !cs && p_byte.is_ascii_lowercase() {
            0x20
        } else {
            0x00
        };
        let start_col = f_idx[i] - sidx;
        let match_end_col = l_idx[i] - sidx;
        let row_end_col = l_idx[i + 1] - 1 - sidx;

        let mut prev_diag_h = h_row[start_col - 1];
        let mut prev_diag_bc = bc_row[start_col - 1];
        let mut prev_diag_b = if WITH_SPAN {
            b_row[start_col - 1]
        } else {
            B::encode(sidx, 0)
        };
        let mut left_h: i16 = 0;
        let mut left_bc: i16 = 0;
        let mut left_b = prev_diag_b;

        for col in start_col..=match_end_col {
            let saved_h = h_row[col];
            let saved_bc = bc_row[col];
            let saved_b = if WITH_SPAN { b_row[col] } else { left_b };

            let s2 = (left_h
                + if left_bc == 0 {
                    SCORE_GAP_EXTENSION
                } else {
                    SCORE_GAP_START
                })
            .max(0);

            if (win[col] | p_mask) == p_byte {
                let b = bonus[col];
                let s1 = prev_diag_h + SCORE_MATCH + b.max(prev_diag_bc);
                if s1 >= s2 {
                    let bc = if prev_diag_bc == 0 || (b >= BONUS_BOUNDARY && b > prev_diag_bc) {
                        b.max(BONUS_CONSECUTIVE)
                    } else {
                        prev_diag_bc
                    };
                    if WITH_SPAN {
                        if s1 > left_h {
                            left_b = prev_diag_b;
                        } else if s1 == left_h {
                            ambig = true;
                        }
                        b_row[col] = left_b;
                    }
                    h_row[col] = s1;
                    bc_row[col] = bc;
                    left_h = s1;
                    left_bc = bc;
                } else {
                    h_row[col] = s2;
                    bc_row[col] = 0;
                    if WITH_SPAN {
                        b_row[col] = left_b;
                    }
                    left_h = s2;
                    left_bc = 0;
                }
            } else {
                h_row[col] = s2;
                bc_row[col] = 0;
                if WITH_SPAN {
                    b_row[col] = left_b;
                }
                left_h = s2;
                left_bc = 0;
            }

            prev_diag_h = saved_h;
            prev_diag_bc = saved_bc;
            if WITH_SPAN {
                prev_diag_b = saved_b;
            }
        }

        for col in (match_end_col + 1)..=row_end_col {
            let s2 = (left_h
                + if left_bc == 0 {
                    SCORE_GAP_EXTENSION
                } else {
                    SCORE_GAP_START
                })
            .max(0);
            h_row[col] = s2;
            bc_row[col] = 0;
            if WITH_SPAN {
                b_row[col] = left_b;
            }
            left_h = s2;
            left_bc = 0;
        }
    }

    if WITH_SPAN && ambig && can_fallback_matrix {
        return None;
    }

    let p_last = pat[m - 1];
    let p_mask: u8 = if !cs && p_last.is_ascii_lowercase() {
        0x20
    } else {
        0x00
    };
    let start_col = f_idx[m - 1] - sidx;
    let match_end_col = l_idx[m - 1] - sidx;

    let mut left_h: i16 = 0;
    let mut left_was_match = false;
    let mut max_score: i16 = i16::MIN;
    let mut max_score_pos: usize = start_col;
    let mut best_begin_slot = B::encode(sidx, 0);

    for col in start_col..=match_end_col {
        let s2 = (left_h
            + if left_was_match {
                SCORE_GAP_START
            } else {
                SCORE_GAP_EXTENSION
            })
        .max(0);

        if (win[col] | p_mask) == p_last {
            let b = bonus[col];
            let s1 = h_row[col - 1] + SCORE_MATCH + b.max(bc_row[col - 1]);
            if s1 >= s2 {
                left_h = s1;
                left_was_match = true;
                if WITH_SPAN {
                    if (forward && s1 > max_score) || (!forward && s1 >= max_score) {
                        max_score = s1;
                        max_score_pos = col;
                        best_begin_slot = b_row[col - 1];
                    }
                } else if s1 >= max_score {
                    max_score = s1;
                }
            } else {
                left_h = s2;
                left_was_match = false;
            }
        } else {
            left_h = s2;
            left_was_match = false;
        }
    }

    Some(if WITH_SPAN {
        TermMatch {
            score: max_score as i32,
            begin: best_begin_slot.decode(sidx).min(u32::MAX as usize) as u32,
            end: (sidx + max_score_pos + 1).min(u32::MAX as usize) as u32,
        }
    } else {
        TermMatch {
            score: max_score as i32,
            begin: 0,
            end: 0,
        }
    })
}

pub(super) fn dp_ascii_rolling_i16_score_only(
    text: &[u8],
    pat: &[u8],
    cs: bool,
    sidx: usize,
    w: usize,
    scratch: &mut MatcherScratch,
) -> TermMatch {
    let m = pat.len();
    if scratch.h_row.len() < w {
        scratch.h_row.resize(w, 0);
    }
    if scratch.c_row.len() < w {
        scratch.c_row.resize(w, 0);
    }
    let mut empty: [(); 0] = [];
    run_rolling_i16::<(), false>(
        &text[sidx..sidx + w],
        pat,
        cs,
        sidx,
        false,
        false,
        &scratch.bonus[..w],
        &scratch.f_idx[..m],
        &scratch.l_idx[..m],
        &mut scratch.h_row[..w],
        &mut scratch.c_row[..w],
        &mut empty,
    )
    .expect("score-only rolling DP never triggers matrix fallback")
}

/// Rolling `i16` DP reusing `scratch.bonus_u` (idle on ASCII paths) as compact `u16` `begin` slots.
pub(super) fn dp_ascii_rolling_i16_span_u16(
    text: &[u8],
    pat: &[u8],
    cs: bool,
    sidx: usize,
    w: usize,
    forward: bool,
    scratch: &mut MatcherScratch,
) -> TermMatch {
    let m = pat.len();
    if scratch.h_row.len() < w {
        scratch.h_row.resize(w, 0);
    }
    if scratch.c_row.len() < w {
        scratch.c_row.resize(w, 0);
    }
    if scratch.bonus_u.len() < w {
        scratch.bonus_u.resize(w, 0);
    }
    let can_fallback = m.saturating_mul(w) <= MAX_TRACE_MATRIX_CELLS;
    if let Some(tm) = run_rolling_i16::<i16, true>(
        &text[sidx..sidx + w],
        pat,
        cs,
        sidx,
        forward,
        can_fallback,
        &scratch.bonus[..w],
        &scratch.f_idx[..m],
        &scratch.l_idx[..m],
        &mut scratch.h_row[..w],
        &mut scratch.c_row[..w],
        &mut scratch.bonus_u[..w],
    ) {
        tm
    } else {
        dp_ascii_matrix_i16(text, pat, cs, sidx, w, forward, scratch, None)
    }
}

/// Rolling `i16` DP reusing `scratch.text_byte_offsets` for wide windows (`w > 65535`).
pub(super) fn dp_ascii_rolling_i16_span_usize(
    text: &[u8],
    pat: &[u8],
    cs: bool,
    sidx: usize,
    w: usize,
    forward: bool,
    scratch: &mut MatcherScratch,
) -> TermMatch {
    let m = pat.len();
    if scratch.h_row.len() < w {
        scratch.h_row.resize(w, 0);
    }
    if scratch.c_row.len() < w {
        scratch.c_row.resize(w, 0);
    }
    if scratch.text_byte_offsets.len() < w {
        scratch.text_byte_offsets.resize(w, 0);
    }
    let can_fallback = m.saturating_mul(w) <= MAX_TRACE_MATRIX_CELLS;
    if let Some(tm) = run_rolling_i16::<usize, true>(
        &text[sidx..sidx + w],
        pat,
        cs,
        sidx,
        forward,
        can_fallback,
        &scratch.bonus[..w],
        &scratch.f_idx[..m],
        &scratch.l_idx[..m],
        &mut scratch.h_row[..w],
        &mut scratch.c_row[..w],
        &mut scratch.text_byte_offsets[..w],
    ) {
        tm
    } else {
        dp_ascii_matrix_i16(text, pat, cs, sidx, w, forward, scratch, None)
    }
}
