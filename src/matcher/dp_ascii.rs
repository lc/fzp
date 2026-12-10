//! ASCII `fzf` V2 Smith-Waterman fuzzy dynamic programming:
//! single-character SIMD search, `[F[i]..=L[i]]` band pruning, rolling `i16` DP
//! dispatch, and overflow-safe `i32` / full-matrix fallbacks.

use crate::domain::{ScoreScheme, Term, TermMatch};
use crate::matcher::query::{byte_rarity_weight, is_ultra_rare_byte};
use crate::matcher::simd;
use crate::ports::MatcherScratch;

use super::dp_ascii_rolling::{
    dp_ascii_rolling_i16_score_only, dp_ascii_rolling_i16_span_u16,
    dp_ascii_rolling_i16_span_usize,
};
use super::dp_core::{run_matrix_dp, run_rolling_dp};
use super::scoring::{
    ascii_class_table, bonus_lut, compute_bonus_ascii_into, initial_class, matches_ascii,
    max_possible_bonus, score_contiguous_ascii, BONUS_BOUNDARY, BONUS_FIRST_CHAR_MULTIPLIER,
    I16_SAFE_PATTERN_LEN, MAX_TRACE_MATRIX_CELLS, SCORE_MATCH,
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
#[inline(always)]
pub(super) fn find_forward_ascii(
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
    out_positions: Option<&mut Vec<usize>>,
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
        found?;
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

    if let Some(pos_vec) = out_positions {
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

/// Exact `fzf v0.70.0` matrix backtrace fallback for rare ambiguous (`s1 == left_h`) lanes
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
pub(super) fn dp_ascii_matrix_i16(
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
