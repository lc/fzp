//! ASCII existence prefilters and non-fuzzy matchers (Exact, Prefix, Suffix, Equal).

use crate::domain::{ScoreScheme, Term, TermKind, TermMatch};
use crate::matcher::query::{byte_rarity_weight, is_ultra_rare_byte};
use crate::matcher::simd;

use super::scoring::{max_possible_bonus, score_contiguous_ascii, SCORE_MATCH};

#[inline]
fn trim_ascii_start_idx(bytes: &[u8]) -> usize {
    let mut i = 0;
    while i < bytes.len() && bytes[i].is_ascii_whitespace() {
        i += 1;
    }
    i
}

#[inline]
fn trim_ascii_end_idx(bytes: &[u8]) -> usize {
    let mut end = bytes.len();
    while end > 0 && bytes[end - 1].is_ascii_whitespace() {
        end -= 1;
    }
    end
}

/// Boolean ASCII existence check: returns `true` iff `term` matches ASCII `text`,
/// without running DP or computing bonuses.
///
/// Used for negated terms (`!foo`, `!'foo`) and multi-clause Phase-1 prefiltering.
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
        return if term.kind == TermKind::Equal {
            text.iter().all(|b| b.is_ascii_whitespace())
        } else {
            true
        };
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
        TermKind::Prefix => {
            let start = if pat[0].is_ascii_whitespace() {
                0
            } else {
                trim_ascii_start_idx(text)
            };
            n - start >= m && simd::eq_bytes(&text[start..start + m], pat, cs)
        }
        TermKind::Suffix => {
            let end = if pat[m - 1].is_ascii_whitespace() {
                n
            } else {
                trim_ascii_end_idx(text)
            };
            end >= m && simd::eq_bytes(&text[end - m..end], pat, cs)
        }
        TermKind::Equal => {
            let start = if pat[0].is_ascii_whitespace() {
                0
            } else {
                trim_ascii_start_idx(text)
            };
            let end = if pat[m - 1].is_ascii_whitespace() {
                n
            } else {
                trim_ascii_end_idx(text)
            };
            end >= start && (end - start) == m && simd::eq_bytes(&text[start..end], pat, cs)
        }
    }
}

/// Exact ASCII substring match: chooses the highest-scoring occurrence, rightmost on ties.
/// Scans right-to-left and stops early on reaching the theoretical maximum score.
pub(super) fn exact_match_ascii(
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
        return Some(TermMatch {
            score: 0,
            begin: 0,
            end: 0,
        });
    }
    if m > text.len() {
        return None;
    }

    let max_b = max_possible_bonus(scheme) as i32;
    let max_theoretical_score = (m as i32)
        .saturating_mul((SCORE_MATCH as i32) + max_b)
        .saturating_add(max_b);

    let mut search_end = text.len();
    let mut best_score = i32::MIN;
    let mut best_idx = 0usize;

    while search_end >= m {
        let Some(idx) = simd::rfind_subslice(&text[..search_end], pat, cs) else {
            break;
        };
        let score = score_contiguous_ascii(text, idx, m, scheme);
        if score > best_score {
            best_score = score;
            best_idx = idx;
            if score == max_theoretical_score {
                break;
            }
        }
        // Step left by 1 byte from `idx + m - 1` so the next candidate starts at most at `idx - 1`.
        if idx == 0 {
            break;
        }
        search_end = idx + m - 1;
    }

    if best_score == i32::MIN {
        return None;
    }

    if let Some(pos_vec) = out_positions {
        pos_vec.extend(best_idx..best_idx + m);
    }
    Some(TermMatch {
        score: best_score,
        begin: best_idx.min(u32::MAX as usize) as u32,
        end: (best_idx + m).min(u32::MAX as usize) as u32,
    })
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
        return Some(TermMatch {
            score: 0,
            begin: 0,
            end: 0,
        });
    }
    let start = if pat[0].is_ascii_whitespace() {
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
    Some(TermMatch {
        score,
        begin: start.min(u32::MAX as usize) as u32,
        end: (start + m).min(u32::MAX as usize) as u32,
    })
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
        return Some(TermMatch {
            score: 0,
            begin: 0,
            end: 0,
        });
    }
    let end = if pat[m - 1].is_ascii_whitespace() {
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
    Some(TermMatch {
        score,
        begin: start.min(u32::MAX as usize) as u32,
        end: end.min(u32::MAX as usize) as u32,
    })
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
        return if text.iter().all(|b| b.is_ascii_whitespace()) {
            Some(TermMatch {
                score: 0,
                begin: 0,
                end: 0,
            })
        } else {
            None
        };
    }
    let start = if pat[0].is_ascii_whitespace() {
        0
    } else {
        trim_ascii_start_idx(text)
    };
    let end = if pat[m - 1].is_ascii_whitespace() {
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
    let score = score_contiguous_ascii(text, start, m, scheme);
    if let Some(pos_vec) = out_positions {
        pos_vec.extend(start..end);
    }
    Some(TermMatch {
        score,
        begin: start.min(u32::MAX as usize) as u32,
        end: end.min(u32::MAX as usize) as u32,
    })
}
