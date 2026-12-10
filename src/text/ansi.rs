//! ANSI escape sequence stripping and SGR-preserving match highlight rendering.

use std::borrow::Cow;

use crate::matcher::simd;

const HL_ON: &[u8] = b"\x1b[1;32m";
const SGR_RESET: &[u8] = b"\x1b[0m";
const CUR_BG: &[u8] = b"\x1b[48;5;236m";
const MAX_ACTIVE_SGR_BYTES: usize = 256;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum EscKind {
    Sgr,
    Other,
}

/// Parses an ANSI escape sequence beginning at `bytes[0] == 0x1b`.
/// Always consumes at least one byte so callers make forward progress on malformed input.
#[inline]
fn parse_escape_seq(bytes: &[u8]) -> (usize, EscKind) {
    let n = bytes.len();
    if n < 2 {
        return (n, EscKind::Other);
    }

    match bytes[1] {
        // CSI: ESC [ <params 0x30..=0x3F>* <intermediate 0x20..=0x2F>* <final 0x40..=0x7E>
        b'[' => {
            let mut i = 2usize;
            while i < n && (0x30..=0x3F).contains(&bytes[i]) {
                i += 1;
            }
            let params_end = i;
            while i < n && (0x20..=0x2F).contains(&bytes[i]) {
                i += 1;
            }
            let has_intermediates = i > params_end;
            if i < n && (0x40..=0x7E).contains(&bytes[i]) {
                let final_byte = bytes[i];
                i += 1;
                // Private-mode CSI prefixes (`<`, `=`, `>`, `?`) are not SGR color codes.
                let is_sgr = final_byte == b'm'
                    && !has_intermediates
                    && bytes[2..params_end]
                        .iter()
                        .all(|&b| (b'0'..=b';').contains(&b));
                let kind = if is_sgr {
                    EscKind::Sgr
                } else {
                    EscKind::Other
                };
                (i, kind)
            } else {
                // Truncated or malformed CSI: stop before any non-CSI byte (such as another ESC).
                (i, EscKind::Other)
            }
        }
        // OSC: ESC ] ... (BEL | ST | EOF)
        b']' => {
            let mut i = 2usize;
            while i < n {
                if bytes[i] == 0x07 {
                    return (i + 1, EscKind::Other);
                }
                if bytes[i] == 0x1b && i + 1 < n && bytes[i + 1] == b'\\' {
                    return (i + 2, EscKind::Other);
                }
                i += 1;
            }
            (n, EscKind::Other)
        }
        // Character set designation: ESC ( X, ESC ) X
        b'(' | b')' => (n.min(3), EscKind::Other),
        // Two-byte Fe escape sequences: ESC followed by 0x40..=0x5F
        0x40..=0x5F => (2, EscKind::Other),
        // Stray or unrecognized ESC: consume only ESC so following bytes remain intact.
        _ => (1, EscKind::Other),
    }
}

/// Strips ANSI escapes from `input` starting at the known `first_esc` index, appending into `out`.
#[inline]
fn strip_ansi_from(input: &[u8], first_esc: usize, out: &mut Vec<u8>) {
    out.extend_from_slice(&input[..first_esc]);
    let mut pos = first_esc;
    while pos < input.len() {
        let (consumed, _) = parse_escape_seq(&input[pos..]);
        pos += consumed;
        if pos >= input.len() {
            break;
        }
        match simd::find_byte(&input[pos..], 0x1b) {
            Some(rel) => {
                out.extend_from_slice(&input[pos..pos + rel]);
                pos += rel;
            }
            None => {
                out.extend_from_slice(&input[pos..]);
                break;
            }
        }
    }
}

/// Strips ANSI escape sequences from `input`, borrowing with zero allocation when no ESC byte exists.
#[inline]
pub fn strip_ansi_cow(input: &[u8]) -> Cow<'_, [u8]> {
    let Some(first_esc) = simd::find_byte(input, 0x1b) else {
        return Cow::Borrowed(input);
    };
    let mut out = Vec::with_capacity(input.len());
    strip_ansi_from(input, first_esc, &mut out);
    Cow::Owned(out)
}

/// Strips ANSI escape sequences into caller-owned `scratch`, returning `input` directly when no
/// ESC byte is present.
#[inline]
pub fn strip_ansi_into<'a>(input: &'a [u8], scratch: &'a mut Vec<u8>) -> &'a [u8] {
    let Some(first_esc) = simd::find_byte(input, 0x1b) else {
        return input;
    };
    scratch.clear();
    strip_ansi_from(input, first_esc, scratch);
    scratch.as_slice()
}

/// True when `param` is an SGR reset parameter (empty or all ASCII `'0'`).
#[inline]
fn is_sgr_zero_param(param: &[u8]) -> bool {
    param.iter().all(|&b| b == b'0')
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum SgrUpdate {
    PureReset,
    LeadingReset,
    Append,
}

/// Updates tracked SGR bytes `active_sgr` for a single SGR sequence `seq` (`\x1b[<params>m`).
///
/// Pure resets clear `active_sgr`; leading resets combined with attributes (e.g. `\x1b[0;31m`)
/// replace prior state with the non-reset suffix so replaying after cursor bg does not clear it.
fn update_active_sgr_kind(active_sgr: &mut Vec<u8>, seq: &[u8]) -> SgrUpdate {
    let params = &seq[2..seq.len() - 1];
    if params.is_empty() || params.split(|&b| b == b';').all(is_sgr_zero_param) {
        active_sgr.clear();
        return SgrUpdate::PureReset;
    }

    let mut rest = params;
    let mut had_leading_reset = false;
    while let Some(semi) = simd::find_byte(rest, b';') {
        if is_sgr_zero_param(&rest[..semi]) {
            had_leading_reset = true;
            rest = &rest[semi + 1..];
        } else {
            break;
        }
    }

    if had_leading_reset {
        active_sgr.clear();
        if !rest.is_empty() && rest.len() + 3 <= MAX_ACTIVE_SGR_BYTES {
            active_sgr.extend_from_slice(b"\x1b[");
            active_sgr.extend_from_slice(rest);
            active_sgr.push(b'm');
        }
        return SgrUpdate::LeadingReset;
    }

    if active_sgr.len() + seq.len() <= MAX_ACTIVE_SGR_BYTES {
        active_sgr.extend_from_slice(seq);
    }
    SgrUpdate::Append
}

/// Updates tracked SGR bytes `active_sgr` for a single SGR sequence `seq` (`\x1b[<params>m`).
pub(crate) fn update_active_sgr(active_sgr: &mut Vec<u8>, seq: &[u8]) {
    let _ = update_active_sgr_kind(active_sgr, seq);
}

/// Updates `active_sgr` for an SGR sequence `seq` (`\x1b[<params>m`) and emits it immediately
/// when not inside a match highlight.
fn apply_sgr(
    seq: &[u8],
    active_sgr: &mut Vec<u8>,
    buf: &mut Vec<u8>,
    in_hl: bool,
    is_cur: bool,
) {
    let kind = update_active_sgr_kind(active_sgr, seq);
    if in_hl {
        return;
    }
    match kind {
        SgrUpdate::PureReset => {
            buf.extend_from_slice(seq);
            if is_cur {
                buf.extend_from_slice(CUR_BG);
            }
        }
        SgrUpdate::LeadingReset => {
            if is_cur {
                buf.extend_from_slice(SGR_RESET);
                buf.extend_from_slice(CUR_BG);
                buf.extend_from_slice(active_sgr);
            } else {
                buf.extend_from_slice(seq);
            }
        }
        SgrUpdate::Append => {
            buf.extend_from_slice(seq);
        }
    }
}

/// Parses an ANSI escape sequence beginning at `bytes[0] == 0x1b`, returning `(len, is_sgr)`.
/// Always consumes at least one byte so callers make forward progress on malformed input.
#[inline]
pub(crate) fn scan_escape_seq(bytes: &[u8]) -> (usize, bool) {
    let (len, kind) = parse_escape_seq(bytes);
    (len, kind == EscKind::Sgr)
}

/// Decodes one visible character (or maximal invalid UTF-8 subpart) from `bytes`, returning
/// `(consumed_bytes, Some(char))` for valid UTF-8 or `(consumed_bytes, None)` for invalid UTF-8.
#[inline]
pub(crate) fn next_utf8_unit(bytes: &[u8]) -> (usize, Option<char>) {
    let b = bytes[0];
    if b < 0x80 {
        return (1, Some(b as char));
    }
    let win = &bytes[..bytes.len().min(4)];
    match std::str::from_utf8(win) {
        Ok(valid) => {
            let ch = valid.chars().next().unwrap();
            (ch.len_utf8(), Some(ch))
        }
        Err(err) => {
            let valid_up_to = err.valid_up_to();
            if valid_up_to > 0 {
                let valid = std::str::from_utf8(&win[..valid_up_to]).unwrap();
                let ch = valid.chars().next().unwrap();
                (ch.len_utf8(), Some(ch))
            } else {
                let err_len = err.error_len().unwrap_or(win.len()).max(1);
                (err_len, None)
            }
        }
    }
}

/// Renders `raw_ansi` into `buf`, preserving original SGR codes (unless `no_color`) while
/// overlaying bold green match highlights (`\x1b[1;32m`) at byte offsets in the ANSI-stripped
/// view listed in `stripped_positions`.
///
/// Tracks active SGR state so leaving a highlighted span restores both cursor background
/// (`\x1b[48;5;236m` when `is_cur`) and the line's original ANSI styling. Clips strictly at
/// `max_cols` visible characters and replaces control characters with spaces.
pub fn write_ansi_highlighted_line(
    buf: &mut Vec<u8>,
    raw_ansi: &[u8],
    stripped_positions: &[usize],
    max_cols: usize,
    no_color: bool,
    is_cur: bool,
) {
    if max_cols == 0 || raw_ansi.is_empty() {
        return;
    }

    let mut active_sgr: Vec<u8> = Vec::new();
    let mut pos_ptr = 0usize;
    let mut stripped_off = 0usize;
    let mut col = 0usize;
    let mut in_hl = false;
    let mut i = 0usize;
    let n = raw_ansi.len();

    while i < n && col < max_cols {
        if raw_ansi[i] == 0x1b {
            let (consumed, kind) = parse_escape_seq(&raw_ansi[i..]);
            if !no_color && kind == EscKind::Sgr {
                apply_sgr(
                    &raw_ansi[i..i + consumed],
                    &mut active_sgr,
                    buf,
                    in_hl,
                    is_cur,
                );
            }
            i += consumed;
            continue;
        }

        let chunk_end = match simd::find_byte(&raw_ansi[i..], 0x1b) {
            Some(rel) => i + rel,
            None => n,
        };
        let chunk = &raw_ansi[i..chunk_end];
        let mut j = 0usize;

        while j < chunk.len() && col < max_cols {
            let (unit_len, ch_opt) = next_utf8_unit(&chunk[j..]);

            while pos_ptr < stripped_positions.len() && stripped_positions[pos_ptr] < stripped_off {
                pos_ptr += 1;
            }
            let is_match =
                pos_ptr < stripped_positions.len() && stripped_positions[pos_ptr] == stripped_off;

            if !no_color {
                if is_match && !in_hl {
                    buf.extend_from_slice(HL_ON);
                    in_hl = true;
                } else if !is_match && in_hl {
                    buf.extend_from_slice(SGR_RESET);
                    if is_cur {
                        buf.extend_from_slice(CUR_BG);
                    }
                    buf.extend_from_slice(&active_sgr);
                    in_hl = false;
                }
            }

            match ch_opt {
                Some(ch) if ch.is_control() => buf.push(b' '),
                Some(_) => buf.extend_from_slice(&chunk[j..j + unit_len]),
                None => buf.extend_from_slice("\u{FFFD}".as_bytes()),
            }

            j += unit_len;
            stripped_off += unit_len;
            col += 1;
        }

        i = chunk_end;
    }
}
