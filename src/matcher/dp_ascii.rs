//! ASCII `fzf` V2 Smith-Waterman fuzzy dynamic programming:
//! single-character SIMD search, `[F[i]..=L[i]]` band pruning, zero-gather `b_carry`
//! rolling `i16` DP, and overflow-safe `i32` / full-matrix fallbacks.

use crate::domain::{ScoreScheme, Term, TermMatch};
use crate::matcher::query::{byte_rarity_weight, is_ultra_rare_byte};
use crate::matcher::simd;
use crate::ports::MatcherScratch;

use super::dp_core::{run_matrix_dp, run_rolling_dp};
use super::scoring::{
    ascii_class_table, bonus_lut, compute_bonus_ascii_into, initial_class, matches_ascii,
    max_possible_bonus, score_contiguous_ascii, BONUS_BOUNDARY, BONUS_CONSECUTIVE,
    BONUS_FIRST_CHAR_MULTIPLIER, I16_SAFE_PATTERN_LEN, MAX_TRACE_MATRIX_CELLS, SCORE_GAP_EXTENSION,
    SCORE_GAP_START, SCORE_MATCH,
};

/// Single-character ASCII fuzzy match matching `fzf v0.70.0` (`M == 1`):
/// - `forward == true`: left-to-right scan, stopping early at the first `bonus >= BONUS_BOUNDARY`.
/// - `forward == false`: right-to-left scan, stopping early at `bonus == max_possible_bonus(scheme)`.
#[inline]
fn fuzzy_match_1_ascii(
    text: &[u8],
    pat_byte: u8,
    cs: bool,
    scheme: ScoreScheme,
    forward: bool,
    out_positions: Option<&mut Vec<usize>>,
) -> Option<TermMatch> {
    let cls_tbl = ascii_class_table(scheme);
    let b_lut = bonus_lut(scheme);
    let init_cls = initial_class(scheme);

    let mut best_bonus: i16 = -1;
    let mut best_idx: usize = 0;

    if forward {
        let mut pos = 0usize;
        while pos < text.len() {
            let rel = if cs {
                simd::find_byte(&text[pos..], pat_byte)
            } else {
                simd::find_byte_ci(&text[pos..], pat_byte)
            };
            let Some(off) = rel else {
                break;
            };
            let idx = pos + off;
            let prev_cls = if idx == 0 {
                init_cls
            } else {
                cls_tbl[text[idx - 1] as usize]
            };
            let curr_cls = cls_tbl[text[idx] as usize];
            let bonus = b_lut[((prev_cls as usize) << 3) | (curr_cls as usize)];
            if bonus > best_bonus {
                best_bonus = bonus;
                best_idx = idx;
                if bonus >= BONUS_BOUNDARY {
                    break;
                }
            }
            pos = idx + 1;
        }
    } else {
        let max_b = max_possible_bonus(scheme);
        let mut end = text.len();
        while end > 0 {
            let rel = if cs {
                simd::rfind_byte(&text[..end], pat_byte)
            } else {
                simd::rfind_byte_ci(&text[..end], pat_byte)
            };
            let Some(idx) = rel else {
                break;
            };
            let prev_cls = if idx == 0 {
                init_cls
            } else {
                cls_tbl[text[idx - 1] as usize]
            };
            let curr_cls = cls_tbl[text[idx] as usize];
            let bonus = b_lut[((prev_cls as usize) << 3) | (curr_cls as usize)];
            if bonus > best_bonus {
                best_bonus = bonus;
                best_idx = idx;
                if bonus == max_b {
                    break;
                }
            }
            end = idx;
        }
    }

    if best_bonus < 0 {
        return None;
    }

    if let Some(pos_vec) = out_positions {
        pos_vec.push(best_idx);
    }
    let score = (SCORE_MATCH as i32) + (best_bonus as i32) * (BONUS_FIRST_CHAR_MULTIPLIER as i32);
    Some(TermMatch {
        score,
        begin: best_idx.min(u32::MAX as usize) as u32,
        end: (best_idx + 1).min(u32::MAX as usize) as u32,
    })
}

/// Forward subsequence pass populating `f_idx[0..m]` and returning `(sidx, eidx)`.
#[inline]
fn find_forward_ascii(
    text: &[u8],
    pat: &[u8],
    cs: bool,
    f_idx: &mut Vec<usize>,
) -> Option<(usize, usize)> {
    let m = pat.len();
    let n = text.len();
    let sidx = if cs {
        simd::find_byte(text, pat[0])
    } else {
        simd::find_byte_ci(text, pat[0])
    }?;

    f_idx.clear();
    f_idx.reserve(m);
    f_idx.push(sidx);

    let mut pos = sidx + 1;
    for &p_byte in &pat[1..] {
        if pos >= n {
            return None;
        }
        let off = if cs {
            simd::find_byte(&text[pos..], p_byte)
        } else {
            simd::find_byte_ci(&text[pos..], p_byte)
        }?;
        pos += off;
        f_idx.push(pos);
        pos += 1;
    }

    let f_last = f_idx[m - 1];
    let eidx = f_last
        + if cs {
            simd::rfind_byte(&text[f_last..], pat[m - 1])
        } else {
            simd::rfind_byte_ci(&text[f_last..], pat[m - 1])
        }
        .unwrap_or(0);

    Some((sidx, eidx))
}

/// Backward pass computing tight rightmost bounds `l_idx[0..m]` and precomputing `bonus[..w]`.
#[inline]
fn fill_backward_and_bonus_ascii(
    text: &[u8],
    pat: &[u8],
    cs: bool,
    sidx: usize,
    eidx: usize,
    scheme: ScoreScheme,
    scratch: &mut MatcherScratch,
) {
    let m = pat.len();
    let w = eidx - sidx + 1;

    scratch.l_idx.resize(m, 0);
    scratch.l_idx[m - 1] = eidx;
    let mut rpos = eidx;
    for i in (0..m - 1).rev() {
        let f_i = scratch.f_idx[i];
        let off = if cs {
            simd::rfind_byte(&text[f_i..rpos], pat[i])
        } else {
            simd::rfind_byte_ci(&text[f_i..rpos], pat[i])
        }
        .unwrap_or(0);
        rpos = f_i + off;
        scratch.l_idx[i] = rpos;
    }

    if scratch.bonus.len() < w {
        scratch.bonus.resize(w, 0);
    }
    compute_bonus_ascii_into(text, sidx, w, scheme, &mut scratch.bonus[..w]);
}

/// ASCII `fzf` V2 Smith-Waterman fuzzy matcher with `[F[i]..=L[i]]` band pruning,
/// rare-byte pre-rejection, SIMD bonus precomputation, and `b_carry` rolling DP.
#[allow(clippy::too_many_arguments)]
pub(super) fn fuzzy_match_v2_ascii(
    term: &Term,
    text: &[u8],
    scheme: ScoreScheme,
    forward: bool,
    needs_span: bool,
    scratch: &mut MatcherScratch,
    mut out_positions: Option<&mut Vec<usize>>,
) -> Option<TermMatch> {
    let cs = term.case_sensitive;
    let pat = if cs {
        &term.raw_pattern
    } else {
        &term.lower_pattern
    };
    let m = pat.len();
    let n = text.len();

    if m == 0 {
        return Some(TermMatch {
            score: 0,
            begin: 0,
            end: 0,
        });
    }
    if m > n {
        return None;
    }
    if m == 1 {
        return fuzzy_match_1_ascii(text, pat[0], cs, scheme, forward, out_positions);
    }

    // Only precheck the rarest byte when it is genuinely rare (weight <= 30) and strictly
    // rarer than `pat[0]`, avoiding extra scans on common letters.
    if n >= 24
        && term.rarest_idx > 0
        && term.rarest_idx < m
        && is_ultra_rare_byte(pat[term.rarest_idx], cs)
        && byte_rarity_weight(pat[term.rarest_idx], cs) < byte_rarity_weight(pat[0], cs)
    {
        let rb = pat[term.rarest_idx];
        let found = if cs {
            simd::find_byte(text, rb)
        } else {
            simd::find_byte_ci(text, rb)
        };
        if found.is_none() {
            return None;
        }
    }

    let (sidx, eidx) = find_forward_ascii(text, pat, cs, &mut scratch.f_idx)?;
    let w = eidx - sidx + 1;

    // When `w == m`, `sidx..=eidx` is the unique valid alignment.
    if w == m {
        let score = score_contiguous_ascii(text, sidx, m, scheme);
        if let Some(pos_vec) = out_positions {
            pos_vec.extend(sidx..sidx + m);
        }
        return Some(TermMatch {
            score,
            begin: sidx.min(u32::MAX as usize) as u32,
            end: (eidx + 1).min(u32::MAX as usize) as u32,
        });
    }

    fill_backward_and_bonus_ascii(text, pat, cs, sidx, eidx, scheme, scratch);

    let use_i16 = m <= I16_SAFE_PATTERN_LEN;
    let can_matrix_trace =
        out_positions.is_some() && m.saturating_mul(w) <= MAX_TRACE_MATRIX_CELLS;

    if let Some(pos_vec) = out_positions.as_deref_mut() {
        if can_matrix_trace {
            return Some(if use_i16 {
                dp_ascii_matrix_i16(text, pat, cs, sidx, w, forward, scratch, Some(pos_vec))
            } else {
                dp_ascii_matrix_i32(text, pat, cs, sidx, w, forward, scratch, Some(pos_vec))
            });
        }
        // Oversized matrix (`m * w > MAX_TRACE_MATRIX_CELLS`): compute exact score with
        // rolling `i32` DP and emit valid positions within `[F[i]..=L[i]]` without OOM.
        let tm = dp_ascii_rolling_i32(text, pat, cs, sidx, w, forward, scratch);
        pos_vec.extend_from_slice(&scratch.f_idx[..m]);
        return Some(tm);
    }

    if use_i16 {
        if !needs_span {
            Some(dp_ascii_rolling_i16_score_only(
                text, pat, cs, sidx, w, scratch,
            ))
        } else if w <= u16::MAX as usize {
            Some(dp_ascii_rolling_i16_span_u16(
                text, pat, cs, sidx, w, forward, scratch,
            ))
        } else {
            Some(dp_ascii_rolling_i16_span_usize(
                text, pat, cs, sidx, w, forward, scratch,
            ))
        }
    } else {
        Some(dp_ascii_rolling_i32(
            text, pat, cs, sidx, w, forward, scratch,
        ))
    }
}

/// Exact `fzf v0.70.0` Phase 4 matrix fallback for rare ambiguous (`s1 == prev_h`) lanes
/// flagged by vertical NEON DP (`m <= 512`, `w <= 512`).
#[cfg(all(target_arch = "aarch64", target_endian = "little"))]
pub(super) fn exact_matrix_term_ascii(
    text: &[u8],
    pat: &[u8],
    cs: bool,
    scheme: ScoreScheme,
    forward: bool,
    scratch: &mut MatcherScratch,
) -> TermMatch {
    let (sidx, eidx) = find_forward_ascii(text, pat, cs, &mut scratch.f_idx)
        .expect("exact_matrix_term_ascii requires a matching ASCII line");
    let w = eidx - sidx + 1;
    fill_backward_and_bonus_ascii(text, pat, cs, sidx, eidx, scheme, scratch);
    dp_ascii_matrix_i16(text, pat, cs, sidx, w, forward, scratch, None)
}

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
/// When `WITH_SPAN` is true, tracks `fzf v0.70.0` Phase 4 equivalence (`s1 > left_h` takes
/// `prev_diag_b`, `s1 < left_h` walks left) and returns `None` on the rare `s1 == left_h` tie
/// so the caller falls back to full matrix Phase 4 backtrace.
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

fn dp_ascii_rolling_i16_score_only(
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
fn dp_ascii_rolling_i16_span_u16(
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
fn dp_ascii_rolling_i16_span_usize(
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

/// Rolling single-row `i32` DP for large ASCII patterns (`m > 1024`), avoiding `i16` overflow.
fn dp_ascii_rolling_i32(
    text: &[u8],
    pat: &[u8],
    cs: bool,
    sidx: usize,
    w: usize,
    forward: bool,
    scratch: &mut MatcherScratch,
) -> TermMatch {
    let m = pat.len();
    let mut h_row = vec![0i32; w];
    let mut c_row = vec![0usize; w];
    let mut b_row = vec![0usize; w];

    if let Some(tm) = run_rolling_dp::<i32, usize>(
        m,
        sidx,
        w,
        forward,
        &scratch.bonus[..w],
        &scratch.f_idx[..m],
        &scratch.l_idx[..m],
        &mut h_row,
        &mut c_row,
        &mut b_row,
        |i, j| matches_ascii(text[j], pat[i], cs),
        |pos| pos,
    ) {
        tm
    } else {
        dp_ascii_matrix_i32(text, pat, cs, sidx, w, forward, scratch, None)
    }
}

#[allow(clippy::too_many_arguments)]
fn dp_ascii_matrix_i16(
    text: &[u8],
    pat: &[u8],
    cs: bool,
    sidx: usize,
    w: usize,
    forward: bool,
    scratch: &mut MatcherScratch,
    out_positions: Option<&mut Vec<usize>>,
) -> TermMatch {
    let m = pat.len();
    let total = m * w;
    if scratch.h_matrix.len() < total {
        scratch.h_matrix.resize(total, 0);
    }
    if scratch.c_matrix.len() < total {
        scratch.c_matrix.resize(total, 0);
    }
    run_matrix_dp::<i16, i16>(
        m,
        sidx,
        w,
        forward,
        &scratch.bonus[..w],
        &scratch.f_idx[..m],
        &scratch.l_idx[..m],
        &mut scratch.h_matrix[..total],
        &mut scratch.c_matrix[..total],
        out_positions,
        |i, j| matches_ascii(text[j], pat[i], cs),
        |pos| pos,
    )
}

#[allow(clippy::too_many_arguments)]
fn dp_ascii_matrix_i32(
    text: &[u8],
    pat: &[u8],
    cs: bool,
    sidx: usize,
    w: usize,
    forward: bool,
    scratch: &mut MatcherScratch,
    out_positions: Option<&mut Vec<usize>>,
) -> TermMatch {
    let m = pat.len();
    let total = m * w;
    let mut h_mat = vec![0i32; total];
    let mut c_mat = vec![0u32; total];
    run_matrix_dp::<i32, u32>(
        m,
        sidx,
        w,
        forward,
        &scratch.bonus[..w],
        &scratch.f_idx[..m],
        &scratch.l_idx[..m],
        &mut h_mat,
        &mut c_mat,
        out_positions,
        |i, j| matches_ascii(text[j], pat[i], cs),
        |pos| pos,
    )
}
