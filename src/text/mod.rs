//! Text transformations: ANSI stripping and rendering, field tokenization and `--nth` /
//! `--with-nth` evaluation, and `--preview` / `--bind` placeholder expansion.

pub mod ansi;
pub mod ansi_fields;
pub mod fields;
pub mod placeholder;

#[cfg(test)]
mod ansi_tests;
#[cfg(test)]
mod fields_tests;
#[cfg(test)]
mod placeholder_tests;

/// ASCII whitespace matching Go's `unicode.IsSpace` / Rust's `char::is_whitespace`
/// (includes `0x0B` vertical tab, unlike `u8::is_ascii_whitespace`).
#[inline]
pub const fn is_fzf_ascii_whitespace(b: u8) -> bool {
    matches!(b, b' ' | b'\t' | b'\n' | 0x0B | 0x0C | 0x0D)
}

/// Counts Unicode scalar values using maximal-subpart UTF-8 decoding (one replacement char
/// per invalid byte sequence, matching `dp_unicode::decode_lossy_with_offsets`).
pub fn count_lossy_runes(mut bytes: &[u8]) -> usize {
    let mut count = 0usize;
    while !bytes.is_empty() {
        match std::str::from_utf8(bytes) {
            Ok(s) => {
                count += s.chars().count();
                break;
            }
            Err(err) => {
                let valid = err.valid_up_to();
                if valid > 0 {
                    if let Ok(s) = std::str::from_utf8(&bytes[..valid]) {
                        count += s.chars().count();
                    }
                }
                count += 1;
                let step = err.error_len().unwrap_or(bytes.len() - valid);
                bytes = &bytes[valid + step..];
            }
        }
    }
    count
}

/// Returns the rune index of the first character after the last `/` in `bytes` (`0` if no `/`).
/// When `bytes` ends with `/`, returns the total rune count so any match in `bytes` precedes it.
#[inline]
pub fn pathname_base_start_runes(bytes: &[u8], is_ascii: bool) -> u32 {
    let Some(slash_pos) = bytes.iter().rposition(|&b| b == b'/') else {
        return 0;
    };
    let runes = if is_ascii {
        slash_pos + 1
    } else {
        count_lossy_runes(&bytes[..=slash_pos])
    };
    runes.min(u32::MAX as usize) as u32
}
