//! ASCII existence prefilters and non-fuzzy matchers (Exact, ExactBoundary, Prefix, Suffix, Equal).

use crate::domain::{ScoreScheme, Term, TermKind, TermMatch};
use crate::matcher::query::{byte_rarity_weight, is_ultra_rare_byte};
use crate::matcher::simd;
use crate::text::is_fzf_ascii_whitespace;

use super::scoring::{
    ascii_class_table, bonus_boundary_white, bonus_lut, initial_class, score_contiguous_ascii,
    score_equal_match, score_exact_boundary, BONUS_BOUNDARY,
};

#[inline]
fn trim_ascii_start_idx(bytes: &[u8]) -> usize {
    let mut i = 0;
    while i < bytes.len() && is_fzf_ascii_whitespace(bytes[i]) {
        i += 1;
    }
    i
}

#[inline]
fn trim_ascii_end_idx(bytes: &[u8]) -> usize {
    let mut end = bytes.len();
    while end > 0 && is_fzf_ascii_whitespace(bytes[end - 1]) {
        end -= 1;
    }
    end
}

/// Checks whether ASCII slice `text[start..end]` sits on non-word boundaries (`fzf` `'word'`).
#[inline(always)]
pub(super) fn has_ascii_word_boundaries(text: &[u8], start: usize, end: usize) -> bool {
    let left_ok = start == 0 || !text[start - 1].is_ascii_alphanumeric();
    let right_ok = end == text.len() || !text[end].is_ascii_alphanumeric();
    left_ok && right_ok
}

/// Boolean ASCII existence check: returns `true` iff `term` matches ASCII `text`,
/// without running DP or computing bonuses.
///
/// Used for negated terms (`!foo`, `!'foo`, `!'foo'`) and multi-clause existence prefiltering.
#[inline]
pub(super) fn term_exists_ascii(term: &Term, text: &[u8]) -> bool {
    let cs = term.case_sensitive;
    let pat = if cs {
        &term.raw_pattern
    } else {
        &term.lower_pattern
    };
    let m = pat.len();
    let n = text.len();
    if m == 0 {
        return true;
    }
    if m > n {
        return false;
    }
    match term.kind {
        TermKind::Fuzzy => {
            if m == 1 {
                return if cs {
                    simd::find_byte(text, pat[0]).is_some()
                } else {
                    simd::find_byte_ci(text, pat[0]).is_some()
                };
            }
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
                    return false;
                }
            }
            let mut pos = match if cs {
                simd::find_byte(text, pat[0])
            } else {
                simd::find_byte_ci(text, pat[0])
            } {
                Some(p) => p + 1,
                None => return false,
            };
            for &pb in &pat[1..] {
                if pos >= n {
                    return false;
                }
                let off = if cs {
                    simd::find_byte(&text[pos..], pb)
                } else {
                    simd::find_byte_ci(&text[pos..], pb)
                };
                match off {
                    Some(o) => pos += o + 1,
                    None => return false,
                }
            }
            true
        }
        TermKind::Exact => simd::find_subslice(text, pat, cs).is_some(),
        TermKind::ExactBoundary => {
            let mut pos = 0usize;
            while pos + m <= n {
                let Some(off) = simd::find_subslice(&text[pos..], pat, cs) else {
                    return false;
                };
                let idx = pos + off;
                if has_ascii_word_boundaries(text, idx, idx + m) {
                    return true;
                }
                pos = idx + 1;
            }
            false
        }
        TermKind::Prefix => {
            let start = if is_fzf_ascii_whitespace(pat[0]) {
                0
            } else {
                trim_ascii_start_idx(text)
            };
            n - start >= m && simd::eq_bytes(&text[start..start + m], pat, cs)
        }
        TermKind::Suffix => {
            let end = if is_fzf_ascii_whitespace(pat[m - 1]) {
                n
            } else {
                trim_ascii_end_idx(text)
            };
            end >= m && simd::eq_bytes(&text[end - m..end], pat, cs)
        }
        TermKind::Equal => {
            let start = if is_fzf_ascii_whitespace(pat[0]) {
                0
            } else {
                trim_ascii_start_idx(text)
            };
            let end = if is_fzf_ascii_whitespace(pat[m - 1]) {
                n
            } else {
                trim_ascii_end_idx(text)
            };
            end >= start && (end - start) == m && simd::eq_bytes(&text[start..end], pat, cs)
        }
    }
}

/// Exact ASCII substring match matching `fzf 0.70.0` `ExactMatchNaive`:
/// selects the occurrence with highest first-character bonus (stopping early at
/// `bonus >= BONUS_BOUNDARY`, preferring leftmost when `forward` and rightmost when `!forward`),
/// then scores the winning span with `score_contiguous_ascii`.
pub(super) fn exact_match_ascii(
    term: &Term,
    text: &[u8],
    scheme: ScoreScheme,
    forward: bool,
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
        return Some(TermMatch::ZERO);
    }
    if m > n {
        return None;
    }

    let cls_tbl = ascii_class_table(scheme);
    let b_lut = bonus_lut(scheme);
    let init_cls = initial_class(scheme);

    let mut best_bonus: i16 = -1;
    let mut best_idx = 0usize;

    if forward {
        let mut pos = 0usize;
        while pos + m <= n {
            let Some(off) = simd::find_subslice(&text[pos..], pat, cs) else {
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
        let mut search_end = n;
        while search_end >= m {
            let Some(idx) = simd::rfind_subslice(&text[..search_end], pat, cs) else {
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
                if bonus >= BONUS_BOUNDARY {
                    break;
                }
            }
            if idx == 0 {
                break;
            }
            search_end = idx + m - 1;
        }
    }

    if best_bonus < 0 {
        return None;
    }

    let score = score_contiguous_ascii(text, best_idx, m, scheme);
    if let Some(pos_vec) = out_positions {
        pos_vec.extend(best_idx..best_idx + m);
    }
    Some(TermMatch::single(
        score,
        best_idx.min(u32::MAX as usize) as u32,
        (best_idx + m).min(u32::MAX as usize) as u32,
    ))
}

/// Exact ASCII word-boundary match (`'word'`) matching `fzf 0.70.0`:
/// picks the first boundary-delimited occurrence in scan direction `forward` and scores it
/// via `score_exact_boundary`.
pub(super) fn exact_boundary_match_ascii(
    term: &Term,
    text: &[u8],
    scheme: ScoreScheme,
    forward: bool,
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
        return Some(TermMatch::ZERO);
    }
    if m > n {
        return None;
    }

    let found = if forward {
        let mut pos = 0usize;
        let mut hit = None;
        while pos + m <= n {
            let Some(off) = simd::find_subslice(&text[pos..], pat, cs) else {
                break;
            };
            let idx = pos + off;
            if has_ascii_word_boundaries(text, idx, idx + m) {
                hit = Some(idx);
                break;
            }
            pos = idx + 1;
        }
        hit
    } else {
        let mut search_end = n;
        let mut hit = None;
        while search_end >= m {
            let Some(idx) = simd::rfind_subslice(&text[..search_end], pat, cs) else {
                break;
            };
            if has_ascii_word_boundaries(text, idx, idx + m) {
                hit = Some(idx);
                break;
            }
            if idx == 0 {
                break;
            }
            search_end = idx + m - 1;
        }
        hit
    }?;

    let prev_is_us = found > 0 && text[found - 1] == b'_';
    let next_is_us = found + m < n && text[found + m] == b'_';
    let first_bonus = if found == 0 {
        bonus_boundary_white(scheme)
    } else {
        let cls_tbl = ascii_class_table(scheme);
        let b_lut = bonus_lut(scheme);
        let prev_cls = cls_tbl[text[found - 1] as usize];
        let curr_cls = cls_tbl[text[found] as usize];
        b_lut[((prev_cls as usize) << 3) | (curr_cls as usize)]
    };
    let score = score_exact_boundary(m, first_bonus, prev_is_us, next_is_us, scheme);

    if let Some(pos_vec) = out_positions {
        pos_vec.extend(found..found + m);
    }
    Some(TermMatch::single(
        score,
        found.min(u32::MAX as usize) as u32,
        (found + m).min(u32::MAX as usize) as u32,
    ))
}

pub(super) fn prefix_match_ascii(
    term: &Term,
    text: &[u8],
    scheme: ScoreScheme,
    out_positions: Option<&mut Vec<usize>>,
) -> Option<TermMatch> {
    let cs = term.case_sensitive;
    let pat = if cs {
        &term.raw_pattern
    } else {
        &term.lower_pattern
    };
    let m = pat.len();
    if m == 0 {
        return Some(TermMatch::ZERO);
    }
    let start = if is_fzf_ascii_whitespace(pat[0]) {
        0
    } else {
        trim_ascii_start_idx(text)
    };
    if text.len() - start < m {
        return None;
    }
    if !simd::eq_bytes(&text[start..start + m], pat, cs) {
        return None;
    }
    let score = score_contiguous_ascii(text, start, m, scheme);
    if let Some(pos_vec) = out_positions {
        pos_vec.extend(start..start + m);
    }
    Some(TermMatch::single(
        score,
        start.min(u32::MAX as usize) as u32,
        (start + m).min(u32::MAX as usize) as u32,
    ))
}

pub(super) fn suffix_match_ascii(
    term: &Term,
    text: &[u8],
    scheme: ScoreScheme,
    out_positions: Option<&mut Vec<usize>>,
) -> Option<TermMatch> {
    let cs = term.case_sensitive;
    let pat = if cs {
        &term.raw_pattern
    } else {
        &term.lower_pattern
    };
    let m = pat.len();
    if m == 0 {
        return Some(TermMatch::ZERO);
    }
    let end = if is_fzf_ascii_whitespace(pat[m - 1]) {
        text.len()
    } else {
        trim_ascii_end_idx(text)
    };
    if end < m {
        return None;
    }
    let start = end - m;
    if !simd::eq_bytes(&text[start..end], pat, cs) {
        return None;
    }
    let score = score_contiguous_ascii(text, start, m, scheme);
    if let Some(pos_vec) = out_positions {
        pos_vec.extend(start..end);
    }
    Some(TermMatch::single(
        score,
        start.min(u32::MAX as usize) as u32,
        end.min(u32::MAX as usize) as u32,
    ))
}

pub(super) fn equal_match_ascii(
    term: &Term,
    text: &[u8],
    scheme: ScoreScheme,
    out_positions: Option<&mut Vec<usize>>,
) -> Option<TermMatch> {
    let cs = term.case_sensitive;
    let pat = if cs {
        &term.raw_pattern
    } else {
        &term.lower_pattern
    };
    let m = pat.len();
    if m == 0 {
        return Some(TermMatch::ZERO);
    }
    let start = if is_fzf_ascii_whitespace(pat[0]) {
        0
    } else {
        trim_ascii_start_idx(text)
    };
    let end = if is_fzf_ascii_whitespace(pat[m - 1]) {
        text.len()
    } else {
        trim_ascii_end_idx(text)
    };
    if end < start || end - start != m {
        return None;
    }
    if !simd::eq_bytes(&text[start..end], pat, cs) {
        return None;
    }
    let score = score_equal_match(m, scheme);
    if let Some(pos_vec) = out_positions {
        pos_vec.extend(start..end);
    }
    Some(TermMatch::single(
        score,
        start.min(u32::MAX as usize) as u32,
        end.min(u32::MAX as usize) as u32,
    ))
}
