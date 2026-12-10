//! Unicode UTF-8 lossy decoding, normalization, and `fzf` V2 fuzzy/exact/anchored matching
//! for non-ASCII lines or non-ASCII patterns.

use crate::domain::{ScoreScheme, Term, TermKind, TermMatch};
use crate::matcher::unicode::{char_class_unicode, normalize_char_for_match};
use crate::ports::MatcherScratch;

use super::dp_core::{run_matrix_dp, run_rolling_dp};
use super::scoring::{
    bonus_lut, initial_class, max_possible_bonus, score_contiguous_bonuses, BONUS_BOUNDARY,
    BONUS_FIRST_CHAR_MULTIPLIER, I16_SAFE_PATTERN_LEN, MAX_TRACE_MATRIX_CELLS, SCORE_MATCH,
};

fn decode_utf8_lossy_into(bytes: &[u8], chars: &mut Vec<char>, byte_offsets: &mut Vec<usize>) {
    chars.clear();
    byte_offsets.clear();
    let mut offset = 0usize;
    while offset < bytes.len() {
        match std::str::from_utf8(&bytes[offset..]) {
            Ok(valid) => {
                for (rel, ch) in valid.char_indices() {
                    chars.push(ch);
                    byte_offsets.push(offset + rel);
                }
                break;
            }
            Err(err) => {
                let valid_up_to = err.valid_up_to();
                if valid_up_to > 0 {
                    if let Ok(valid) = std::str::from_utf8(&bytes[offset..offset + valid_up_to]) {
                        for (rel, ch) in valid.char_indices() {
                            chars.push(ch);
                            byte_offsets.push(offset + rel);
                        }
                    }
                    offset += valid_up_to;
                }
                let err_len = err.error_len().unwrap_or(bytes.len() - offset).max(1);
                chars.push('\u{FFFD}');
                byte_offsets.push(offset);
                offset += err_len;
            }
        }
    }
    // Sentinel end offset so character `i` spans `byte_offsets[i]..byte_offsets[i + 1]`.
    byte_offsets.push(bytes.len());
}

fn prepare_unicode_scratch(
    text: &[u8],
    case_sensitive: bool,
    literal: bool,
    scheme: ScoreScheme,
    scratch: &mut MatcherScratch,
) {
    decode_utf8_lossy_into(text, &mut scratch.text_chars, &mut scratch.text_byte_offsets);
    let n = scratch.text_chars.len();
    scratch.norm_chars.clear();
    scratch.norm_chars.reserve(n);
    scratch.bonus_u.clear();
    scratch.bonus_u.reserve(n);

    let b_lut = bonus_lut(scheme);
    let mut prev_cls = initial_class(scheme);
    for &ch in &scratch.text_chars {
        let norm = normalize_char_for_match(ch, case_sensitive, literal);
        scratch.norm_chars.push(norm);
        let curr_cls = char_class_unicode(ch, scheme) as u8;
        scratch
            .bonus_u
            .push(b_lut[((prev_cls as usize) << 3) | (curr_cls as usize)]);
        prev_cls = curr_cls;
    }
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
        return Some(TermMatch {
            score: 0,
            begin: 0,
            end: 0,
        });
    }
    if text.is_empty() {
        return None;
    }

    prepare_unicode_scratch(text, term.case_sensitive, literal, scheme, scratch);
    let n = scratch.norm_chars.len();
    if m > n {
        return None;
    }

    match term.kind {
        TermKind::Fuzzy => fuzzy_match_v2_unicode(pat, scheme, forward, scratch, out_positions),
        TermKind::Exact => exact_match_unicode(pat, scheme, scratch, out_positions),
        TermKind::Prefix => prefix_match_unicode(pat, scratch, out_positions),
        TermKind::Suffix => suffix_match_unicode(pat, scratch, out_positions),
        TermKind::Equal => equal_match_unicode(pat, scratch, out_positions),
    }
}

fn fuzzy_match_v2_unicode(
    pat: &[char],
    scheme: ScoreScheme,
    forward: bool,
    scratch: &mut MatcherScratch,
    mut out_positions: Option<&mut Vec<usize>>,
) -> Option<TermMatch> {
    let m = pat.len();
    let n = scratch.norm_chars.len();

    if m == 1 {
        let target = pat[0];
        let mut best_bonus: i16 = -1;
        let mut best_idx = 0usize;
        if forward {
            for idx in 0..n {
                if scratch.norm_chars[idx] == target {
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
                if scratch.norm_chars[idx] == target {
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
        let byte_start = scratch.text_byte_offsets[best_idx];
        let byte_end = scratch.text_byte_offsets[best_idx + 1];
        if let Some(pos_vec) = out_positions {
            pos_vec.push(byte_start);
        }
        let score =
            (SCORE_MATCH as i32) + (best_bonus as i32) * (BONUS_FIRST_CHAR_MULTIPLIER as i32);
        return Some(TermMatch {
            score,
            begin: byte_start.min(u32::MAX as usize) as u32,
            end: byte_end.min(u32::MAX as usize) as u32,
        });
    }

    scratch.f_idx.clear();
    scratch.f_idx.reserve(m);
    let mut pos = 0usize;
    for &pch in pat {
        let mut found = None;
        while pos < n {
            if scratch.norm_chars[pos] == pch {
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
        if scratch.norm_chars[j] == pat[m - 1] {
            eidx = j;
            break;
        }
    }

    let w = eidx - sidx + 1;
    if w == m {
        let score = score_contiguous_bonuses(&scratch.bonus_u, sidx, m);
        if let Some(pos_vec) = out_positions {
            for k in sidx..sidx + m {
                pos_vec.push(scratch.text_byte_offsets[k]);
            }
        }
        return Some(TermMatch {
            score,
            begin: scratch.text_byte_offsets[sidx].min(u32::MAX as usize) as u32,
            end: scratch.text_byte_offsets[eidx + 1].min(u32::MAX as usize) as u32,
        });
    }

    scratch.l_idx.resize(m, 0);
    scratch.l_idx[m - 1] = eidx;
    let mut rpos = eidx;
    for i in (0..m - 1).rev() {
        let f_i = scratch.f_idx[i];
        let mut found = f_i;
        for j in (f_i..rpos).rev() {
            if scratch.norm_chars[j] == pat[i] {
                found = j;
                break;
            }
        }
        scratch.l_idx[i] = found;
        rpos = found;
    }

    let use_i16 = m <= I16_SAFE_PATTERN_LEN;
    let can_matrix_trace =
        out_positions.is_some() && m.saturating_mul(w) <= MAX_TRACE_MATRIX_CELLS;

    if let Some(pos_vec) = out_positions.as_deref_mut() {
        if can_matrix_trace {
            return Some(if use_i16 {
                dp_unicode_matrix_i16(pat, sidx, w, forward, scratch, Some(pos_vec))
            } else {
                dp_unicode_matrix_i32(pat, sidx, w, forward, scratch, Some(pos_vec))
            });
        }
        let tm = dp_unicode_rolling_i32(pat, sidx, w, forward, scratch);
        for &char_idx in &scratch.f_idx[..m] {
            pos_vec.push(scratch.text_byte_offsets[char_idx]);
        }
        return Some(tm);
    }

    if use_i16 {
        Some(dp_unicode_rolling_i16(pat, sidx, w, forward, scratch))
    } else {
        Some(dp_unicode_rolling_i32(pat, sidx, w, forward, scratch))
    }
}

fn dp_unicode_rolling_i16(
    pat: &[char],
    sidx: usize,
    w: usize,
    forward: bool,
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
    let byte_offsets = &scratch.text_byte_offsets;
    if let Some(tm) = run_rolling_dp::<i16, i16>(
        m,
        sidx,
        w,
        forward,
        &scratch.bonus_u[sidx..sidx + w],
        &scratch.f_idx[..m],
        &scratch.l_idx[..m],
        &mut scratch.h_row[..w],
        &mut scratch.c_row[..w],
        b_row,
        |i, j| norm[j] == pat[i],
        |char_idx| byte_offsets[char_idx],
    ) {
        tm
    } else {
        dp_unicode_matrix_i16(pat, sidx, w, forward, scratch, None)
    }
}

fn dp_unicode_rolling_i32(
    pat: &[char],
    sidx: usize,
    w: usize,
    forward: bool,
    scratch: &mut MatcherScratch,
) -> TermMatch {
    let m = pat.len();
    let mut h_row = vec![0i32; w];
    let mut c_row = vec![0usize; w];
    let mut b_row = vec![0usize; w];

    let norm = &scratch.norm_chars;
    let byte_offsets = &scratch.text_byte_offsets;
    if let Some(tm) = run_rolling_dp::<i32, usize>(
        m,
        sidx,
        w,
        forward,
        &scratch.bonus_u[sidx..sidx + w],
        &scratch.f_idx[..m],
        &scratch.l_idx[..m],
        &mut h_row,
        &mut c_row,
        &mut b_row,
        |i, j| norm[j] == pat[i],
        |char_idx| byte_offsets[char_idx],
    ) {
        tm
    } else {
        dp_unicode_matrix_i32(pat, sidx, w, forward, scratch, None)
    }
}

fn dp_unicode_matrix_i16(
    pat: &[char],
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
    let norm = &scratch.norm_chars;
    let byte_offsets = &scratch.text_byte_offsets;
    run_matrix_dp::<i16, i16>(
        m,
        sidx,
        w,
        forward,
        &scratch.bonus_u[sidx..sidx + w],
        &scratch.f_idx[..m],
        &scratch.l_idx[..m],
        &mut scratch.h_matrix[..total],
        &mut scratch.c_matrix[..total],
        out_positions,
        |i, j| norm[j] == pat[i],
        |char_idx| byte_offsets[char_idx],
    )
}

fn dp_unicode_matrix_i32(
    pat: &[char],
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
    let norm = &scratch.norm_chars;
    let byte_offsets = &scratch.text_byte_offsets;
    run_matrix_dp::<i32, u32>(
        m,
        sidx,
        w,
        forward,
        &scratch.bonus_u[sidx..sidx + w],
        &scratch.f_idx[..m],
        &scratch.l_idx[..m],
        &mut h_mat,
        &mut c_mat,
        out_positions,
        |i, j| norm[j] == pat[i],
        |char_idx| byte_offsets[char_idx],
    )
}

fn exact_match_unicode(
    pat: &[char],
    scheme: ScoreScheme,
    scratch: &MatcherScratch,
    out_positions: Option<&mut Vec<usize>>,
) -> Option<TermMatch> {
    let m = pat.len();
    let norm = &scratch.norm_chars;
    let n = norm.len();
    if m > n {
        return None;
    }
    let max_b = max_possible_bonus(scheme) as i32;
    let max_theoretical_score = (m as i32)
        .saturating_mul((SCORE_MATCH as i32) + max_b)
        .saturating_add(max_b);

    let mut best_score = i32::MIN;
    let mut best_idx = 0usize;
    for idx in (0..=n - m).rev() {
        if norm[idx..idx + m] == *pat {
            let score = score_contiguous_bonuses(&scratch.bonus_u, idx, m);
            if score > best_score {
                best_score = score;
                best_idx = idx;
                if score == max_theoretical_score {
                    break;
                }
            }
        }
    }
    if best_score == i32::MIN {
        return None;
    }
    if let Some(pos_vec) = out_positions {
        for k in best_idx..best_idx + m {
            pos_vec.push(scratch.text_byte_offsets[k]);
        }
    }
    Some(TermMatch {
        score: best_score,
        begin: scratch.text_byte_offsets[best_idx].min(u32::MAX as usize) as u32,
        end: scratch.text_byte_offsets[best_idx + m].min(u32::MAX as usize) as u32,
    })
}

fn prefix_match_unicode(
    pat: &[char],
    scratch: &MatcherScratch,
    out_positions: Option<&mut Vec<usize>>,
) -> Option<TermMatch> {
    let m = pat.len();
    let norm = &scratch.norm_chars;
    let start = if pat[0].is_whitespace() {
        0
    } else {
        let mut i = 0;
        while i < scratch.text_chars.len() && scratch.text_chars[i].is_whitespace() {
            i += 1;
        }
        i
    };
    if norm.len() - start < m || norm[start..start + m] != *pat {
        return None;
    }
    let score = score_contiguous_bonuses(&scratch.bonus_u, start, m);
    if let Some(pos_vec) = out_positions {
        for k in start..start + m {
            pos_vec.push(scratch.text_byte_offsets[k]);
        }
    }
    Some(TermMatch {
        score,
        begin: scratch.text_byte_offsets[start].min(u32::MAX as usize) as u32,
        end: scratch.text_byte_offsets[start + m].min(u32::MAX as usize) as u32,
    })
}

fn suffix_match_unicode(
    pat: &[char],
    scratch: &MatcherScratch,
    out_positions: Option<&mut Vec<usize>>,
) -> Option<TermMatch> {
    let m = pat.len();
    let norm = &scratch.norm_chars;
    let end = if pat[m - 1].is_whitespace() {
        norm.len()
    } else {
        let mut e = scratch.text_chars.len();
        while e > 0 && scratch.text_chars[e - 1].is_whitespace() {
            e -= 1;
        }
        e
    };
    if end < m {
        return None;
    }
    let start = end - m;
    if norm[start..end] != *pat {
        return None;
    }
    let score = score_contiguous_bonuses(&scratch.bonus_u, start, m);
    if let Some(pos_vec) = out_positions {
        for k in start..end {
            pos_vec.push(scratch.text_byte_offsets[k]);
        }
    }
    Some(TermMatch {
        score,
        begin: scratch.text_byte_offsets[start].min(u32::MAX as usize) as u32,
        end: scratch.text_byte_offsets[end].min(u32::MAX as usize) as u32,
    })
}

fn equal_match_unicode(
    pat: &[char],
    scratch: &MatcherScratch,
    out_positions: Option<&mut Vec<usize>>,
) -> Option<TermMatch> {
    let m = pat.len();
    let norm = &scratch.norm_chars;
    let start = if pat[0].is_whitespace() {
        0
    } else {
        let mut i = 0;
        while i < scratch.text_chars.len() && scratch.text_chars[i].is_whitespace() {
            i += 1;
        }
        i
    };
    let end = if pat[m - 1].is_whitespace() {
        norm.len()
    } else {
        let mut e = scratch.text_chars.len();
        while e > 0 && scratch.text_chars[e - 1].is_whitespace() {
            e -= 1;
        }
        e
    };
    if end < start || end - start != m || norm[start..end] != *pat {
        return None;
    }
    let score = score_contiguous_bonuses(&scratch.bonus_u, start, m);
    if let Some(pos_vec) = out_positions {
        for k in start..end {
            pos_vec.push(scratch.text_byte_offsets[k]);
        }
    }
    Some(TermMatch {
        score,
        begin: scratch.text_byte_offsets[start].min(u32::MAX as usize) as u32,
        end: scratch.text_byte_offsets[end].min(u32::MAX as usize) as u32,
    })
}
