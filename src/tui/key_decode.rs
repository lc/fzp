//! Pure escape-sequence, DSR cursor-report, and UTF-8 keystroke decoder for raw `/dev/tty` input.

use crate::ports::KeyCode;

#[cfg(test)]
#[path = "key_decode_tests.rs"]
mod tests;

/// Upper bound in bytes (including introducer) for waiting on an incomplete CSI sequence.
/// Long SGR mouse reports such as `\x1b[<35;1234;56789M` fit well within this cap.
const MAX_CSI_LEN: usize = 64;

/// Extracts and removes the first CSI cursor position report (`\x1b[row;colR`) from `buf`,
/// leaving any surrounding user bytes untouched.
#[cfg(any(target_os = "macos", target_os = "linux", test))]
pub(super) fn extract_dsr_response(buf: &mut Vec<u8>) -> Option<(u16, u16)> {
    let mut i = 0;
    while i + 5 < buf.len() {
        if buf[i] == 0x1b && buf[i + 1] == b'[' {
            let mut j = i + 2;
            let row_start = j;
            while j < buf.len() && buf[j].is_ascii_digit() {
                j += 1;
            }
            if j > row_start && j < buf.len() && buf[j] == b';' {
                let row_end = j;
                j += 1;
                let col_start = j;
                while j < buf.len() && buf[j].is_ascii_digit() {
                    j += 1;
                }
                if j > col_start && j < buf.len() && buf[j] == b'R' {
                    let row = std::str::from_utf8(&buf[row_start..row_end])
                        .ok()
                        .and_then(|s| s.parse::<u16>().ok());
                    let col = std::str::from_utf8(&buf[col_start..j])
                        .ok()
                        .and_then(|s| s.parse::<u16>().ok());
                    if let (Some(r), Some(c)) = (row, col) {
                        buf.drain(i..=j);
                        return Some((r, c));
                    }
                }
            }
        }
        i += 1;
    }
    None
}

/// Returns the expected RFC 3629 UTF-8 byte length for a valid leading byte, or `None` for
/// continuation bytes (`0x80..=0xBF`), overlong leads (`0xC0..=0xC1`), and `0xF5..=0xFF`.
#[inline]
fn utf8_lead_width(b0: u8) -> Option<usize> {
    match b0 {
        0x00..=0x7f => Some(1),
        0xc2..=0xdf => Some(2),
        0xe0..=0xef => Some(3),
        0xf0..=0xf4 => Some(4),
        _ => None,
    }
}

enum Utf8Prefix {
    Complete(char, usize),
    Incomplete,
    Invalid(usize),
}

/// Validates the leading UTF-8 scalar in `slice` without mutating it.
///
/// Uses `std::str::from_utf8` so overlong sequences, UTF-16 surrogates, out-of-range code points,
/// and truncated prefixes return exact maximal ill-formed subpart lengths per RFC 3629 without
/// consuming following valid bytes.
fn inspect_utf8_prefix(slice: &[u8]) -> Utf8Prefix {
    let Some(&b0) = slice.first() else {
        return Utf8Prefix::Invalid(0);
    };
    let Some(width) = utf8_lead_width(b0) else {
        return Utf8Prefix::Invalid(1);
    };
    let prefix = &slice[..slice.len().min(width)];
    match std::str::from_utf8(prefix) {
        Ok(s) => match s.chars().next() {
            Some(ch) => Utf8Prefix::Complete(ch, width),
            None => Utf8Prefix::Invalid(1),
        },
        Err(err) => match err.error_len() {
            None => Utf8Prefix::Incomplete,
            Some(bad_len) => Utf8Prefix::Invalid(bad_len.max(1)),
        },
    }
}

enum CsiScan {
    Complete {
        param_end: usize,
        inter_end: usize,
        final_byte: u8,
        consumed: usize,
    },
    Incomplete,
    Malformed {
        consumed: usize,
    },
}

/// Scans ECMA-48 CSI bytes after the introducer (`\x1b[` or `\x1b\x1b[`).
///
/// Parameter bytes occupy `0x30..=0x3F`, intermediate bytes `0x20..=0x2F`, and the final byte
/// `0x40..=0x7E`. Malformed sequences report how many bytes to discard so parameter bytes never
/// leak as literal characters while preserving any interrupting control/escape byte.
fn scan_csi(rest: &[u8], prefix_len: usize) -> CsiScan {
    let mut idx = 0usize;
    while idx < rest.len() && (0x30..=0x3f).contains(&rest[idx]) {
        idx += 1;
    }
    let param_end = idx;
    while idx < rest.len() && (0x20..=0x2f).contains(&rest[idx]) {
        idx += 1;
    }
    let inter_end = idx;

    if idx < rest.len() {
        let b = rest[idx];
        if (0x40..=0x7e).contains(&b) {
            return CsiScan::Complete {
                param_end,
                inter_end,
                final_byte: b,
                consumed: idx + 1,
            };
        }
        if (0x30..=0x3f).contains(&b) {
            // Parameter byte after an intermediate byte enters ECMA-48 csi_ignore:
            // skip remaining CSI body bytes up to and including the final byte.
            while idx < rest.len() && (0x20..=0x3f).contains(&rest[idx]) {
                idx += 1;
            }
            if idx < rest.len() && (0x40..=0x7e).contains(&rest[idx]) {
                return CsiScan::Malformed { consumed: idx + 1 };
            }
            if idx < rest.len() {
                return CsiScan::Malformed { consumed: idx };
            }
            if prefix_len + rest.len() >= MAX_CSI_LEN {
                return CsiScan::Malformed {
                    consumed: rest.len(),
                };
            }
            return CsiScan::Incomplete;
        }
        return CsiScan::Malformed { consumed: idx };
    }

    if prefix_len + rest.len() >= MAX_CSI_LEN {
        CsiScan::Malformed {
            consumed: rest.len(),
        }
    } else {
        CsiScan::Incomplete
    }
}

/// Returns `true` if `buf` starts with an incomplete escape sequence or multi-byte UTF-8 prefix
/// that merits a short follow-up `poll`/`read` before decoding.
pub(super) fn needs_followup(buf: &[u8]) -> bool {
    let Some(&b0) = buf.first() else {
        return false;
    };
    if b0 == 0x1b {
        if buf.len() == 1 {
            return true;
        }
        let b1 = buf[1];
        if b1 == b'[' {
            return matches!(scan_csi(&buf[2..], 2), CsiScan::Incomplete);
        }
        if b1 == b'O' {
            return buf.len() == 2;
        }
        if b1 == 0x1b {
            if buf.len() == 2 {
                return true;
            }
            if buf[2] == b'[' {
                return matches!(scan_csi(&buf[3..], 3), CsiScan::Incomplete);
            }
            if buf[2] == b'O' {
                return buf.len() == 3;
            }
            return false;
        }
        if b1 >= 0x80 {
            return matches!(inspect_utf8_prefix(&buf[1..]), Utf8Prefix::Incomplete);
        }
        return false;
    }
    if b0 >= 0x80 {
        return matches!(inspect_utf8_prefix(buf), Utf8Prefix::Incomplete);
    }
    false
}

fn parse_csi_key(params: &[u8], inter: &[u8], final_byte: u8) -> Option<KeyCode> {
    if !inter.is_empty() {
        return None;
    }
    match (params, final_byte) {
        (b"", b'A') => Some(KeyCode::Up),
        (b"", b'B') => Some(KeyCode::Down),
        (b"", b'C') => Some(KeyCode::Right),
        (b"", b'D') => Some(KeyCode::Left),
        (b"", b'H') => Some(KeyCode::Home),
        (b"", b'F') => Some(KeyCode::End),
        (b"", b'Z') => Some(KeyCode::BackTab),
        (b"1;2", b'A') => Some(KeyCode::ShiftUp),
        (b"1;2", b'B') => Some(KeyCode::ShiftDown),
        (b"1;3", b'A') => Some(KeyCode::AltUp),
        (b"1;3", b'B') => Some(KeyCode::AltDown),
        (b"1", b'~') | (b"7", b'~') => Some(KeyCode::Home),
        (b"3", b'~') => Some(KeyCode::Delete),
        (b"4", b'~') | (b"8", b'~') => Some(KeyCode::End),
        (b"5", b'~') => Some(KeyCode::PageUp),
        (b"6", b'~') => Some(KeyCode::PageDown),
        (b"11", b'~') => Some(KeyCode::F(1)),
        (b"12", b'~') => Some(KeyCode::F(2)),
        (b"13", b'~') => Some(KeyCode::F(3)),
        (b"14", b'~') => Some(KeyCode::F(4)),
        (b"15", b'~') => Some(KeyCode::F(5)),
        (b"17", b'~') => Some(KeyCode::F(6)),
        (b"18", b'~') => Some(KeyCode::F(7)),
        (b"19", b'~') => Some(KeyCode::F(8)),
        (b"20", b'~') => Some(KeyCode::F(9)),
        (b"21", b'~') => Some(KeyCode::F(10)),
        (b"23", b'~') => Some(KeyCode::F(11)),
        (b"24", b'~') => Some(KeyCode::F(12)),
        _ => None,
    }
}

fn parse_double_esc_csi_key(params: &[u8], inter: &[u8], final_byte: u8) -> Option<KeyCode> {
    if !inter.is_empty() {
        return None;
    }
    match (params, final_byte) {
        (b"", b'A') => Some(KeyCode::AltUp),
        (b"", b'B') => Some(KeyCode::AltDown),
        _ => None,
    }
}

fn parse_ss3(b: u8) -> Option<KeyCode> {
    match b {
        b'P' => Some(KeyCode::F(1)),
        b'Q' => Some(KeyCode::F(2)),
        b'R' => Some(KeyCode::F(3)),
        b'S' => Some(KeyCode::F(4)),
        b'A' => Some(KeyCode::Up),
        b'B' => Some(KeyCode::Down),
        b'C' => Some(KeyCode::Right),
        b'D' => Some(KeyCode::Left),
        b'H' => Some(KeyCode::Home),
        b'F' => Some(KeyCode::End),
        _ => None,
    }
}

fn decode_ascii_byte(b: u8) -> Option<KeyCode> {
    match b {
        0x01 => Some(KeyCode::CtrlA),
        0x02 => Some(KeyCode::CtrlB),
        0x03 => Some(KeyCode::CtrlC),
        0x04 => Some(KeyCode::CtrlD),
        0x05 => Some(KeyCode::CtrlE),
        0x06 => Some(KeyCode::CtrlF),
        0x07 => Some(KeyCode::CtrlG),
        0x08 => Some(KeyCode::CtrlH),
        0x7f => Some(KeyCode::Backspace),
        0x09 => Some(KeyCode::Tab),
        0x0a => Some(KeyCode::CtrlJ),
        0x0b => Some(KeyCode::CtrlK),
        0x0c => Some(KeyCode::CtrlL),
        0x0d => Some(KeyCode::Enter),
        0x0e => Some(KeyCode::CtrlN),
        0x0f => Some(KeyCode::CtrlO),
        0x10 => Some(KeyCode::CtrlP),
        0x11 => Some(KeyCode::CtrlQ),
        0x12 => Some(KeyCode::CtrlR),
        0x13 => Some(KeyCode::CtrlS),
        0x14 => Some(KeyCode::CtrlT),
        0x15 => Some(KeyCode::CtrlU),
        0x16 => Some(KeyCode::CtrlV),
        0x17 => Some(KeyCode::CtrlW),
        0x18 => Some(KeyCode::CtrlX),
        0x19 => Some(KeyCode::CtrlY),
        0x1a => Some(KeyCode::CtrlZ),
        0x20..=0x7e => Some(KeyCode::Char(b as char)),
        _ => None,
    }
}

fn decode_csi_step(buf: &mut Vec<u8>, prefix_len: usize, double_esc: bool) -> Option<KeyCode> {
    if !double_esc && buf.len() == prefix_len {
        buf.drain(..prefix_len);
        return Some(KeyCode::AltChar('['));
    }
    match scan_csi(&buf[prefix_len..], prefix_len) {
        CsiScan::Complete {
            param_end,
            inter_end,
            final_byte,
            consumed,
        } => {
            let params = &buf[prefix_len..prefix_len + param_end];
            let inter = &buf[prefix_len + param_end..prefix_len + inter_end];
            let key = if double_esc {
                parse_double_esc_csi_key(params, inter, final_byte)
            } else {
                parse_csi_key(params, inter, final_byte)
            };
            buf.drain(..prefix_len + consumed);
            key
        }
        CsiScan::Malformed { consumed } => {
            buf.drain(..prefix_len + consumed);
            None
        }
        CsiScan::Incomplete => {
            // Follow-up already timed out; every byte after `prefix_len` is a CSI
            // parameter/intermediate byte, so clearing avoids leaking any parameter text.
            buf.clear();
            None
        }
    }
}

fn decode_escape_step(buf: &mut Vec<u8>) -> Option<KeyCode> {
    if buf.len() == 1 {
        buf.clear();
        return Some(KeyCode::Esc);
    }
    let b1 = buf[1];
    if b1 == b'[' {
        return decode_csi_step(buf, 2, false);
    }
    if b1 == b'O' {
        if buf.len() >= 3 && (0x40..=0x7e).contains(&buf[2]) {
            let b2 = buf[2];
            buf.drain(..3);
            return parse_ss3(b2);
        }
        buf.drain(..2);
        return Some(KeyCode::AltChar('O'));
    }
    if b1 == 0x1b {
        if buf.len() >= 3 && buf[2] == b'[' {
            return decode_csi_step(buf, 3, true);
        }
        if buf.len() >= 3 && buf[2] == b'O' {
            if buf.len() >= 4 && (0x40..=0x7e).contains(&buf[3]) {
                let b3 = buf[3];
                buf.drain(..4);
                return match b3 {
                    b'A' => Some(KeyCode::AltUp),
                    b'B' => Some(KeyCode::AltDown),
                    _ => None,
                };
            }
            buf.drain(..3);
            return None;
        }
        buf.remove(0);
        return Some(KeyCode::Esc);
    }
    if b1 == 0x7f || b1 == 0x08 {
        buf.drain(..2);
        return Some(KeyCode::AltBackspace);
    }
    if b1 == b'\r' || b1 == b'\n' {
        buf.drain(..2);
        return Some(KeyCode::AltEnter);
    }
    if (0x20..=0x7e).contains(&b1) {
        buf.drain(..2);
        return Some(KeyCode::AltChar(b1 as char));
    }
    if b1 >= 0x80 {
        return match inspect_utf8_prefix(&buf[1..]) {
            Utf8Prefix::Complete(ch, width) => {
                buf.drain(..1 + width);
                Some(KeyCode::AltChar(ch))
            }
            Utf8Prefix::Invalid(bad_len) => {
                buf.drain(..1 + bad_len);
                None
            }
            Utf8Prefix::Incomplete => {
                buf.clear();
                None
            }
        };
    }
    buf.remove(0);
    Some(KeyCode::Esc)
}

fn decode_one_step(buf: &mut Vec<u8>) -> Option<KeyCode> {
    let b0 = buf[0];
    if b0 == 0x1b {
        return decode_escape_step(buf);
    }
    if b0 >= 0x80 {
        return match inspect_utf8_prefix(buf) {
            Utf8Prefix::Complete(ch, width) => {
                buf.drain(..width);
                Some(KeyCode::Char(ch))
            }
            Utf8Prefix::Invalid(bad_len) => {
                buf.drain(..bad_len);
                None
            }
            Utf8Prefix::Incomplete => {
                buf.clear();
                None
            }
        };
    }
    buf.remove(0);
    decode_ascii_byte(b0)
}

/// Consumes bytes from the front of `buf` until the next recognizable `KeyCode` is decoded
/// or `buf` is exhausted.
///
/// Re-checks `needs_followup` before each step so that after discarding an ignored escape
/// sequence (such as focus-in `\x1b[I`), any trailing split escape or UTF-8 prefix invokes
/// `fetch_followup` before finalizing `Esc` or discarding truncated bytes.
pub(crate) fn decode_pending_bytes<F>(buf: &mut Vec<u8>, mut fetch_followup: F) -> Option<KeyCode>
where
    F: FnMut(&mut Vec<u8>),
{
    loop {
        if buf.is_empty() {
            return None;
        }
        if needs_followup(buf) {
            fetch_followup(buf);
            if buf.is_empty() {
                return None;
            }
        }
        if let Some(key) = decode_one_step(buf) {
            return Some(key);
        }
    }
}

/// Non-blocking key decoder used by input coalescing: checks `needs_followup(buf)` BEFORE
/// decoding so a split escape (`\x1b[A`) or partial UTF-8 sequence is left untouched for the
/// next full `poll_event` rather than turning into `Esc` or being dropped.
#[cfg(any(target_os = "macos", target_os = "linux", test))]
pub(crate) fn decode_pending_nonblocking(buf: &mut Vec<u8>) -> Option<KeyCode> {
    loop {
        if buf.is_empty() || needs_followup(buf) {
            return None;
        }
        if let Some(key) = decode_one_step(buf) {
            return Some(key);
        }
    }
}
