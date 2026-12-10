//! ANSI escape sequence parsing, stripping, parsed O(1) SGR state tracking,
//! and display-width-aware match highlight rendering.

pub mod display_width;

use std::borrow::Cow;

use crate::matcher::simd;

pub use display_width::{char_display_width, rendered_char_width, str_display_width};

const HL_ON: &[u8] = b"\x1b[1;32m";
pub(crate) const SGR_RESET: &[u8] = b"\x1b[0m";
const CUR_BG: &[u8] = b"\x1b[48;5;236m";

const FLAG_BOLD: u8 = 1 << 0;
const FLAG_DIM: u8 = 1 << 1;
const FLAG_ITALIC: u8 = 1 << 2;
const FLAG_UNDERLINE: u8 = 1 << 3;
const FLAG_BLINK: u8 = 1 << 4;
const FLAG_REVERSE: u8 = 1 << 5;
const FLAG_HIDDEN: u8 = 1 << 6;
const FLAG_STRIKE: u8 = 1 << 7;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum EscKind {
    Sgr,
    Other,
}

/// Terminal color value stored inside `SgrState`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AnsiColor {
    /// Standard 16-color index (`0..=7` base 30..=37 / 40..=47, `8..=15` bright 90..=97 / 100..=107).
    Standard(u8),
    /// 256-color palette entry (`38;5;n` / `48;5;n`).
    Indexed256(u8),
    /// 24-bit RGB color (`38;2;r;g;b` / `48;2;r;g;b`).
    Rgb(u8, u8, u8),
}

/// Side effects observed while applying a single CSI SGR sequence to `SgrState`.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct SgrEffect {
    /// True if any reset (`0` or empty parameter) appeared in the sequence.
    pub saw_reset: bool,
    /// True if the sequence cleared the background (via `0`, empty param, or `49`) without
    /// subsequently setting a new background in the same sequence.
    pub clears_bg: bool,
}

/// Compact O(1) parsed SGR attribute and color state.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct SgrState {
    flags: u8,
    fg: Option<AnsiColor>,
    bg: Option<AnsiColor>,
}

impl SgrState {
    /// True when no style attributes, foreground color, or background color are active.
    #[inline]
    pub const fn is_empty(&self) -> bool {
        self.flags == 0 && self.fg.is_none() && self.bg.is_none()
    }

    /// Clears all active attributes and colors.
    #[inline]
    pub fn reset(&mut self) {
        self.flags = 0;
        self.fg = None;
        self.bg = None;
    }

    /// Active foreground color, if any.
    #[inline]
    pub const fn fg(&self) -> Option<AnsiColor> {
        self.fg
    }

    /// Active background color, if any.
    #[inline]
    pub const fn bg(&self) -> Option<AnsiColor> {
        self.bg
    }

    /// Applies a validated CSI SGR sequence (`\x1b[<params>m`) to this state.
    pub fn apply_seq(&mut self, seq: &[u8]) -> SgrEffect {
        if seq.len() < 3 || seq[0] != 0x1b || seq[1] != b'[' || seq[seq.len() - 1] != b'm' {
            return SgrEffect::default();
        }
        self.apply_params(&seq[2..seq.len() - 1])
    }

    fn apply_params(&mut self, params: &[u8]) -> SgrEffect {
        if params.is_empty() {
            self.reset();
            return SgrEffect {
                saw_reset: true,
                clears_bg: true,
            };
        }

        let mut effect = SgrEffect::default();
        let mut iter = params.split(|&b| b == b';');
        while let Some(tok) = iter.next() {
            if tok.contains(&b':') {
                self.apply_colon_param(tok, &mut effect);
                continue;
            }
            let code = parse_sgr_num(tok);
            match code {
                0 => {
                    self.reset();
                    effect.saw_reset = true;
                    effect.clears_bg = true;
                }
                1 => self.flags |= FLAG_BOLD,
                2 => self.flags |= FLAG_DIM,
                3 => self.flags |= FLAG_ITALIC,
                4 => self.flags |= FLAG_UNDERLINE,
                5 | 6 => self.flags |= FLAG_BLINK,
                7 => self.flags |= FLAG_REVERSE,
                8 => self.flags |= FLAG_HIDDEN,
                9 => self.flags |= FLAG_STRIKE,
                21 => self.flags &= !FLAG_BOLD,
                22 => self.flags &= !(FLAG_BOLD | FLAG_DIM),
                23 => self.flags &= !FLAG_ITALIC,
                24 => self.flags &= !FLAG_UNDERLINE,
                25 => self.flags &= !FLAG_BLINK,
                27 => self.flags &= !FLAG_REVERSE,
                28 => self.flags &= !FLAG_HIDDEN,
                29 => self.flags &= !FLAG_STRIKE,
                30..=37 => self.fg = Some(AnsiColor::Standard((code - 30) as u8)),
                38 => {
                    if let Some(color) = parse_extended_semicolon(&mut iter) {
                        self.fg = Some(color);
                    }
                }
                39 => self.fg = None,
                40..=47 => {
                    self.bg = Some(AnsiColor::Standard((code - 40) as u8));
                    effect.clears_bg = false;
                }
                48 => {
                    if let Some(color) = parse_extended_semicolon(&mut iter) {
                        self.bg = Some(color);
                        effect.clears_bg = false;
                    }
                }
                49 => {
                    self.bg = None;
                    effect.clears_bg = true;
                }
                90..=97 => self.fg = Some(AnsiColor::Standard((code - 90 + 8) as u8)),
                100..=107 => {
                    self.bg = Some(AnsiColor::Standard((code - 100 + 8) as u8));
                    effect.clears_bg = false;
                }
                _ => {}
            }
        }
        effect
    }

    fn apply_colon_param(&mut self, tok: &[u8], effect: &mut SgrEffect) {
        let mut parts = tok.split(|&b| b == b':');
        let head = parse_sgr_num(parts.next().unwrap_or(&[]));
        match head {
            38 | 48 => {
                let is_fg = head == 38;
                let color = match parts.next().map(parse_sgr_num) {
                    Some(5) => parts
                        .next()
                        .map(|p| AnsiColor::Indexed256(parse_sgr_u8(p))),
                    Some(2) => {
                        let p0 = parts.next();
                        let p1 = parts.next();
                        let p2 = parts.next();
                        let p3 = parts.next();
                        match (p0, p1, p2, p3) {
                            (Some(_cs), Some(r), Some(g), Some(b)) => Some(AnsiColor::Rgb(
                                parse_sgr_u8(r),
                                parse_sgr_u8(g),
                                parse_sgr_u8(b),
                            )),
                            (Some(r), Some(g), Some(b), None) => Some(AnsiColor::Rgb(
                                parse_sgr_u8(r),
                                parse_sgr_u8(g),
                                parse_sgr_u8(b),
                            )),
                            _ => None,
                        }
                    }
                    _ => None,
                };
                if let Some(c) = color {
                    if is_fg {
                        self.fg = Some(c);
                    } else {
                        self.bg = Some(c);
                        effect.clears_bg = false;
                    }
                }
            }
            4 => match parts.next().map(parse_sgr_num) {
                Some(0) => self.flags &= !FLAG_UNDERLINE,
                Some(_) => self.flags |= FLAG_UNDERLINE,
                None => {}
            },
            _ => {}
        }
    }

    /// Emits a single canonical CSI SGR sequence reproducing this state (or nothing if empty).
    pub fn write_sgr(&self, buf: &mut Vec<u8>) {
        if self.is_empty() {
            return;
        }
        buf.extend_from_slice(b"\x1b[");
        let mut first = true;

        const FLAG_CODES: [(u8, u8); 8] = [
            (FLAG_BOLD, 1),
            (FLAG_DIM, 2),
            (FLAG_ITALIC, 3),
            (FLAG_UNDERLINE, 4),
            (FLAG_BLINK, 5),
            (FLAG_REVERSE, 7),
            (FLAG_HIDDEN, 8),
            (FLAG_STRIKE, 9),
        ];
        for (bit, code) in FLAG_CODES {
            if (self.flags & bit) != 0 {
                push_sgr_sep(buf, &mut first);
                push_u8_dec(buf, code);
            }
        }
        if let Some(fg) = self.fg {
            write_color_params(buf, fg, true, &mut first);
        }
        if let Some(bg) = self.bg {
            write_color_params(buf, bg, false, &mut first);
        }
        buf.push(b'm');
    }
}

#[inline]
fn parse_sgr_num(tok: &[u8]) -> u16 {
    let mut val = 0u16;
    for &b in tok {
        if b.is_ascii_digit() {
            val = val.saturating_mul(10).saturating_add((b - b'0') as u16);
        }
    }
    val
}

#[inline]
fn parse_sgr_u8(tok: &[u8]) -> u8 {
    parse_sgr_num(tok).min(255) as u8
}

fn parse_extended_semicolon<'a, I>(iter: &mut I) -> Option<AnsiColor>
where
    I: Iterator<Item = &'a [u8]>,
{
    let mode = parse_sgr_num(iter.next()?);
    match mode {
        5 => {
            let idx = parse_sgr_u8(iter.next()?);
            Some(AnsiColor::Indexed256(idx))
        }
        2 => {
            let r = parse_sgr_u8(iter.next()?);
            let g = parse_sgr_u8(iter.next()?);
            let b = parse_sgr_u8(iter.next()?);
            Some(AnsiColor::Rgb(r, g, b))
        }
        _ => None,
    }
}

#[inline]
fn push_sgr_sep(buf: &mut Vec<u8>, first: &mut bool) {
    if !*first {
        buf.push(b';');
    }
    *first = false;
}

#[inline]
fn push_u8_dec(buf: &mut Vec<u8>, v: u8) {
    if v >= 100 {
        buf.push(b'0' + (v / 100));
        buf.push(b'0' + ((v / 10) % 10));
        buf.push(b'0' + (v % 10));
    } else if v >= 10 {
        buf.push(b'0' + (v / 10));
        buf.push(b'0' + (v % 10));
    } else {
        buf.push(b'0' + v);
    }
}

fn write_color_params(buf: &mut Vec<u8>, color: AnsiColor, is_fg: bool, first: &mut bool) {
    push_sgr_sep(buf, first);
    match color {
        AnsiColor::Standard(idx) => {
            let code = if is_fg {
                if idx < 8 {
                    30 + idx
                } else {
                    90 + (idx - 8)
                }
            } else if idx < 8 {
                40 + idx
            } else {
                100 + (idx - 8)
            };
            push_u8_dec(buf, code);
        }
        AnsiColor::Indexed256(n) => {
            buf.extend_from_slice(if is_fg { b"38;5;" } else { b"48;5;" });
            push_u8_dec(buf, n);
        }
        AnsiColor::Rgb(r, g, b) => {
            buf.extend_from_slice(if is_fg { b"38;2;" } else { b"48;2;" });
            push_u8_dec(buf, r);
            buf.push(b';');
            push_u8_dec(buf, g);
            buf.push(b';');
            push_u8_dec(buf, b);
        }
    }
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

/// Returns the byte length of the ANSI escape sequence starting at `bytes[0] == 0x1b`,
/// or `0` if `bytes` is empty or does not start with ESC.
#[inline]
pub fn ansi_escape_len(bytes: &[u8]) -> usize {
    if bytes.is_empty() || bytes[0] != 0x1b {
        return 0;
    }
    parse_escape_seq(bytes).0
}

/// Parses an ANSI escape sequence beginning at `bytes[0] == 0x1b`, returning `(len, is_sgr)`.
/// Always consumes at least one byte so callers make forward progress on malformed input.
#[inline]
pub(crate) fn scan_escape_seq(bytes: &[u8]) -> (usize, bool) {
    let (len, kind) = parse_escape_seq(bytes);
    (len, kind == EscKind::Sgr)
}

/// True when `seq` is a CSI SGR sequence whose leading parameter is a reset (`0` or empty).
#[inline]
pub(crate) fn sgr_starts_with_reset(seq: &[u8]) -> bool {
    if seq.len() < 3 || seq[0] != 0x1b || seq[1] != b'[' || seq[seq.len() - 1] != b'm' {
        return false;
    }
    let params = &seq[2..seq.len() - 1];
    let first = params.split(|&b| b == b';').next().unwrap_or(&[]);
    !first.contains(&b':') && first.iter().all(|&b| b == b'0')
}

/// Strips ANSI escapes from `input` starting at the known `first_esc` index, appending into `out`.
#[inline]
pub(crate) fn strip_ansi_from(input: &[u8], first_esc: usize, out: &mut Vec<u8>) {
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

/// Applies an SGR sequence `seq` to `state` and emits it immediately when outside a highlight span.
fn apply_sgr(
    seq: &[u8],
    state: &mut SgrState,
    buf: &mut Vec<u8>,
    in_hl: bool,
    is_cur: bool,
) {
    let effect = state.apply_seq(seq);
    if in_hl {
        return;
    }
    if is_cur && effect.clears_bg {
        if effect.saw_reset {
            buf.extend_from_slice(SGR_RESET);
            buf.extend_from_slice(CUR_BG);
            state.write_sgr(buf);
        } else {
            buf.extend_from_slice(seq);
            buf.extend_from_slice(CUR_BG);
        }
    } else {
        buf.extend_from_slice(seq);
    }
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
/// Tracks parsed `SgrState` so leaving a highlighted span or encountering resets / `\x1b[49m`
/// restores both cursor background (`\x1b[48;5;236m` when `is_cur`) and the active ANSI style.
/// Clips strictly at `max_cols` terminal display cells, replaces control characters with spaces,
/// and returns the exact number of terminal display columns emitted.
pub fn write_ansi_highlighted_line(
    buf: &mut Vec<u8>,
    raw_ansi: &[u8],
    stripped_positions: &[usize],
    max_cols: usize,
    no_color: bool,
    is_cur: bool,
) -> usize {
    if max_cols == 0 || raw_ansi.is_empty() {
        return 0;
    }

    let mut state = SgrState::default();
    let mut pos_ptr = 0usize;
    let mut stripped_off = 0usize;
    let mut col = 0usize;
    let mut in_hl = false;
    let mut i = 0usize;
    let n = raw_ansi.len();

    while i < n {
        if raw_ansi[i] == 0x1b {
            if col >= max_cols {
                break;
            }
            let (consumed, kind) = parse_escape_seq(&raw_ansi[i..]);
            if !no_color && kind == EscKind::Sgr {
                apply_sgr(
                    &raw_ansi[i..i + consumed],
                    &mut state,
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

        while j < chunk.len() {
            let (unit_len, ch_opt) = next_utf8_unit(&chunk[j..]);
            let w = match ch_opt {
                Some(ch) => rendered_char_width(ch),
                None => 1,
            };
            if w > 0 && col + w > max_cols {
                return col;
            }

            while pos_ptr < stripped_positions.len()
                && stripped_positions[pos_ptr] < stripped_off
            {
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
                    if is_cur && state.bg.is_none() {
                        buf.extend_from_slice(CUR_BG);
                    }
                    state.write_sgr(buf);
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
            col += w;
        }

        i = chunk_end;
    }

    col
}
