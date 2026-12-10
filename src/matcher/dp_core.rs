//! Shared monomorphized Smith-Waterman DP kernels (`i16` and `i32`) and `fzf v0.70.0`
//! matrix backtrace, parameterized over character matching and position mapping.

use crate::domain::TermMatch;

use super::scoring::{
    BONUS_BOUNDARY, BONUS_CONSECUTIVE, BONUS_FIRST_CHAR_MULTIPLIER, MAX_TRACE_MATRIX_CELLS,
    SCORE_GAP_EXTENSION, SCORE_GAP_START, SCORE_MATCH,
};

/// Monomorphized score arithmetic for `i16` (`m <= 1024`) and overflow-safe `i32` (`m > 1024`) DP.
pub(super) trait DpScore: Copy + Ord {
    const ZERO: Self;
    const MIN: Self;
    fn first_match(bonus: i16) -> Self;
    fn step_gap(left_h: Self, in_gap: bool) -> Self;
    fn step_match(prev_h: Self, bonus: i16) -> Self;
    fn to_i32(self) -> i32;
}

impl DpScore for i16 {
    const ZERO: Self = 0;
    const MIN: Self = i16::MIN;

    #[inline(always)]
    fn first_match(bonus: i16) -> Self {
        SCORE_MATCH + bonus * BONUS_FIRST_CHAR_MULTIPLIER
    }

    #[inline(always)]
    fn step_gap(left_h: Self, in_gap: bool) -> Self {
        (left_h
            + if in_gap {
                SCORE_GAP_EXTENSION
            } else {
                SCORE_GAP_START
            })
        .max(0)
    }

    #[inline(always)]
    fn step_match(prev_h: Self, bonus: i16) -> Self {
        prev_h + SCORE_MATCH + bonus
    }

    #[inline(always)]
    fn to_i32(self) -> i32 {
        self as i32
    }
}

impl DpScore for i32 {
    const ZERO: Self = 0;
    const MIN: Self = i32::MIN;

    #[inline(always)]
    fn first_match(bonus: i16) -> Self {
        (SCORE_MATCH as i32) + (bonus as i32) * (BONUS_FIRST_CHAR_MULTIPLIER as i32)
    }

    #[inline(always)]
    fn step_gap(left_h: Self, in_gap: bool) -> Self {
        let gap = if in_gap {
            SCORE_GAP_EXTENSION as i32
        } else {
            SCORE_GAP_START as i32
        };
        left_h.saturating_add(gap).max(0)
    }

    #[inline(always)]
    fn step_match(prev_h: Self, bonus: i16) -> Self {
        prev_h.saturating_add((SCORE_MATCH as i32) + (bonus as i32))
    }

    #[inline(always)]
    fn to_i32(self) -> i32 {
        self
    }
}

/// Monomorphized consecutive-run counter storage for `i16`, `u32`, and `usize` DP tables.
pub(super) trait DpConsec: Copy {
    const ZERO: Self;
    const ONE: Self;
    fn from_usize(v: usize) -> Self;
    fn to_usize(self) -> usize;
}

macro_rules! impl_dp_consec {
    ($($t:ty),+) => {
        $(
            impl DpConsec for $t {
                const ZERO: Self = 0;
                const ONE: Self = 1;

                #[inline(always)]
                fn from_usize(v: usize) -> Self {
                    v as $t
                }

                #[inline(always)]
                fn to_usize(self) -> usize {
                    self as usize
                }
            }
        )+
    };
}

impl_dp_consec!(i16, u32, usize);

/// Rolling single-row Smith-Waterman DP used by overflow-safe `i32` ASCII DP and Unicode DP.
///
/// Tracks `fzf v0.70.0` traceback `begin` equivalence: `s1 > left_h` strictly enters the diagonal
/// match, `s1 < left_h` walks left, and only the rare tie `s1 == left_h` depends on downstream
/// `prefer_match`. Returns `None` when that tie fires and matrix fallback fits within
/// `MAX_TRACE_MATRIX_CELLS`.
#[allow(clippy::too_many_arguments)]
#[inline]
pub(super) fn run_rolling_dp<S: DpScore, C: DpConsec>(
    m: usize,
    sidx: usize,
    w: usize,
    forward: bool,
    bonus: &[i16],
    f_idx: &[usize],
    l_idx: &[usize],
    h_row: &mut [S],
    c_row: &mut [C],
    b_row: &mut [usize],
    cell_matches: impl Fn(usize, usize) -> bool,
) -> Option<TermMatch> {
    let mut ambig = false;

    let row0_end_col = l_idx[1] - 1 - sidx;
    let mut left_h = S::ZERO;
    let mut left_b = sidx;
    let mut in_gap = false;

    for col in 0..=row0_end_col {
        let j = sidx + col;
        if cell_matches(0, j) {
            let score = S::first_match(bonus[col]);
            if score > left_h {
                left_b = j;
            } else if score == left_h {
                ambig = true;
            }
            h_row[col] = score;
            c_row[col] = C::ONE;
            b_row[col] = left_b;
            left_h = score;
            in_gap = false;
        } else {
            let score = S::step_gap(left_h, in_gap);
            h_row[col] = score;
            c_row[col] = C::ZERO;
            b_row[col] = left_b;
            left_h = score;
            in_gap = true;
        }
    }

    let mut max_score = S::MIN;
    let mut max_score_pos = f_idx[m - 1] - sidx;
    let mut best_begin = sidx;

    for i in 1..m {
        let start_col = f_idx[i] - sidx;
        let match_end_col = l_idx[i] - sidx;
        let is_last_row = i + 1 == m;
        let row_end_col = if is_last_row {
            match_end_col
        } else {
            l_idx[i + 1] - 1 - sidx
        };

        let mut prev_diag_h = h_row[start_col - 1];
        let mut prev_diag_c = c_row[start_col - 1];
        let mut prev_diag_b = b_row[start_col - 1];

        let mut left_h = S::ZERO;
        let mut left_b = prev_diag_b;
        let mut in_gap = false;

        for col in start_col..=match_end_col {
            let j = sidx + col;
            let saved_h = h_row[col];
            let saved_c = c_row[col];
            let saved_b = b_row[col];

            let s2 = if col == start_col {
                S::ZERO
            } else {
                S::step_gap(left_h, in_gap)
            };

            if cell_matches(i, j) {
                let mut b = bonus[col];
                let mut c = prev_diag_c.to_usize() + 1;
                if c > 1 {
                    let fb = bonus[col + 1 - c];
                    if b >= BONUS_BOUNDARY && b > fb {
                        c = 1;
                    } else {
                        b = b.max(BONUS_CONSECUTIVE).max(fb);
                    }
                }
                let s1 = S::step_match(prev_diag_h, b);
                if col == start_col || s1 >= s2 {
                    if !is_last_row {
                        if s1 > left_h {
                            left_b = prev_diag_b;
                        } else if s1 == left_h {
                            ambig = true;
                        }
                    } else {
                        left_b = prev_diag_b;
                    }
                    h_row[col] = s1;
                    c_row[col] = C::from_usize(c);
                    b_row[col] = left_b;
                    left_h = s1;
                    in_gap = false;
                    if is_last_row && ((forward && s1 > max_score) || (!forward && s1 >= max_score))
                    {
                        max_score = s1;
                        max_score_pos = col;
                        best_begin = prev_diag_b;
                    }
                } else {
                    h_row[col] = s2;
                    c_row[col] = C::ZERO;
                    b_row[col] = left_b;
                    left_h = s2;
                    in_gap = true;
                }
            } else {
                h_row[col] = s2;
                c_row[col] = C::ZERO;
                b_row[col] = left_b;
                left_h = s2;
                in_gap = true;
            }

            prev_diag_h = saved_h;
            prev_diag_c = saved_c;
            prev_diag_b = saved_b;
        }

        for col in (match_end_col + 1)..=row_end_col {
            let s2 = S::step_gap(left_h, in_gap);
            h_row[col] = s2;
            c_row[col] = C::ZERO;
            b_row[col] = left_b;
            left_h = s2;
            in_gap = true;
        }
    }

    if ambig && m.saturating_mul(w) <= MAX_TRACE_MATRIX_CELLS {
        return None;
    }

    Some(TermMatch::single(
        max_score.to_i32(),
        best_begin.min(u32::MAX as usize) as u32,
        (sidx + max_score_pos + 1).min(u32::MAX as usize) as u32,
    ))
}

/// Full-matrix Smith-Waterman DP + exact `fzf v0.70.0` matrix backtrace (`algo.go:614-637`).
///
/// Returns `TermMatch::{begin, end}` in character (rune) indices while recording highlight
/// positions through `map_trace_pos` (byte offsets on UTF-8, identity on ASCII).
#[allow(clippy::too_many_arguments)]
#[inline]
pub(super) fn run_matrix_dp<S: DpScore, C: DpConsec>(
    m: usize,
    sidx: usize,
    w: usize,
    forward: bool,
    bonus: &[i16],
    f_idx: &[usize],
    l_idx: &[usize],
    h_mat: &mut [S],
    c_mat: &mut [C],
    out_positions: Option<&mut Vec<usize>>,
    cell_matches: impl Fn(usize, usize) -> bool,
    map_trace_pos: impl Fn(usize) -> usize,
) -> TermMatch {
    h_mat.fill(S::ZERO);
    c_mat.fill(C::ZERO);

    let row0_end_col = l_idx[1] - 1 - sidx;
    let mut left_h = S::ZERO;
    let mut in_gap = false;
    for col in 0..=row0_end_col {
        let j = sidx + col;
        if cell_matches(0, j) {
            let score = S::first_match(bonus[col]);
            h_mat[col] = score;
            c_mat[col] = C::ONE;
            left_h = score;
            in_gap = false;
        } else {
            let score = S::step_gap(left_h, in_gap);
            h_mat[col] = score;
            c_mat[col] = C::ZERO;
            left_h = score;
            in_gap = true;
        }
    }

    let mut max_score = S::MIN;
    let mut max_score_pos = f_idx[m - 1] - sidx;

    for i in 1..m {
        let start_col = f_idx[i] - sidx;
        let match_end_col = l_idx[i] - sidx;
        let is_last_row = i + 1 == m;
        let row_end_col = if is_last_row {
            match_end_col
        } else {
            l_idx[i + 1] - 1 - sidx
        };

        let prev_row_off = (i - 1) * w;
        let curr_row_off = i * w;
        let mut left_h = S::ZERO;
        let mut in_gap = false;

        for col in start_col..=match_end_col {
            let j = sidx + col;
            let s2 = if col == start_col {
                S::ZERO
            } else {
                S::step_gap(left_h, in_gap)
            };

            if cell_matches(i, j) {
                let prev_h = h_mat[prev_row_off + col - 1];
                let prev_c = c_mat[prev_row_off + col - 1].to_usize();
                let mut b = bonus[col];
                let mut c = prev_c + 1;
                if c > 1 {
                    let fb = bonus[col + 1 - c];
                    if b >= BONUS_BOUNDARY && b > fb {
                        c = 1;
                    } else {
                        b = b.max(BONUS_CONSECUTIVE).max(fb);
                    }
                }
                let s1 = S::step_match(prev_h, b);
                if col == start_col || s1 >= s2 {
                    h_mat[curr_row_off + col] = s1;
                    c_mat[curr_row_off + col] = C::from_usize(c);
                    left_h = s1;
                    in_gap = false;
                    if is_last_row && ((forward && s1 > max_score) || (!forward && s1 >= max_score))
                    {
                        max_score = s1;
                        max_score_pos = col;
                    }
                } else {
                    h_mat[curr_row_off + col] = s2;
                    c_mat[curr_row_off + col] = C::ZERO;
                    left_h = s2;
                    in_gap = true;
                }
            } else {
                h_mat[curr_row_off + col] = s2;
                c_mat[curr_row_off + col] = C::ZERO;
                left_h = s2;
                in_gap = true;
            }
        }

        for col in (match_end_col + 1)..=row_end_col {
            let s2 = S::step_gap(left_h, in_gap);
            h_mat[curr_row_off + col] = s2;
            c_mat[curr_row_off + col] = C::ZERO;
            left_h = s2;
            in_gap = true;
        }
    }

    let begin = backtrace_matrix(
        h_mat,
        c_mat,
        f_idx,
        m,
        w,
        sidx,
        max_score_pos,
        out_positions,
        &map_trace_pos,
    );

    TermMatch::single(
        max_score.to_i32(),
        begin.min(u32::MAX as usize) as u32,
        (sidx + max_score_pos + 1).min(u32::MAX as usize) as u32,
    )
}

#[allow(clippy::too_many_arguments)]
#[inline(always)]
fn backtrace_loop<S: DpScore, C: DpConsec, const RECORD: bool>(
    h_mat: &[S],
    c_mat: &[C],
    f_idx: &[usize],
    m: usize,
    w: usize,
    sidx: usize,
    max_score_pos: usize,
    mut pos_vec: Option<&mut Vec<usize>>,
    map_trace_pos: &impl Fn(usize) -> usize,
) -> usize {
    let total = m * w;
    let mut i = m - 1;
    let mut col = max_score_pos;
    let mut prefer_match = true;
    let base_len = pos_vec.as_ref().map_or(0, |v| v.len());

    let begin = loop {
        let row_off = i * w;
        let s = h_mat[row_off + col];
        let fi = f_idx[i] - sidx;
        let s1 = if i > 0 && col >= fi {
            h_mat[row_off - w + col - 1]
        } else {
            S::ZERO
        };
        let s2 = if col > fi {
            h_mat[row_off + col - 1]
        } else {
            S::ZERO
        };
        if s > s1 && (s > s2 || (s == s2 && prefer_match)) {
            let char_idx = sidx + col;
            if RECORD {
                if let Some(v) = pos_vec.as_deref_mut() {
                    v.push(map_trace_pos(char_idx));
                }
            }
            if i == 0 {
                break char_idx;
            }
            i -= 1;
        }
        prefer_match = c_mat[row_off + col].to_usize() > 1
            || (row_off + w + col + 1 < total && c_mat[row_off + w + col + 1].to_usize() > 0);
        col -= 1;
    };

    if RECORD {
        if let Some(v) = pos_vec {
            v[base_len..].reverse();
        }
    }
    begin
}

#[allow(clippy::too_many_arguments)]
#[inline]
fn backtrace_matrix<S: DpScore, C: DpConsec>(
    h_mat: &[S],
    c_mat: &[C],
    f_idx: &[usize],
    m: usize,
    w: usize,
    sidx: usize,
    max_score_pos: usize,
    out_positions: Option<&mut Vec<usize>>,
    map_trace_pos: &impl Fn(usize) -> usize,
) -> usize {
    if out_positions.is_some() {
        backtrace_loop::<S, C, true>(
            h_mat,
            c_mat,
            f_idx,
            m,
            w,
            sidx,
            max_score_pos,
            out_positions,
            map_trace_pos,
        )
    } else {
        backtrace_loop::<S, C, false>(
            h_mat,
            c_mat,
            f_idx,
            m,
            w,
            sidx,
            max_score_pos,
            None,
            map_trace_pos,
        )
    }
}
