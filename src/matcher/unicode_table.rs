//! Dense Latin diacritic folding tables matching `fzf 0.70.0`.
//!
//! Covers Latin-1 Supplement (`U+00C0..=U+00FF`), Latin Extended-A (`U+0100..=U+017F`),
//! Latin Extended-B (`U+0180..=U+024F`), IPA Extensions (`U+0250..=U+02AF`), and
//! Latin Extended Additional (`U+1E00..=U+1EFF`). Preserves ASCII case so both
//! case-sensitive and case-insensitive matching share one table, and guarantees
//! `normalize_latin(lowercase(c)) == lowercase(normalize_latin(c))` for every mapped entry.
//! Keeps `ß -> 's'` and leaves `Ð`/`ð` (`U+00D0`/`U+00F0`) and ligatures (`Æ`, `Œ`) unmapped.

const LATIN_00C0_02AF: [u8; 496] = [
    // U+00C0..=U+00CF
    b'A', b'A', b'A', b'A', b'A', b'A', 0, b'C', b'E', b'E', b'E', b'E', b'I', b'I', b'I', b'I',
    // U+00D0..=U+00DF
    0, b'N', b'O', b'O', b'O', b'O', b'O', 0, b'O', b'U', b'U', b'U', b'U', b'Y', 0, b's',
    // U+00E0..=U+00EF
    b'a', b'a', b'a', b'a', b'a', b'a', 0, b'c', b'e', b'e', b'e', b'e', b'i', b'i', b'i', b'i',
    // U+00F0..=U+00FF
    0, b'n', b'o', b'o', b'o', b'o', b'o', 0, b'o', b'u', b'u', b'u', b'u', b'y', 0, b'y',
    // U+0100..=U+010F
    b'A', b'a', b'A', b'a', b'A', b'a', b'C', b'c', b'C', b'c', b'C', b'c', b'C', b'c', b'D', b'd',
    // U+0110..=U+011F
    b'D', b'd', b'E', b'e', b'E', b'e', b'E', b'e', b'E', b'e', b'E', b'e', b'G', b'g', b'G', b'g',
    // U+0120..=U+012F
    b'G', b'g', b'G', b'g', b'H', b'h', b'H', b'h', b'I', b'i', b'I', b'i', b'I', b'i', b'I', b'i',
    // U+0130..=U+013F
    b'I', b'i', 0, 0, b'J', b'j', b'K', b'k', 0, b'L', b'l', b'L', b'l', b'L', b'l', b'L',
    // U+0140..=U+014F
    b'l', b'L', b'l', b'N', b'n', b'N', b'n', b'N', b'n', 0, 0, 0, b'O', b'o', b'O', b'o',
    // U+0150..=U+015F
    b'O', b'o', 0, 0, b'R', b'r', b'R', b'r', b'R', b'r', b'S', b's', b'S', b's', b'S', b's',
    // U+0160..=U+016F
    b'S', b's', b'T', b't', b'T', b't', b'T', b't', b'U', b'u', b'U', b'u', b'U', b'u', b'U', b'u',
    // U+0170..=U+017F
    b'U', b'u', b'U', b'u', b'W', b'w', b'Y', b'y', b'Y', b'Z', b'z', b'Z', b'z', b'Z', b'z', b's',
    // U+0180..=U+018F
    b'b', b'B', b'B', b'b', 0, 0, b'O', b'C', b'c', b'D', b'D', b'D', b'd', 0, b'E', 0,
    // U+0190..=U+019F
    b'E', b'F', b'f', b'G', 0, 0, 0, b'I', b'K', b'k', b'l', 0, b'M', b'N', b'n', b'O',
    // U+01A0..=U+01AF
    b'O', b'o', 0, 0, b'P', b'p', 0, 0, 0, 0, 0, b't', b'T', b't', b'T', b'U',
    // U+01B0..=U+01BF
    b'u', 0, b'V', b'Y', b'y', b'Z', b'z', 0, 0, 0, 0, 0, 0, 0, 0, 0,
    // U+01C0..=U+01CF
    0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, b'A', b'a', b'I',
    // U+01D0..=U+01DF
    b'i', b'O', b'o', b'U', b'u', 0, 0, 0, 0, 0, 0, 0, 0, b'e', 0, 0,
    // U+01E0..=U+01EF
    0, 0, 0, 0, b'G', b'g', b'G', b'g', b'K', b'k', b'O', b'o', 0, 0, 0, 0,
    // U+01F0..=U+01FF
    b'j', 0, 0, 0, b'G', b'g', 0, 0, b'N', b'n', 0, 0, 0, 0, 0, 0,
    // U+0200..=U+020F
    b'A', b'a', b'A', b'a', b'E', b'e', b'E', b'e', b'I', b'i', b'I', b'i', b'O', b'o', b'O', b'o',
    // U+0210..=U+021F
    b'R', b'r', b'R', b'r', b'U', b'u', b'U', b'u', b'S', b's', b'T', b't', 0, 0, b'H', b'h',
    // U+0220..=U+022F
    b'N', b'd', 0, 0, b'Z', b'z', b'A', b'a', b'E', b'e', 0, 0, 0, 0, b'O', b'o',
    // U+0230..=U+023F
    0, 0, b'Y', b'y', b'l', b'n', b't', b'j', 0, 0, 0, b'C', b'c', b'L', 0, b's',
    // U+0240..=U+024F
    b'z', 0, 0, b'B', b'U', b'V', b'E', b'e', b'J', b'j', b'Q', b'q', b'R', b'r', b'Y', b'y',
    // U+0250..=U+025F
    b'a', b'a', 0, b'b', b'o', b'c', b'd', b'd', b'e', 0, 0, b'e', b'e', b'e', b'e', b'j',
    // U+0260..=U+026F
    b'g', b'g', 0, 0, 0, b'h', b'h', 0, b'i', 0, 0, b'l', b'l', b'l', 0, b'm',
    // U+0270..=U+027F
    b'm', b'm', b'n', b'n', 0, b'o', 0, 0, 0, b'r', b'r', b'r', b'r', b'r', b'r', b'r',
    // U+0280..=U+028F
    0, 0, b's', 0, 0, 0, 0, b't', b't', b'u', 0, b'v', b'v', b'w', b'y', 0,
    // U+0290..=U+029F
    b'z', b'z', 0, 0, 0, 0, 0, b'c', 0, 0, b'e', 0, 0, b'j', b'k', 0,
    // U+02A0..=U+02AF
    b'q', 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, b'h', 0,
];

const LATIN_1E00_1EFF: [u8; 256] = [
    // U+1E00..=U+1E0F
    b'A', b'a', b'B', b'b', b'B', b'b', b'B', b'b', 0, 0, b'D', b'd', b'D', b'd', b'D', b'd',
    // U+1E10..=U+1E1F
    b'D', b'd', b'D', b'd', 0, 0, 0, 0, b'E', b'e', b'E', b'e', 0, 0, b'F', b'f',
    // U+1E20..=U+1E2F
    b'G', b'g', b'H', b'h', b'H', b'h', b'H', b'h', b'H', b'h', b'H', b'h', b'I', b'i', 0, 0,
    // U+1E30..=U+1E3F
    b'K', b'k', b'K', b'k', b'K', b'k', b'L', b'l', 0, 0, b'L', b'l', b'L', b'l', b'M', b'm',
    // U+1E40..=U+1E4F
    b'M', b'm', b'M', b'm', b'N', b'n', b'N', b'n', b'N', b'n', b'N', b'n', 0, 0, 0, 0,
    // U+1E50..=U+1E5F
    0, 0, 0, 0, b'P', b'p', b'P', b'p', b'R', b'r', b'R', b'r', 0, 0, b'R', b'r',
    // U+1E60..=U+1E6F
    b'S', b's', b'S', b's', 0, 0, 0, 0, 0, 0, b'T', b't', b'T', b't', b'T', b't',
    // U+1E70..=U+1E7F
    b'T', b't', b'U', b'u', b'U', b'u', b'U', b'u', 0, 0, 0, 0, b'V', b'v', b'V', b'v',
    // U+1E80..=U+1E8F
    b'W', b'w', b'W', b'w', b'W', b'w', b'W', b'w', b'W', b'w', b'X', b'x', b'X', b'x', b'Y', b'y',
    // U+1E90..=U+1E9F
    b'Z', b'z', b'Z', b'z', b'Z', b'z', b'h', b't', b'w', b'y', b'a', b's', 0, 0, b'S', 0,
    // U+1EA0..=U+1EAF
    b'A', b'a', b'A', b'a', b'A', b'a', b'A', b'a', b'A', b'a', b'A', b'a', b'A', b'a', b'A', b'a',
    // U+1EB0..=U+1EBF
    b'A', b'a', b'A', b'a', b'A', b'a', b'A', b'a', b'E', b'e', b'E', b'e', b'E', b'e', b'E', b'e',
    // U+1EC0..=U+1ECF
    b'E', b'e', b'E', b'e', b'E', b'e', b'E', b'e', b'I', b'i', b'I', b'i', b'O', b'o', b'O', b'o',
    // U+1ED0..=U+1EDF
    b'O', b'o', b'O', b'o', b'O', b'o', b'O', b'o', b'O', b'o', b'O', b'o', b'O', b'o', b'O', b'o',
    // U+1EE0..=U+1EEF
    b'O', b'o', b'O', b'o', b'U', b'u', b'U', b'u', b'U', b'u', b'U', b'u', b'U', b'u', b'U', b'u',
    // U+1EF0..=U+1EFF
    b'U', b'u', b'Y', b'y', b'Y', b'y', b'Y', b'y', b'Y', b'y', 0, 0, 0, 0, 0, 0,
];

/// Folds a Latin diacritic character in the `fzf 0.70.0` Latin ranges to its ASCII base letter,
/// returning `c` unchanged if unmapped.
#[inline]
pub(crate) const fn normalize_latin(c: char) -> char {
    let cp = c as u32;
    let folded = match cp {
        0x00C0..=0x02AF => LATIN_00C0_02AF[(cp - 0x00C0) as usize],
        0x1E00..=0x1EFF => LATIN_1E00_1EFF[(cp - 0x1E00) as usize],
        _ => 0,
    };
    if folded != 0 {
        folded as char
    } else {
        c
    }
}
