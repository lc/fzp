//! ANSI-aware `--with-nth` field tokenization and projection shared by scanning and rendering.

use crate::domain::{FieldDelimiter, FieldRange};
use crate::matcher::simd;
use crate::text::ansi::{
    scan_escape_seq, sgr_starts_with_reset, strip_ansi_from, SgrState, SGR_RESET,
};
use crate::text::is_fzf_ascii_whitespace;

#[derive(Debug, Clone, Copy)]
struct AnsiToken {
    start: usize,
    end: usize,
    start_sgr: SgrState,
    end_sgr: SgrState,
}

#[inline]
fn consume_escape(raw: &[u8], pos: usize, sgr: &mut SgrState) -> usize {
    let (consumed, is_sgr) = scan_escape_seq(&raw[pos..]);
    if is_sgr {
        sgr.apply_seq(&raw[pos..pos + consumed]);
    }
    pos + consumed
}

fn tokenize_single_byte<F: Fn(u8) -> bool>(
    raw: &[u8],
    is_delim: F,
    tokens: &mut Vec<AnsiToken>,
) {
    let n = raw.len();
    let mut pos = 0usize;
    let mut tok_start = 0usize;
    let mut sgr = SgrState::default();
    let mut tok_start_sgr = sgr;
    let mut saw_visible = false;

    while pos < n {
        if raw[pos] == 0x1b {
            pos = consume_escape(raw, pos, &mut sgr);
            continue;
        }
        saw_visible = true;
        if is_delim(raw[pos]) {
            pos += 1;
            tokens.push(AnsiToken {
                start: tok_start,
                end: pos,
                start_sgr: tok_start_sgr,
                end_sgr: sgr,
            });
            tok_start = pos;
            tok_start_sgr = sgr;
        } else {
            pos += 1;
        }
    }

    if saw_visible {
        tokens.push(AnsiToken {
            start: tok_start,
            end: n,
            start_sgr: tok_start_sgr,
            end_sgr: sgr,
        });
    }
}

fn match_literal_skipping_ansi(
    raw: &[u8],
    start: usize,
    pat: &[u8],
    mut sgr: SgrState,
) -> Option<(usize, SgrState)> {
    let mut p = start;
    for &expected in pat {
        while p < raw.len() && raw[p] == 0x1b {
            p = consume_escape(raw, p, &mut sgr);
        }
        if p >= raw.len() || raw[p] != expected {
            return None;
        }
        p += 1;
    }
    Some((p, sgr))
}

fn tokenize_literal(raw: &[u8], pat: &[u8], tokens: &mut Vec<AnsiToken>) {
    if pat.is_empty() {
        tokenize_single_byte(raw, |_| false, tokens);
        return;
    }
    if pat.len() == 1 {
        let d = pat[0];
        tokenize_single_byte(raw, |b| b == d, tokens);
        return;
    }

    let n = raw.len();
    let first = pat[0];
    let mut pos = 0usize;
    let mut tok_start = 0usize;
    let mut sgr = SgrState::default();
    let mut tok_start_sgr = sgr;
    let mut saw_visible = false;

    while pos < n {
        if raw[pos] == 0x1b {
            pos = consume_escape(raw, pos, &mut sgr);
            continue;
        }
        saw_visible = true;
        if raw[pos] == first {
            if let Some((after, after_sgr)) = match_literal_skipping_ansi(raw, pos, pat, sgr) {
                tokens.push(AnsiToken {
                    start: tok_start,
                    end: after,
                    start_sgr: tok_start_sgr,
                    end_sgr: after_sgr,
                });
                pos = after;
                sgr = after_sgr;
                tok_start = pos;
                tok_start_sgr = sgr;
                continue;
            }
        }
        pos += 1;
    }

    if saw_visible {
        tokens.push(AnsiToken {
            start: tok_start,
            end: n,
            start_sgr: tok_start_sgr,
            end_sgr: sgr,
        });
    }
}

fn tokenize_whitespace(raw: &[u8], tokens: &mut Vec<AnsiToken>) {
    let n = raw.len();
    let mut i = 0usize;
    let mut sgr = SgrState::default();

    while i < n {
        if raw[i] == 0x1b {
            i = consume_escape(raw, i, &mut sgr);
        } else if is_fzf_ascii_whitespace(raw[i]) {
            i += 1;
        } else {
            break;
        }
    }
    if i >= n {
        return;
    }

    // Leading whitespace and leading escapes attach to token 0 when visible content follows.
    let mut tok_start = 0usize;
    let mut tok_start_sgr = SgrState::default();

    loop {
        while i < n {
            if raw[i] == 0x1b {
                i = consume_escape(raw, i, &mut sgr);
            } else if !is_fzf_ascii_whitespace(raw[i]) {
                i += 1;
            } else {
                break;
            }
        }

        // ANSI escapes immediately preceding the next non-whitespace token stay with that token
        // unless further whitespace separates them.
        let mut sep_end = i;
        let mut sep_sgr = sgr;
        while i < n {
            if raw[i] == 0x1b {
                i = consume_escape(raw, i, &mut sgr);
            } else if is_fzf_ascii_whitespace(raw[i]) {
                i += 1;
                sep_end = i;
                sep_sgr = sgr;
            } else {
                break;
            }
        }

        if i >= n {
            tokens.push(AnsiToken {
                start: tok_start,
                end: n,
                start_sgr: tok_start_sgr,
                end_sgr: sgr,
            });
            break;
        }

        tokens.push(AnsiToken {
            start: tok_start,
            end: sep_end,
            start_sgr: tok_start_sgr,
            end_sgr: sep_sgr,
        });
        tok_start = sep_end;
        tok_start_sgr = sep_sgr;
    }
}

fn tokenize_ansi(raw: &[u8], delimiter: &FieldDelimiter, tokens: &mut Vec<AnsiToken>) {
    tokens.clear();
    if raw.is_empty() {
        return;
    }
    match delimiter {
        FieldDelimiter::Whitespace => tokenize_whitespace(raw, tokens),
        FieldDelimiter::Byte(d) => {
            let d = *d;
            tokenize_single_byte(raw, |b| b == d, tokens);
        }
        FieldDelimiter::Literal(pat) => tokenize_literal(raw, pat, tokens),
        FieldDelimiter::CharClass(set) => {
            if set.is_empty() {
                tokenize_single_byte(raw, |_| false, tokens);
                return;
            }
            if set.len() == 1 {
                let d = set[0];
                tokenize_single_byte(raw, |b| b == d, tokens);
                return;
            }
            let mut mask = [0u64; 4];
            for &b in set {
                mask[(b >> 6) as usize] |= 1u64 << (b & 63);
            }
            tokenize_single_byte(
                raw,
                |b| (mask[(b >> 6) as usize] & (1u64 << (b & 63))) != 0,
                tokens,
            );
        }
    }
}

#[inline]
fn slice_starts_with_sgr_reset(slice: &[u8]) -> bool {
    if slice.first() != Some(&0x1b) {
        return false;
    }
    let (len, is_sgr) = scan_escape_seq(slice);
    is_sgr && sgr_starts_with_reset(&slice[..len])
}

#[inline]
fn append_stripped(slice: &[u8], out_stripped: &mut Vec<u8>) {
    match simd::find_byte(slice, 0x1b) {
        Some(first_esc) => strip_ansi_from(slice, first_esc, out_stripped),
        None => out_stripped.extend_from_slice(slice),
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
    if specs.is_empty() {
        out_raw.extend_from_slice(raw);
        append_stripped(raw, out_stripped);
        return;
    }

    let mut tokens = Vec::with_capacity(16);
    tokenize_ansi(raw, delimiter, &mut tokens);
    let num = tokens.len();
    let mut emitted_sgr = SgrState::default();

    for &range in specs {
        let Some((lo, hi)) = range.resolve(num) else {
            continue;
        };
        let slice = &raw[tokens[lo].start..tokens[hi].end];
        let want_sgr = tokens[lo].start_sgr;
        let after_sgr = tokens[hi].end_sgr;

        if emitted_sgr != want_sgr && !slice_starts_with_sgr_reset(slice) {
            if !emitted_sgr.is_empty() {
                out_raw.extend_from_slice(SGR_RESET);
            }
            want_sgr.write_sgr(out_raw);
        }

        out_raw.extend_from_slice(slice);
        append_stripped(slice, out_stripped);
        emitted_sgr = after_sgr;
    }
}
