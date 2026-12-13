//! Unicode UTF-8 lossy decoding, asymmetric normalization, and `fzf` V2 fuzzy/exact/anchored
//! matching for non-ASCII lines or non-ASCII patterns.
//!
//! `TermMatch::{begin, end}` are returned in Unicode scalar (rune) indices while
//! `out_positions` collects UTF-8 byte offsets for TUI match highlighting.

use crate::domain::{ScoreScheme, Term, TermKind, TermMatch};
use crate::matcher::unicode::{char_class_unicode, normalize_char_for_match, normalize_rune};
use crate::ports::MatcherScratch;

use super::dp_core::{run_matrix_dp, run_rolling_dp};
use super::scoring::{
    ascii_class_table, bonus_boundary_white, bonus_lut, initial_class, max_possible_bonus,
    score_contiguous_bonuses, score_equal_match, score_exact_boundary, BONUS_BOUNDARY,
    BONUS_FIRST_CHAR_MULTIPLIER, I16_SAFE_PATTERN_LEN, MAX_TRACE_MATRIX_CELLS, SCORE_MATCH,
};

fn decode_utf8_lossy_into(bytes: &[u8], mut push: impl FnMut(usize, char)) {
    let mut offset = 0usize;
    while offset < bytes.len() {
        match std::str::from_utf8(&bytes[offset..]) {
            Ok(valid) => {
                for (rel, ch) in valid.char_indices() {
                    push(offset + rel, ch);
                }
                break;
            }
            Err(err) => {
                let valid_up_to = err.valid_up_to();
                if valid_up_to > 0 {
                    let valid = std::str::from_utf8(&bytes[offset..offset + valid_up_to])
                        .expect("Utf8Error::valid_up_to guarantees valid UTF-8 prefix");
                    for (rel, ch) in valid.char_indices() {
                        push(offset + rel, ch);
                    }
                    offset += valid_up_to;
                }
                let err_len = err.error_len().unwrap_or(bytes.len() - offset).max(1);
                push(offset, char::REPLACEMENT_CHARACTER);
                offset += err_len;
            }
        }
    }
}

fn prepare_unicode_scratch(
    text: &[u8],
    case_sensitive: bool,
    pre_fold_latin: bool,
    trace: bool,
    scratch: &mut MatcherScratch,
) {
    scratch.text_chars.clear();
    scratch.text_byte_offsets.clear();
    if trace {
        decode_utf8_lossy_into(text, |offset, ch| {
            scratch.text_chars.push(ch);
            scratch.text_byte_offsets.push(offset);
        });
        scratch.text_byte_offsets.push(text.len());
    } else {
        decode_utf8_lossy_into(text, |_, ch| scratch.text_chars.push(ch));
    }
    scratch.norm_chars.clear();
    scratch.norm_chars.extend(
        scratch
            .text_chars
            .iter()
            .map(|&ch| normalize_char_for_match(ch, case_sensitive, !pre_fold_latin)),
    );
}

/// Stores bonuses relative to the scoring window. Its first character still
/// depends on the preceding original character, including case and accents.
fn prepare_bonuses(scratch: &mut MatcherScratch, scheme: ScoreScheme, start: usize, end: usize) {
    let b_lut = bonus_lut(scheme);
    // Even a Unicode line can be mostly ASCII. Reuse the scoring table for those characters.
    let ascii_classes = ascii_class_table(scheme);
    let class = |ch: char| {
        if ch.is_ascii() {
            ascii_classes[ch as usize]
        } else {
            char_class_unicode(ch, scheme) as u8
        }
    };
    let mut prev_cls = if start == 0 {
        initial_class(scheme)
    } else {
        class(scratch.text_chars[start - 1])
    };
    scratch.bonus_u.clear();
    scratch
        .bonus_u
        .extend(scratch.text_chars[start..end].iter().map(|&ch| {
            let curr_cls = class(ch);
            let bonus = b_lut[((prev_cls as usize) << 3) | (curr_cls as usize)];
            prev_cls = curr_cls;
            bonus
        }));
}

/// Asymmetric character match matching `fzf 0.70.0`:
/// when `fold_ascii_pat` is true (non-literal, mixed/non-ASCII pattern), ASCII pattern chars
/// match Latin-folded text chars while non-ASCII pattern chars require exact case-folded equality.
#[inline(always)]
fn unicode_char_matches(tc_folded: char, pat_char: char, fold_ascii_pat: bool) -> bool {
    tc_folded == pat_char
        || (fold_ascii_pat && pat_char.is_ascii() && normalize_rune(tc_folded) == pat_char)
}

#[inline]
fn unicode_slice_matches(norm: &[char], pat: &[char], start: usize, fold_ascii_pat: bool) -> bool {
    if !fold_ascii_pat {
        return norm[start..start + pat.len()] == *pat;
    }
    norm[start..start + pat.len()]
        .iter()
        .zip(pat.iter())
        .all(|(&tc, &pc)| unicode_char_matches(tc, pc, true))
}

#[inline(always)]
fn has_unicode_word_boundaries(chars: &[char], start: usize, end: usize) -> bool {
    let left_ok = start == 0 || !chars[start - 1].is_alphanumeric();
    let right_ok = end == chars.len() || !chars[end].is_alphanumeric();
    left_ok && right_ok
}

pub(super) fn match_term_unicode(
    term: &Term,
    text: &[u8],
    scheme: ScoreScheme,
    literal: bool,
    forward: bool,
    scratch: &mut MatcherScratch,
    out_positions: Option<&mut Vec<usize>>,
) -> Option<TermMatch> {
    let pat = &term.norm_chars;
    let m = pat.len();
    if m == 0 {
        return Some(TermMatch::ZERO);
    }
    if text.is_empty() {
        return None;
    }

    // Pure-ASCII patterns in non-literal mode can pre-fold every text character once in O(n),
    // keeping inner DP comparisons to plain equality. Mixed/non-ASCII patterns keep text chars
    // case-folded only and apply Latin folding selectively on ASCII pattern characters.
    let pre_fold_latin = term.is_ascii && !literal;
    let fold_ascii_pat = !term.is_ascii && !literal;

    prepare_unicode_scratch(
        text,
        term.case_sensitive,
        pre_fold_latin,
        out_positions.is_some(),
        scratch,
    );
    let n = scratch.norm_chars.len();
    if m > n {
        return None;
    }

    // Multi-character fuzzy matching first narrows the window by subsequence search.
    if term.kind != TermKind::Fuzzy || m == 1 {
        prepare_bonuses(scratch, scheme, 0, n);
    }
    match term.kind {
        TermKind::Fuzzy => {
            fuzzy_match_v2_unicode(pat, scheme, forward, fold_ascii_pat, scratch, out_positions)
        }
        TermKind::Exact => {
            exact_match_unicode(pat, forward, fold_ascii_pat, scratch, out_positions)
        }
        TermKind::ExactBoundary => exact_boundary_match_unicode(
            pat,
            scheme,
            forward,
            fold_ascii_pat,
            scratch,
            out_positions,
        ),
        TermKind::Prefix => prefix_match_unicode(pat, fold_ascii_pat, scratch, out_positions),
        TermKind::Suffix => suffix_match_unicode(pat, fold_ascii_pat, scratch, out_positions),
        TermKind::Equal => equal_match_unicode(pat, scheme, fold_ascii_pat, scratch, out_positions),
    }
}

fn fuzzy_match_v2_unicode(
    pat: &[char],
    scheme: ScoreScheme,
    forward: bool,
    fold_ascii_pat: bool,
    scratch: &mut MatcherScratch,
    out_positions: Option<&mut Vec<usize>>,
) -> Option<TermMatch> {
    let m = pat.len();
    let n = scratch.norm_chars.len();

    if m == 1 {
        let target = pat[0];
        let mut best_bonus: i16 = -1;
        let mut best_idx = 0usize;
        if forward {
            for idx in 0..n {
                if unicode_char_matches(scratch.norm_chars[idx], target, fold_ascii_pat) {
                    let b = scratch.bonus_u[idx];
                    if b > best_bonus {
                        best_bonus = b;
                        best_idx = idx;
                        if b >= BONUS_BOUNDARY {
                            break;
                        }
                    }
                }
            }
        } else {
            let max_b = max_possible_bonus(scheme);
            for idx in (0..n).rev() {
                if unicode_char_matches(scratch.norm_chars[idx], target, fold_ascii_pat) {
                    let b = scratch.bonus_u[idx];
                    if b > best_bonus {
                        best_bonus = b;
                        best_idx = idx;
                        if b == max_b {
                            break;
                        }
                    }
                }
            }
        }
        if best_bonus < 0 {
            return None;
        }
        if let Some(pos_vec) = out_positions {
            pos_vec.push(scratch.text_byte_offsets[best_idx]);
        }
        let score =
            (SCORE_MATCH as i32) + (best_bonus as i32) * (BONUS_FIRST_CHAR_MULTIPLIER as i32);
        return Some(TermMatch::single(
            score,
            best_idx.min(u32::MAX as usize) as u32,
            (best_idx + 1).min(u32::MAX as usize) as u32,
        ));
    }

    scratch.f_idx.clear();
    scratch.f_idx.reserve(m);
    let mut pos = 0usize;
    for &pch in pat {
        let mut found = None;
        while pos < n {
            if unicode_char_matches(scratch.norm_chars[pos], pch, fold_ascii_pat) {
                found = Some(pos);
                pos += 1;
                break;
            }
            pos += 1;
        }
        scratch.f_idx.push(found?);
    }

    let sidx = scratch.f_idx[0];
    let f_last = scratch.f_idx[m - 1];
    let mut eidx = f_last;
    for j in (f_last..n).rev() {
        if unicode_char_matches(scratch.norm_chars[j], pat[m - 1], fold_ascii_pat) {
            eidx = j;
            break;
        }
    }

    prepare_bonuses(scratch, scheme, sidx, eidx + 1);
    let w = eidx - sidx + 1;
    if w == m {
        let score = score_contiguous_bonuses(&scratch.bonus_u, 0, m);
        return Some(finish_contiguous_unicode(
            scratch,
            sidx,
            eidx + 1,
            score,
            out_positions,
        ));
    }

    scratch.l_idx.resize(m, 0);
    scratch.l_idx[m - 1] = eidx;
    let mut rpos = eidx;
    for i in (0..m - 1).rev() {
        let f_i = scratch.f_idx[i];
        let mut found = f_i;
        for j in (f_i..rpos).rev() {
            if unicode_char_matches(scratch.norm_chars[j], pat[i], fold_ascii_pat) {
                found = j;
                break;
            }
        }
        scratch.l_idx[i] = found;
        rpos = found;
    }

    let use_i16 = m <= I16_SAFE_PATTERN_LEN;
    let can_matrix_trace = out_positions.is_some() && m.saturating_mul(w) <= MAX_TRACE_MATRIX_CELLS;

    if let Some(pos_vec) = out_positions {
        if can_matrix_trace {
            return Some(if use_i16 {
                dp_unicode_matrix_i16(
                    pat,
                    sidx,
                    w,
                    forward,
                    fold_ascii_pat,
                    scratch,
                    Some(pos_vec),
                )
            } else {
                dp_unicode_matrix_i32(
                    pat,
                    sidx,
                    w,
                    forward,
                    fold_ascii_pat,
                    scratch,
                    Some(pos_vec),
                )
            });
        }
        let tm = dp_unicode_rolling_i32(pat, sidx, w, forward, fold_ascii_pat, scratch);
        for &char_idx in &scratch.f_idx[..m] {
            pos_vec.push(scratch.text_byte_offsets[char_idx]);
        }
        return Some(tm);
    }

    if use_i16 {
        Some(dp_unicode_rolling_i16(
            pat,
            sidx,
            w,
            forward,
            fold_ascii_pat,
            scratch,
        ))
    } else {
        Some(dp_unicode_rolling_i32(
            pat,
            sidx,
            w,
            forward,
            fold_ascii_pat,
            scratch,
        ))
    }
}

fn dp_unicode_rolling_i16(
    pat: &[char],
    sidx: usize,
    w: usize,
    forward: bool,
    fold_ascii_pat: bool,
    scratch: &mut MatcherScratch,
) -> TermMatch {
    let m = pat.len();
    scratch.h_row.resize(w, 0);
    scratch.c_row.resize(w, 0);

    // Stack buffer for common Unicode lines (`<= 256` chars), heap fallback only for wide windows.
    let mut b_stack = [0usize; 256];
    let mut b_heap: Vec<usize> = Vec::new();
    let b_row: &mut [usize] = if w <= 256 {
        &mut b_stack[..w]
    } else {
        b_heap.resize(w, 0);
        &mut b_heap[..w]
    };

    let norm = &scratch.norm_chars;
    if let Some(tm) = run_rolling_dp::<i16, i16>(
        m,
        sidx,
        w,
        forward,
        &scratch.bonus_u,
        &scratch.f_idx[..m],
        &scratch.l_idx[..m],
        &mut scratch.h_row[..w],
        &mut scratch.c_row[..w],
        b_row,
        |i, j| unicode_char_matches(norm[j], pat[i], fold_ascii_pat),
    ) {
        tm
    } else {
        dp_unicode_matrix_i16(pat, sidx, w, forward, fold_ascii_pat, scratch, None)
    }
}

fn dp_unicode_rolling_i32(
    pat: &[char],
    sidx: usize,
    w: usize,
    forward: bool,
    fold_ascii_pat: bool,
    scratch: &mut MatcherScratch,
) -> TermMatch {
    let m = pat.len();
    let mut h_row = vec![0i32; w];
    let mut c_row = vec![0usize; w];
    let mut b_row = vec![0usize; w];

    let norm = &scratch.norm_chars;
    if let Some(tm) = run_rolling_dp::<i32, usize>(
        m,
        sidx,
        w,
        forward,
        &scratch.bonus_u,
        &scratch.f_idx[..m],
        &scratch.l_idx[..m],
        &mut h_row,
        &mut c_row,
        &mut b_row,
        |i, j| unicode_char_matches(norm[j], pat[i], fold_ascii_pat),
    ) {
        tm
    } else {
        dp_unicode_matrix_i32(pat, sidx, w, forward, fold_ascii_pat, scratch, None)
    }
}

fn dp_unicode_matrix_i16(
    pat: &[char],
    sidx: usize,
    w: usize,
    forward: bool,
    fold_ascii_pat: bool,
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
    let norm = &scratch.norm_chars;
    let byte_offsets = &scratch.text_byte_offsets;
    run_matrix_dp::<i16, i16>(
        m,
        sidx,
        w,
        forward,
        &scratch.bonus_u,
        &scratch.f_idx[..m],
        &scratch.l_idx[..m],
        &mut scratch.h_matrix[..total],
        &mut scratch.c_matrix[..total],
        out_positions,
        |i, j| unicode_char_matches(norm[j], pat[i], fold_ascii_pat),
        |char_idx| byte_offsets[char_idx],
    )
}

fn dp_unicode_matrix_i32(
    pat: &[char],
    sidx: usize,
    w: usize,
    forward: bool,
    fold_ascii_pat: bool,
    scratch: &mut MatcherScratch,
    out_positions: Option<&mut Vec<usize>>,
) -> TermMatch {
    let m = pat.len();
    let total = m * w;
    let mut h_mat = vec![0i32; total];
    let mut c_mat = vec![0u32; total];
    let norm = &scratch.norm_chars;
    let byte_offsets = &scratch.text_byte_offsets;
    run_matrix_dp::<i32, u32>(
        m,
        sidx,
        w,
        forward,
        &scratch.bonus_u,
        &scratch.f_idx[..m],
        &scratch.l_idx[..m],
        &mut h_mat,
        &mut c_mat,
        out_positions,
        |i, j| unicode_char_matches(norm[j], pat[i], fold_ascii_pat),
        |char_idx| byte_offsets[char_idx],
    )
}

/// Exact Unicode substring match matching `fzf 0.70.0` `ExactMatchNaive`.
fn exact_match_unicode(
    pat: &[char],
    forward: bool,
    fold_ascii_pat: bool,
    scratch: &MatcherScratch,
    out_positions: Option<&mut Vec<usize>>,
) -> Option<TermMatch> {
    let m = pat.len();
    let norm = &scratch.norm_chars;
    let n = norm.len();
    if m > n {
        return None;
    }

    let mut best_bonus: i16 = -1;
    let mut best_idx = 0usize;
    if forward {
        for idx in 0..=n - m {
            if unicode_slice_matches(norm, pat, idx, fold_ascii_pat) {
                let bonus = scratch.bonus_u[idx];
                if bonus > best_bonus {
                    best_bonus = bonus;
                    best_idx = idx;
                    if bonus >= BONUS_BOUNDARY {
                        break;
                    }
                }
            }
        }
    } else {
        for idx in (0..=n - m).rev() {
            if unicode_slice_matches(norm, pat, idx, fold_ascii_pat) {
                let bonus = scratch.bonus_u[idx];
                if bonus > best_bonus {
                    best_bonus = bonus;
                    best_idx = idx;
                    if bonus >= BONUS_BOUNDARY {
                        break;
                    }
                }
            }
        }
    }
    if best_bonus < 0 {
        return None;
    }
    let score = score_contiguous_bonuses(&scratch.bonus_u, best_idx, m);
    Some(finish_contiguous_unicode(
        scratch,
        best_idx,
        best_idx + m,
        score,
        out_positions,
    ))
}

/// Exact Unicode word-boundary match (`'word'`) matching `fzf 0.70.0`.
fn exact_boundary_match_unicode(
    pat: &[char],
    scheme: ScoreScheme,
    forward: bool,
    fold_ascii_pat: bool,
    scratch: &MatcherScratch,
    out_positions: Option<&mut Vec<usize>>,
) -> Option<TermMatch> {
    let m = pat.len();
    let norm = &scratch.norm_chars;
    let n = norm.len();
    if m > n {
        return None;
    }

    let found = if forward {
        (0..=n - m).find(|&idx| {
            unicode_slice_matches(norm, pat, idx, fold_ascii_pat)
                && has_unicode_word_boundaries(&scratch.text_chars, idx, idx + m)
        })
    } else {
        (0..=n - m).rev().find(|&idx| {
            unicode_slice_matches(norm, pat, idx, fold_ascii_pat)
                && has_unicode_word_boundaries(&scratch.text_chars, idx, idx + m)
        })
    }?;

    let prev_is_us = found > 0 && scratch.text_chars[found - 1] == '_';
    let next_is_us = found + m < n && scratch.text_chars[found + m] == '_';
    let first_bonus = if found == 0 {
        bonus_boundary_white(scheme)
    } else {
        scratch.bonus_u[found]
    };
    let score = score_exact_boundary(m, first_bonus, prev_is_us, next_is_us, scheme);
    Some(finish_contiguous_unicode(
        scratch,
        found,
        found + m,
        score,
        out_positions,
    ))
}

#[inline(always)]
fn trim_unicode_start(text_chars: &[char], keep_leading_ws: bool) -> usize {
    if keep_leading_ws {
        return 0;
    }
    text_chars
        .iter()
        .position(|c| !c.is_whitespace())
        .unwrap_or(text_chars.len())
}

#[inline(always)]
fn trim_unicode_end(text_chars: &[char], keep_trailing_ws: bool) -> usize {
    if keep_trailing_ws {
        return text_chars.len();
    }
    text_chars
        .iter()
        .rposition(|c| !c.is_whitespace())
        .map_or(0, |i| i + 1)
}

#[inline(always)]
fn finish_contiguous_unicode(
    scratch: &MatcherScratch,
    start: usize,
    end: usize,
    score: i32,
    out_positions: Option<&mut Vec<usize>>,
) -> TermMatch {
    if let Some(pos_vec) = out_positions {
        pos_vec.extend_from_slice(&scratch.text_byte_offsets[start..end]);
    }
    TermMatch::single(
        score,
        start.min(u32::MAX as usize) as u32,
        end.min(u32::MAX as usize) as u32,
    )
}

fn prefix_match_unicode(
    pat: &[char],
    fold_ascii_pat: bool,
    scratch: &MatcherScratch,
    out_positions: Option<&mut Vec<usize>>,
) -> Option<TermMatch> {
    let m = pat.len();
    let norm = &scratch.norm_chars;
    let start = trim_unicode_start(&scratch.text_chars, pat[0].is_whitespace());
    if norm.len() - start < m || !unicode_slice_matches(norm, pat, start, fold_ascii_pat) {
        return None;
    }
    let score = score_contiguous_bonuses(&scratch.bonus_u, start, m);
    Some(finish_contiguous_unicode(
        scratch,
        start,
        start + m,
        score,
        out_positions,
    ))
}

fn suffix_match_unicode(
    pat: &[char],
    fold_ascii_pat: bool,
    scratch: &MatcherScratch,
    out_positions: Option<&mut Vec<usize>>,
) -> Option<TermMatch> {
    let m = pat.len();
    let norm = &scratch.norm_chars;
    let end = trim_unicode_end(&scratch.text_chars, pat[m - 1].is_whitespace());
    if end < m {
        return None;
    }
    let start = end - m;
    if !unicode_slice_matches(norm, pat, start, fold_ascii_pat) {
        return None;
    }
    let score = score_contiguous_bonuses(&scratch.bonus_u, start, m);
    Some(finish_contiguous_unicode(
        scratch,
        start,
        end,
        score,
        out_positions,
    ))
}

fn equal_match_unicode(
    pat: &[char],
    scheme: ScoreScheme,
    fold_ascii_pat: bool,
    scratch: &MatcherScratch,
    out_positions: Option<&mut Vec<usize>>,
) -> Option<TermMatch> {
    let m = pat.len();
    let norm = &scratch.norm_chars;
    let start = trim_unicode_start(&scratch.text_chars, pat[0].is_whitespace());
    let end = trim_unicode_end(&scratch.text_chars, pat[m - 1].is_whitespace());
    if end < start || end - start != m || !unicode_slice_matches(norm, pat, start, fold_ascii_pat) {
        return None;
    }
    let score = score_equal_match(m, scheme);
    Some(finish_contiguous_unicode(
        scratch,
        start,
        end,
        score,
        out_positions,
    ))
}
