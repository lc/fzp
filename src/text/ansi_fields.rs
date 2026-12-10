//! ANSI-aware `--with-nth` projection for styled TUI display.
//!
//! Strips ANSI escapes in a single pass while recording `(stripped_pos, cum_esc_after, sgr_after)`,
//! then delegates tokenization directly to `fields::tokenize_into` so styled display and plain
//! `ChunkProjection` matching share one exact tokenizer (including UTF-8 `CharClass` stepping).

use crate::domain::{FieldDelimiter, FieldRange};
use crate::matcher::simd;
use crate::text::ansi::{
    scan_escape_seq, sgr_starts_with_reset, strip_ansi_from, SgrState, SGR_RESET,
};
use crate::text::fields::{tokenize_into, TokenSpan};

#[derive(Debug, Clone, Copy)]
struct EscapeEvent {
    /// Byte offset in the stripped text where this escape appeared.
    stripped_pos: usize,
    /// Cumulative escape byte length in `raw` including this escape.
    cum_esc_after: usize,
    /// Active SGR state immediately after applying this escape.
    sgr_after: SgrState,
}

#[inline]
fn slice_starts_with_sgr_reset(slice: &[u8]) -> bool {
    if slice.first() != Some(&0x1b) {
        return false;
    }
    let (len, is_sgr) = scan_escape_seq(slice);
    is_sgr && sgr_starts_with_reset(&slice[..len])
}

/// Returns `(raw_offset, active_sgr)` immediately before any escapes situated at `stripped_pos`.
///
/// Escapes placed right at a boundary `stripped_pos == tokens[k].start` belong to token `k`
/// (the upcoming token) rather than token `k - 1`, matching `fzf`'s token boundary handling.
#[inline]
fn raw_and_sgr_before(stripped_pos: usize, escapes: &[EscapeEvent]) -> (usize, SgrState) {
    let idx = escapes.partition_point(|e| e.stripped_pos < stripped_pos);
    if idx == 0 {
        (stripped_pos, SgrState::default())
    } else {
        let prev = escapes[idx - 1];
        (stripped_pos + prev.cum_esc_after, prev.sgr_after)
    }
}

/// Strips ANSI sequences from `raw` into `stripped` while recording every escape's stripped
/// position, cumulative raw escape byte count, and resulting `SgrState`.
fn strip_and_index_escapes(
    raw: &[u8],
    first_esc: usize,
    stripped: &mut Vec<u8>,
    escapes: &mut Vec<EscapeEvent>,
) {
    stripped.clear();
    escapes.clear();
    stripped.extend_from_slice(&raw[..first_esc]);

    let mut pos = first_esc;
    let mut cum_esc = 0usize;
    let mut sgr = SgrState::default();

    while pos < raw.len() {
        let (consumed, is_sgr) = scan_escape_seq(&raw[pos..]);
        if is_sgr {
            sgr.apply_seq(&raw[pos..pos + consumed]);
        }
        cum_esc += consumed;
        escapes.push(EscapeEvent {
            stripped_pos: stripped.len(),
            cum_esc_after: cum_esc,
            sgr_after: sgr,
        });
        pos += consumed;
        if pos >= raw.len() {
            break;
        }
        match simd::find_byte(&raw[pos..], 0x1b) {
            Some(rel) => {
                stripped.extend_from_slice(&raw[pos..pos + rel]);
                pos += rel;
            }
            None => {
                stripped.extend_from_slice(&raw[pos..]);
                break;
            }
        }
    }
}

/// Projects `raw` through `--with-nth` `specs` while skipping ANSI escapes during delimiter
/// matching and carrying active SGR state across selected fields.
///
/// Writes the ANSI-styled projection to `out_raw` and the plain visible text to `out_stripped`.
pub fn apply_with_nth_ansi_into(
    raw: &[u8],
    delimiter: &FieldDelimiter,
    specs: &[FieldRange],
    out_raw: &mut Vec<u8>,
    out_stripped: &mut Vec<u8>,
) {
    out_raw.clear();
    out_stripped.clear();
    if raw.is_empty() {
        return;
    }

    let first_esc = simd::find_byte(raw, 0x1b);
    if specs.is_empty() {
        out_raw.extend_from_slice(raw);
        match first_esc {
            Some(esc) => strip_ansi_from(raw, esc, out_stripped),
            None => out_stripped.extend_from_slice(raw),
        }
        return;
    }

    let mut tokens: Vec<TokenSpan> = Vec::with_capacity(16);
    let Some(first_esc) = first_esc else {
        tokenize_into(raw, delimiter, &mut tokens);
        let num = tokens.len();
        for &range in specs {
            if let Some((lo, hi)) = range.resolve(num) {
                let slice = &raw[tokens[lo].start..tokens[hi].end];
                out_raw.extend_from_slice(slice);
                out_stripped.extend_from_slice(slice);
            }
        }
        return;
    };

    let mut full_stripped = Vec::with_capacity(raw.len());
    let mut escapes = Vec::with_capacity(8);
    strip_and_index_escapes(raw, first_esc, &mut full_stripped, &mut escapes);

    tokenize_into(&full_stripped, delimiter, &mut tokens);
    let num = tokens.len();
    if num == 0 {
        return;
    }

    let final_sgr = escapes
        .last()
        .map_or_else(SgrState::default, |e| e.sgr_after);
    let mut emitted_sgr = SgrState::default();

    for &range in specs {
        let Some((lo, hi)) = range.resolve(num) else {
            continue;
        };
        let s_lo = tokens[lo].start;
        let s_hi = tokens[hi].end;
        let (r_lo, want_sgr) = raw_and_sgr_before(s_lo, &escapes);
        let (r_hi, after_sgr) = if hi + 1 < num {
            raw_and_sgr_before(s_hi, &escapes)
        } else {
            (raw.len(), final_sgr)
        };
        let slice = &raw[r_lo..r_hi];

        if emitted_sgr != want_sgr && !slice_starts_with_sgr_reset(slice) {
            if !emitted_sgr.is_empty() {
                out_raw.extend_from_slice(SGR_RESET);
            }
            want_sgr.write_sgr(out_raw);
        }

        out_raw.extend_from_slice(slice);
        out_stripped.extend_from_slice(&full_stripped[s_lo..s_hi]);
        emitted_sgr = after_sgr;
    }
}
