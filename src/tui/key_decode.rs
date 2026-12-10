//! Pure escape-sequence, DSR cursor-report, and UTF-8 keystroke decoder for raw `/dev/tty` input.

use crate::ports::KeyCode;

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

#[inline]
fn utf8_lead_width(b0: u8) -> usize {
    if b0 & 0xe0 == 0xc0 {
        2
    } else if b0 & 0xf0 == 0xe0 {
        3
    } else if b0 & 0xf8 == 0xf0 {
        4
    } else {
        1
    }
}

/// Returns `true` if `buf` starts with an incomplete escape sequence or multi-byte UTF-8 lead
/// byte that merits a short follow-up `poll`/`read` before decoding.
#[cfg(any(target_os = "macos", target_os = "linux"))]
pub(super) fn needs_followup(buf: &[u8]) -> bool {
    if buf.is_empty() {
        return false;
    }
    let b0 = buf[0];
    if b0 == 0x1b {
        if buf.len() == 1 {
            return true;
        }
        if buf[1] == b'[' {
            if buf.len() >= 16 {
                return false;
            }
            for &b in &buf[2..] {
                if (0x40..=0x7e).contains(&b) || !(0x20..=0x3f).contains(&b) {
                    return false;
                }
            }
            return true;
        }
        if buf[1] == b'O' && buf.len() == 2 {
            return true;
        }
        return false;
    }
    if b0 >= 0x80 {
        let width = utf8_lead_width(b0);
        return width > 1 && buf.len() < width;
    }
    false
}

fn parse_csi(rest: &[u8]) -> Option<(usize, Option<KeyCode>)> {
    let mut idx = 0usize;
    while idx < rest.len() && (0x30..=0x3f).contains(&rest[idx]) {
        idx += 1;
    }
    let param_end = idx;
    while idx < rest.len() && (0x20..=0x2f).contains(&rest[idx]) {
        idx += 1;
    }
    if idx >= rest.len() || !(0x40..=0x7e).contains(&rest[idx]) {
        return None;
    }
    let params = &rest[..param_end];
    let inter = &rest[param_end..idx];
    let final_byte = rest[idx];
    let consumed = idx + 1;

    if !inter.is_empty() {
        return Some((consumed, None));
    }

    let key = match (params, final_byte) {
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
    };
    Some((consumed, key))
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

/// Consumes bytes from the front of `buf` until the next recognizable `KeyCode` is decoded
/// or `buf` is exhausted. Unknown CSI/SS3 sequences are discarded without emitting `Esc`.
pub(super) fn decode_pending_bytes(buf: &mut Vec<u8>) -> Option<KeyCode> {
    loop {
        if buf.is_empty() {
            return None;
        }
        let b0 = buf[0];
        if b0 == 0x1b {
            if buf.len() == 1 {
                buf.clear();
                return Some(KeyCode::Esc);
            }
            let b1 = buf[1];
            if b1 == b'[' {
                if let Some((consumed, key)) = parse_csi(&buf[2..]) {
                    buf.drain(..2 + consumed);
                    if let Some(k) = key {
                        return Some(k);
                    }
                    continue;
                }
                buf.drain(..2);
                continue;
            }
            if b1 == b'O' {
                if buf.len() >= 3 {
                    let b2 = buf[2];
                    buf.drain(..3);
                    if let Some(k) = parse_ss3(b2) {
                        return Some(k);
                    }
                    continue;
                }
                buf.drain(..2);
                continue;
            }
            if b1 == b'\r' {
                buf.drain(..2);
                return Some(KeyCode::AltEnter);
            }
            if (0x20..=0x7e).contains(&b1) {
                buf.drain(..2);
                return Some(KeyCode::AltChar(b1 as char));
            }
            buf.remove(0);
            return Some(KeyCode::Esc);
        }

        if b0 >= 0x80 {
            let width = utf8_lead_width(b0);
            if width > 1 && buf.len() >= width {
                let mut seq = [0u8; 4];
                seq[..width].copy_from_slice(&buf[..width]);
                buf.drain(..width);
                if let Ok(s) = std::str::from_utf8(&seq[..width]) {
                    if let Some(ch) = s.chars().next() {
                        return Some(KeyCode::Char(ch));
                    }
                }
                continue;
            }
            buf.remove(0);
            continue;
        }

        buf.remove(0);
        if let Some(k) = decode_ascii_byte(b0) {
            return Some(k);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn decode_all(bytes: &[u8]) -> Vec<KeyCode> {
        let mut buf = bytes.to_vec();
        let mut out = Vec::new();
        while let Some(k) = decode_pending_bytes(&mut buf) {
            out.push(k);
        }
        out
    }

    #[test]
    fn extract_dsr_preserves_surrounding_keystrokes() {
        let mut buf = b"ab\x1b[18;1Rc".to_vec();
        assert_eq!(extract_dsr_response(&mut buf), Some((18, 1)));
        assert_eq!(buf, b"abc");

        let mut incomplete = b"\x1b[18;".to_vec();
        assert_eq!(extract_dsr_response(&mut incomplete), None);
        assert_eq!(incomplete, b"\x1b[18;");
    }

    #[test]
    fn decode_ctrl_a_through_z_and_specials() {
        assert_eq!(
            decode_all(&[0x01, 0x02, 0x03, 0x04, 0x05, 0x06, 0x07]),
            vec![
                KeyCode::CtrlA,
                KeyCode::CtrlB,
                KeyCode::CtrlC,
                KeyCode::CtrlD,
                KeyCode::CtrlE,
                KeyCode::CtrlF,
                KeyCode::CtrlG,
            ]
        );
        assert_eq!(
            decode_all(&[0x08, 0x7f, 0x09, 0x0a, 0x0b, 0x0c, 0x0d]),
            vec![
                KeyCode::CtrlH,
                KeyCode::Backspace,
                KeyCode::Tab,
                KeyCode::CtrlJ,
                KeyCode::CtrlK,
                KeyCode::CtrlL,
                KeyCode::Enter,
            ]
        );
        assert_eq!(
            decode_all(&[
                0x0e, 0x0f, 0x10, 0x11, 0x12, 0x13, 0x14, 0x15, 0x16, 0x17, 0x18, 0x19, 0x1a
            ]),
            vec![
                KeyCode::CtrlN,
                KeyCode::CtrlO,
                KeyCode::CtrlP,
                KeyCode::CtrlQ,
                KeyCode::CtrlR,
                KeyCode::CtrlS,
                KeyCode::CtrlT,
                KeyCode::CtrlU,
                KeyCode::CtrlV,
                KeyCode::CtrlW,
                KeyCode::CtrlX,
                KeyCode::CtrlY,
                KeyCode::CtrlZ,
            ]
        );
    }

    #[test]
    fn decode_csi_ss3_alt_and_utf8() {
        assert_eq!(
            decode_all(b"\x1b[A\x1b[B\x1b[C\x1b[D\x1b[H\x1b[F\x1b[Z"),
            vec![
                KeyCode::Up,
                KeyCode::Down,
                KeyCode::Right,
                KeyCode::Left,
                KeyCode::Home,
                KeyCode::End,
                KeyCode::BackTab,
            ]
        );
        assert_eq!(
            decode_all(b"\x1b[1~\x1b[3~\x1b[4~\x1b[5~\x1b[6~\x1b[7~\x1b[8~"),
            vec![
                KeyCode::Home,
                KeyCode::Delete,
                KeyCode::End,
                KeyCode::PageUp,
                KeyCode::PageDown,
                KeyCode::Home,
                KeyCode::End,
            ]
        );
        assert_eq!(
            decode_all(b"\x1b[1;2A\x1b[1;2B\x1b[1;3A\x1b[1;3B"),
            vec![
                KeyCode::ShiftUp,
                KeyCode::ShiftDown,
                KeyCode::AltUp,
                KeyCode::AltDown,
            ]
        );
        assert_eq!(
            decode_all(
                b"\x1bOP\x1bOQ\x1bOR\x1bOS\x1b[15~\x1b[17~\x1b[18~\x1b[19~\x1b[20~\x1b[21~\x1b[23~\x1b[24~"
            ),
            vec![
                KeyCode::F(1),
                KeyCode::F(2),
                KeyCode::F(3),
                KeyCode::F(4),
                KeyCode::F(5),
                KeyCode::F(6),
                KeyCode::F(7),
                KeyCode::F(8),
                KeyCode::F(9),
                KeyCode::F(10),
                KeyCode::F(11),
                KeyCode::F(12),
            ]
        );
        assert_eq!(
            decode_all(b"\x1b\r\x1bj\x1b \x1b"),
            vec![
                KeyCode::AltEnter,
                KeyCode::AltChar('j'),
                KeyCode::AltChar(' '),
                KeyCode::Esc,
            ]
        );
        assert_eq!(
            decode_all("café".as_bytes()),
            vec![
                KeyCode::Char('c'),
                KeyCode::Char('a'),
                KeyCode::Char('f'),
                KeyCode::Char('é'),
            ]
        );
        // Unknown CSI is discarded without emitting a spurious Esc.
        assert_eq!(decode_all(b"\x1b[999~x"), vec![KeyCode::Char('x')]);
    }
}
