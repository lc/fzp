//! `fzf` V2 scoring constants, character-class and bonus lookup tables,
//! and contiguous scoring helpers.

#[cfg(all(target_arch = "aarch64", target_endian = "little"))]
use core::arch::aarch64::*;

use crate::domain::ScoreScheme;
use crate::matcher::simd;
use crate::matcher::unicode::{char_class_ascii, CharClass};

pub const SCORE_MATCH: i16 = 16;
pub const SCORE_GAP_START: i16 = -3;
pub const SCORE_GAP_EXTENSION: i16 = -1;
pub const BONUS_BOUNDARY: i16 = SCORE_MATCH / 2; // 8
pub const BONUS_NON_WORD: i16 = SCORE_MATCH / 2; // 8
pub const BONUS_CAMEL_123: i16 = BONUS_BOUNDARY + SCORE_GAP_EXTENSION; // 7
pub const BONUS_CONSECUTIVE: i16 = -(SCORE_GAP_START + SCORE_GAP_EXTENSION); // 4
pub const BONUS_FIRST_CHAR_MULTIPLIER: i16 = 2;

const BONUS_BOUNDARY_WHITE_DEFAULT: i16 = BONUS_BOUNDARY + 2; // 10
const BONUS_BOUNDARY_DELIM_DEFAULT: i16 = BONUS_BOUNDARY + 1; // 9

/// Maximum pattern length for which `i16` DP scores cannot overflow:
/// `1024 * (16 + 10) + 10 = 26,634 < i16::MAX (32,767)`.
pub(super) const I16_SAFE_PATTERN_LEN: usize = 1024;

/// Upper bound on DP matrix cells (`m * w`) for full matrix traceback to bound memory use.
pub(super) const MAX_TRACE_MATRIX_CELLS: usize = 8_000_000;

const fn build_ascii_class_table(scheme: ScoreScheme) -> [u8; 128] {
    let mut table = [0u8; 128];
    let mut i = 0;
    while i < 128 {
        table[i] = char_class_ascii(i as u8, scheme) as u8;
        i += 1;
    }
    table
}

const fn compute_bonus_for_pair(
    prev: u8,
    curr: u8,
    bonus_white: i16,
    bonus_delim: i16,
) -> i16 {
    if curr > CharClass::NonWord as u8 {
        if prev == CharClass::White as u8 {
            return bonus_white;
        } else if prev == CharClass::Delimiter as u8 {
            return bonus_delim;
        } else if prev == CharClass::NonWord as u8 {
            return BONUS_BOUNDARY;
        }
    }

    if (prev == CharClass::Lower as u8 && curr == CharClass::Upper as u8)
        || (prev != CharClass::Number as u8 && curr == CharClass::Number as u8)
    {
        return BONUS_CAMEL_123;
    }

    if curr == CharClass::NonWord as u8 || curr == CharClass::Delimiter as u8 {
        return BONUS_NON_WORD;
    }
    if curr == CharClass::White as u8 {
        return bonus_white;
    }
    0
}

const fn build_bonus_lut(bonus_white: i16, bonus_delim: i16) -> [i16; 64] {
    let mut lut = [0i16; 64];
    let mut prev = 0u8;
    while prev < 8 {
        let mut curr = 0u8;
        while curr < 8 {
            lut[((prev as usize) << 3) | (curr as usize)] =
                compute_bonus_for_pair(prev, curr, bonus_white, bonus_delim);
            curr += 1;
        }
        prev += 1;
    }
    lut
}

#[cfg(all(target_arch = "aarch64", target_endian = "little"))]
const fn build_bonus_lut_u8(bonus_white: i16, bonus_delim: i16) -> [u8; 64] {
    let mut lut = [0u8; 64];
    let mut prev = 0u8;
    while prev < 8 {
        let mut curr = 0u8;
        while curr < 8 {
            lut[((prev as usize) << 3) | (curr as usize)] =
                compute_bonus_for_pair(prev, curr, bonus_white, bonus_delim) as u8;
            curr += 1;
        }
        prev += 1;
    }
    lut
}

const ASCII_CLASS_DEFAULT: [u8; 128] = build_ascii_class_table(ScoreScheme::Default);
const ASCII_CLASS_PATH: [u8; 128] = build_ascii_class_table(ScoreScheme::Path);
const ASCII_CLASS_HISTORY: [u8; 128] = build_ascii_class_table(ScoreScheme::History);

const BONUS_LUT_DEFAULT: [i16; 64] =
    build_bonus_lut(BONUS_BOUNDARY_WHITE_DEFAULT, BONUS_BOUNDARY_DELIM_DEFAULT);
const BONUS_LUT_PATH: [i16; 64] = build_bonus_lut(BONUS_BOUNDARY, BONUS_BOUNDARY_DELIM_DEFAULT);
const BONUS_LUT_HISTORY: [i16; 64] = build_bonus_lut(BONUS_BOUNDARY, BONUS_BOUNDARY);

#[cfg(all(target_arch = "aarch64", target_endian = "little"))]
const BONUS_LUT_DEFAULT_U8: [u8; 64] =
    build_bonus_lut_u8(BONUS_BOUNDARY_WHITE_DEFAULT, BONUS_BOUNDARY_DELIM_DEFAULT);
#[cfg(all(target_arch = "aarch64", target_endian = "little"))]
const BONUS_LUT_PATH_U8: [u8; 64] =
    build_bonus_lut_u8(BONUS_BOUNDARY, BONUS_BOUNDARY_DELIM_DEFAULT);
#[cfg(all(target_arch = "aarch64", target_endian = "little"))]
const BONUS_LUT_HISTORY_U8: [u8; 64] = build_bonus_lut_u8(BONUS_BOUNDARY, BONUS_BOUNDARY);

#[inline(always)]
pub(super) fn ascii_class_table(scheme: ScoreScheme) -> &'static [u8; 128] {
    match scheme {
        ScoreScheme::Default => &ASCII_CLASS_DEFAULT,
        ScoreScheme::Path => &ASCII_CLASS_PATH,
        ScoreScheme::History => &ASCII_CLASS_HISTORY,
    }
}

#[inline(always)]
pub(super) fn bonus_lut(scheme: ScoreScheme) -> &'static [i16; 64] {
    match scheme {
        ScoreScheme::Default => &BONUS_LUT_DEFAULT,
        ScoreScheme::Path => &BONUS_LUT_PATH,
        ScoreScheme::History => &BONUS_LUT_HISTORY,
    }
}

#[cfg(all(target_arch = "aarch64", target_endian = "little"))]
#[inline(always)]
pub(super) fn bonus_lut_u8(scheme: ScoreScheme) -> &'static [u8; 64] {
    match scheme {
        ScoreScheme::Default => &BONUS_LUT_DEFAULT_U8,
        ScoreScheme::Path => &BONUS_LUT_PATH_U8,
        ScoreScheme::History => &BONUS_LUT_HISTORY_U8,
    }
}

#[inline(always)]
pub(super) const fn initial_class(scheme: ScoreScheme) -> u8 {
    match scheme {
        ScoreScheme::Default | ScoreScheme::History => CharClass::White as u8,
        ScoreScheme::Path => CharClass::Delimiter as u8,
    }
}

#[inline(always)]
pub(super) const fn bonus_boundary_white(scheme: ScoreScheme) -> i16 {
    match scheme {
        ScoreScheme::Default => BONUS_BOUNDARY_WHITE_DEFAULT, // 10
        ScoreScheme::Path | ScoreScheme::History => BONUS_BOUNDARY, // 8
    }
}

#[inline(always)]
pub(super) const fn max_possible_bonus(scheme: ScoreScheme) -> i16 {
    match scheme {
        ScoreScheme::Default => BONUS_BOUNDARY_WHITE_DEFAULT, // 10
        ScoreScheme::Path => BONUS_BOUNDARY_DELIM_DEFAULT,      // 9
        ScoreScheme::History => BONUS_BOUNDARY,                 // 8
    }
}

/// Exact `fzf 0.70.0` `EqualMatch` score for a pattern of `char_len` characters.
/// Independent of character classes so equal-length exact-line matches tie fairly.
#[inline(always)]
pub(super) fn score_equal_match(char_len: usize, scheme: ScoreScheme) -> i32 {
    if char_len == 0 {
        return 0;
    }
    let bw = bonus_boundary_white(scheme) as i32;
    (SCORE_MATCH as i32 + bw)
        .saturating_mul(char_len as i32)
        .saturating_add(bw.saturating_mul((BONUS_FIRST_CHAR_MULTIPLIER - 1) as i32))
}

/// Exact `fzf 0.70.0` `ExactMatchBoundary` score for a boundary-delimited match of `char_len`
/// characters, with `fzf`'s underscore boundary penalty (`-1`/`-2`/`-3` relative to `BONUS_BOUNDARY`).
#[inline(always)]
pub(super) fn score_exact_boundary(
    char_len: usize,
    first_bonus: i16,
    prev_is_underscore: bool,
    next_is_underscore: bool,
    scheme: ScoreScheme,
) -> i32 {
    if char_len == 0 {
        return 0;
    }
    let base = score_equal_match(char_len, scheme);
    let extra: i16 = match (prev_is_underscore, next_is_underscore) {
        (true, true) => BONUS_BOUNDARY - 3,
        (true, false) => BONUS_BOUNDARY - 2,
        (false, true) => BONUS_BOUNDARY - 1,
        (false, false) => first_bonus,
    };
    base.saturating_add(extra as i32)
}

#[inline(always)]
pub(super) fn matches_ascii(text_byte: u8, pat_byte: u8, case_sensitive: bool) -> bool {
    if case_sensitive {
        text_byte == pat_byte
    } else if pat_byte.is_ascii_lowercase() {
        (text_byte | 0x20) == pat_byte
    } else {
        text_byte == pat_byte
    }
}

/// Computes ASCII bonus values across `text[sidx..sidx + w]` into `out[..w]`.
///
/// Uses 16-byte AArch64 NEON `vqtbl4q_u8` lookups when `w >= 16`, with a scalar path
/// for short windows and other architectures.
#[inline]
pub(super) fn compute_bonus_ascii_into(
    text: &[u8],
    sidx: usize,
    w: usize,
    scheme: ScoreScheme,
    out: &mut [i16],
) {
    let win = &text[sidx..sidx + w];
    let dst_slice = &mut out[..w];

    let cls_tbl = ascii_class_table(scheme);
    let init_c = if sidx == 0 {
        initial_class(scheme)
    } else {
        cls_tbl[text[sidx - 1] as usize]
    };

    #[cfg(all(target_arch = "aarch64", target_endian = "little"))]
    if w >= 16 {
        let blut_u8 = bonus_lut_u8(scheme);
        // SAFETY: `cls_tbl` has 128 bytes, `blut_u8` has 64 bytes, `win` has length `w`, and
        // `dst_slice` is a uniquely borrowed `&mut [i16]` of length `w` (2-byte aligned).
        // Every `col + 16 <= w` stays within `win` and `dst_slice`, and every ASCII byte is `< 128`.
        unsafe {
            let t_cls_lo = uint8x16x4_t(
                vld1q_u8(cls_tbl.as_ptr()),
                vld1q_u8(cls_tbl.as_ptr().add(16)),
                vld1q_u8(cls_tbl.as_ptr().add(32)),
                vld1q_u8(cls_tbl.as_ptr().add(48)),
            );
            let t_cls_hi = uint8x16x4_t(
                vld1q_u8(cls_tbl.as_ptr().add(64)),
                vld1q_u8(cls_tbl.as_ptr().add(80)),
                vld1q_u8(cls_tbl.as_ptr().add(96)),
                vld1q_u8(cls_tbl.as_ptr().add(112)),
            );
            let t_bonus = uint8x16x4_t(
                vld1q_u8(blut_u8.as_ptr()),
                vld1q_u8(blut_u8.as_ptr().add(16)),
                vld1q_u8(blut_u8.as_ptr().add(32)),
                vld1q_u8(blut_u8.as_ptr().add(48)),
            );
            let v64 = vdupq_n_u8(64);
            let mut prev_cls_vec = vdupq_n_u8(init_c);
            let src = win.as_ptr();
            let dst = dst_slice.as_mut_ptr();
            let mut col = 0usize;

            while col + 16 <= w {
                let ch = vld1q_u8(src.add(col));
                let cl_lo = vqtbl4q_u8(t_cls_lo, ch);
                let cl_hi = vqtbl4q_u8(t_cls_hi, vsubq_u8(ch, v64));
                let curr_cls = vorrq_u8(cl_lo, cl_hi);
                let prev_cls = vextq_u8::<15>(prev_cls_vec, curr_cls);
                let idx = vorrq_u8(vshlq_n_u8::<3>(prev_cls), curr_cls);
                let b = vqtbl4q_u8(t_bonus, idx);
                let b_lo = vreinterpretq_s16_u16(vmovl_u8(vget_low_u8(b)));
                let b_hi = vreinterpretq_s16_u16(vmovl_u8(vget_high_u8(b)));
                vst1q_s16(dst.add(col), b_lo);
                vst1q_s16(dst.add(col + 8), b_hi);
                prev_cls_vec = curr_cls;
                col += 16;
            }

            let mut pc = vgetq_lane_u8::<15>(prev_cls_vec);
            while col < w {
                let cc = cls_tbl[*src.add(col) as usize];
                *dst.add(col) = blut_u8[((pc as usize) << 3) | (cc as usize)] as i16;
                pc = cc;
                col += 1;
            }
            return;
        }
    }

    let b_lut = bonus_lut(scheme);
    let mut prev_cls = init_c;
    for col in 0..w {
        let curr_cls = cls_tbl[win[col] as usize];
        dst_slice[col] = b_lut[((prev_cls as usize) << 3) | (curr_cls as usize)];
        prev_cls = curr_cls;
    }
}

/// Scores a contiguous ASCII match span `text[start..start + len]`.
#[inline]
pub(super) fn score_contiguous_ascii(
    text: &[u8],
    start: usize,
    len: usize,
    scheme: ScoreScheme,
) -> i32 {
    if len == 0 {
        return 0;
    }
    let cls_tbl = ascii_class_table(scheme);
    let b_lut = bonus_lut(scheme);
    let mut prev_cls = if start == 0 {
        initial_class(scheme)
    } else {
        cls_tbl[text[start - 1] as usize]
    };

    let c0 = cls_tbl[text[start] as usize];
    let b0 = b_lut[((prev_cls as usize) << 3) | (c0 as usize)];
    prev_cls = c0;

    let mut score: i32 = (SCORE_MATCH as i32) + (b0 as i32) * (BONUS_FIRST_CHAR_MULTIPLIER as i32);
    let mut fb = b0;

    for k in 1..len {
        let ck = cls_tbl[text[start + k] as usize];
        let mut b = b_lut[((prev_cls as usize) << 3) | (ck as usize)];
        prev_cls = ck;
        if b >= BONUS_BOUNDARY && b > fb {
            fb = b;
        } else {
            b = b.max(BONUS_CONSECUTIVE).max(fb);
        }
        score = score.saturating_add((SCORE_MATCH as i32) + (b as i32));
    }
    score
}

/// Scores a contiguous match span from precomputed per-character bonus values.
#[inline]
pub(super) fn score_contiguous_bonuses(bonuses: &[i16], start: usize, len: usize) -> i32 {
    if len == 0 {
        return 0;
    }
    let b0 = bonuses[start];
    let mut score: i32 = (SCORE_MATCH as i32) + (b0 as i32) * (BONUS_FIRST_CHAR_MULTIPLIER as i32);
    let mut fb = b0;
    for k in 1..len {
        let mut b = bonuses[start + k];
        if b >= BONUS_BOUNDARY && b > fb {
            fb = b;
        } else {
            b = b.max(BONUS_CONSECUTIVE).max(fb);
        }
        score = score.saturating_add((SCORE_MATCH as i32) + (b as i32));
    }
    score
}

/// Computes the length of the basename segment after the last `/` (or full length if no `/`).
/// Used together with `ScoredItem::item_len` and `match_begin` for `TiebreakCriterion::Pathname`.
#[inline]
pub fn compute_pathname_len(bytes: &[u8]) -> u32 {
    match simd::rfind_byte(bytes, b'/') {
        Some(pos) => (bytes.len() - pos - 1).min(u32::MAX as usize) as u32,
        None => bytes.len().min(u32::MAX as usize) as u32,
    }
}
