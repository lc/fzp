//! Unicode normalization and character classification matching `fzf`.
//!
//! Covers Latin-1 Supplement (`U+00C0..=U+00FF`) and Latin Extended-A (`U+0100..=U+017F`)
//! diacritic folding verified against `fzf`, plus Unicode `CharClass` classification.

use crate::domain::ScoreScheme;

/// Character classes used by `fzf` V2 bonus scoring.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
#[repr(u8)]
pub enum CharClass {
    White = 0,
    NonWord = 1,
    Delimiter = 2,
    Lower = 3,
    Upper = 4,
    Letter = 5,
    Number = 6,
}

/// Normalizes Latin diacritic characters in Latin-1 Supplement (`U+00C0..=U+00FF`)
/// and Latin Extended-A (`U+0100..=U+017F`) to their ASCII base letters, matching `fzf`.
///
/// Preserves ASCII case for uppercase vs lowercase Latin characters so both
/// case-sensitive and case-insensitive matching behave consistently.
#[inline]
pub fn normalize_rune(c: char) -> char {
    let cp = c as u32;
    if !(0x00C0..=0x017F).contains(&cp) {
        return c;
    }
    match cp {
        // Latin-1 Supplement (U+00C0..=U+00FF)
        0x00C0..=0x00C5 => 'A', // À Á Â Ã Ä Å
        0x00C7 => 'C',          // Ç
        0x00C8..=0x00CB => 'E', // È É Ê Ë
        0x00CC..=0x00CF => 'I', // Ì Í Î Ï
        0x00D1 => 'N',          // Ñ
        0x00D2..=0x00D6 => 'O', // Ò Ó Ô Õ Ö
        0x00D8 => 'O',          // Ø
        0x00D9..=0x00DC => 'U', // Ù Ú Û Ü
        0x00DD => 'Y',          // Ý
        0x00DF => 's',          // ß
        0x00E0..=0x00E5 => 'a', // à á â ã ä å
        0x00E7 => 'c',          // ç
        0x00E8..=0x00EB => 'e', // è é ê ë
        0x00EC..=0x00EF => 'i', // ì í î ï
        0x00F1 => 'n',          // ñ
        0x00F2..=0x00F6 => 'o', // ò ó ô õ ö
        0x00F8 => 'o',          // ø
        0x00F9..=0x00FC => 'u', // ù ú û ü
        0x00FD | 0x00FF => 'y', // ý ÿ

        // Latin Extended-A (U+0100..=U+017F)
        0x0100 | 0x0102 | 0x0104 => 'A',                   // Ā Ă Ą
        0x0101 | 0x0103 | 0x0105 => 'a',                   // ā ă ą
        0x0106 | 0x0108 | 0x010A | 0x010C => 'C',          // Ć Ĉ Ċ Č
        0x0107 | 0x0109 | 0x010B | 0x010D => 'c',          // ć ĉ ċ č
        0x010E | 0x0110 => 'D',                            // Ď Đ
        0x010F | 0x0111 => 'd',                            // ď đ
        0x0112 | 0x0114 | 0x0116 | 0x0118 | 0x011A => 'E', // Ē Ĕ Ė Ę Ě
        0x0113 | 0x0115 | 0x0117 | 0x0119 | 0x011B => 'e', // ē ĕ ė ę ě
        0x011C | 0x011E | 0x0120 | 0x0122 => 'G',          // Ĝ Ğ Ġ Ģ
        0x011D | 0x011F | 0x0121 | 0x0123 => 'g',          // ĝ ğ ġ ģ
        0x0124 | 0x0126 => 'H',                            // Ĥ Ħ
        0x0125 | 0x0127 => 'h',                            // ĥ ħ
        0x0128 | 0x012A | 0x012C | 0x012E | 0x0130 => 'I', // Ĩ Ī Ĭ Į İ
        0x0129 | 0x012B | 0x012D | 0x012F | 0x0131 => 'i', // ĩ ī ĭ į ı
        0x0134 => 'J',                                     // Ĵ
        0x0135 => 'j',                                     // ĵ
        0x0136 => 'K',                                     // Ķ
        0x0137 => 'k',                                     // ķ
        0x0139 | 0x013B | 0x013D | 0x013F | 0x0141 => 'L', // Ĺ Ļ Ľ Ŀ Ł
        0x013A | 0x013C | 0x013E | 0x0140 | 0x0142 => 'l', // ĺ ļ ľ ŀ ł
        0x0143 | 0x0145 | 0x0147 => 'N',                   // Ń Ņ Ň
        0x0144 | 0x0146 | 0x0148 => 'n',                   // ń ņ ň
        0x014C | 0x014E | 0x0150 => 'O',                   // Ō Ŏ Ő
        0x014D | 0x014F | 0x0151 => 'o',                   // ō ŏ ő
        0x0154 | 0x0156 | 0x0158 => 'R',                   // Ŕ Ŗ Ř
        0x0155 | 0x0157 | 0x0159 => 'r',                   // ŕ ŗ ř
        0x015A | 0x015C | 0x015E | 0x0160 => 'S',          // Ś Ŝ Ş Š
        0x015B | 0x015D | 0x015F | 0x0161 | 0x017F => 's', // ś ŝ ş š ſ
        0x0162 | 0x0164 | 0x0166 => 'T',                   // Ţ Ť Ŧ
        0x0163 | 0x0165 | 0x0167 => 't',                   // ţ ť ŧ
        0x0168 | 0x016A | 0x016C | 0x016E | 0x0170 | 0x0172 => 'U', // Ũ Ū Ŭ Ů Ű Ų
        0x0169 | 0x016B | 0x016D | 0x016F | 0x0171 | 0x0173 => 'u', // ũ ū ŭ ů ű ų
        0x0174 => 'W',                                     // Ŵ
        0x0175 => 'w',                                     // ŵ
        0x0176 | 0x0178 => 'Y',                            // Ŷ Ÿ
        0x0177 => 'y',                                     // ŷ
        0x0179 | 0x017B | 0x017D => 'Z',                   // Ź Ż Ž
        0x017A | 0x017C | 0x017E => 'z',                   // ź ż ž

        _ => c,
    }
}

/// Normalizes a single Unicode character for matching according to `case_sensitive` and `literal`.
#[inline]
pub fn normalize_char_for_match(mut c: char, case_sensitive: bool, literal: bool) -> char {
    if !literal {
        c = normalize_rune(c);
    }
    if !case_sensitive {
        if c.is_ascii() {
            c = c.to_ascii_lowercase();
        } else if let Some(lo) = c.to_lowercase().next() {
            c = lo;
        }
    }
    c
}

/// Classifies an ASCII byte according to `scheme`.
#[inline]
pub const fn char_class_ascii(b: u8, scheme: ScoreScheme) -> CharClass {
    match b {
        b'a'..=b'z' => CharClass::Lower,
        b'A'..=b'Z' => CharClass::Upper,
        b'0'..=b'9' => CharClass::Number,
        b' ' | b'\t' | b'\n' | b'\r' | 0x0B | 0x0C => CharClass::White,
        b'/' => match scheme {
            ScoreScheme::Default | ScoreScheme::Path => CharClass::Delimiter,
            ScoreScheme::History => CharClass::NonWord,
        },
        b':' | b';' | b'|' | b',' => match scheme {
            ScoreScheme::Default => CharClass::Delimiter,
            ScoreScheme::Path | ScoreScheme::History => CharClass::NonWord,
        },
        _ => CharClass::NonWord,
    }
}

/// Classifies any Unicode scalar value according to `scheme` (matching `fzf`).
#[inline]
pub fn char_class_unicode(c: char, scheme: ScoreScheme) -> CharClass {
    if c.is_ascii() {
        return char_class_ascii(c as u8, scheme);
    }
    if c.is_lowercase() {
        CharClass::Lower
    } else if c.is_uppercase() {
        CharClass::Upper
    } else if c.is_numeric() {
        CharClass::Number
    } else if c.is_alphabetic() {
        CharClass::Letter
    } else if c.is_whitespace() {
        CharClass::White
    } else {
        CharClass::NonWord
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn normalize_latin_diacritics() {
        assert_eq!(normalize_rune('é'), 'e');
        assert_eq!(normalize_rune('É'), 'E');
        assert_eq!(normalize_rune('ü'), 'u');
        assert_eq!(normalize_rune('Ü'), 'U');
        assert_eq!(normalize_rune('ñ'), 'n');
        assert_eq!(normalize_rune('ç'), 'c');
        assert_eq!(normalize_rune('ø'), 'o');
        assert_eq!(normalize_rune('ß'), 's');
        assert_eq!(normalize_rune('ł'), 'l');
        assert_eq!(normalize_rune('Ł'), 'L');
        assert_eq!(normalize_rune('İ'), 'I');
        assert_eq!(normalize_rune('ı'), 'i');
        assert_eq!(normalize_rune('ž'), 'z');
        assert_eq!(normalize_rune('Ž'), 'Z');
        assert_eq!(normalize_rune('ſ'), 's');
        assert_eq!(normalize_rune('Æ'), 'Æ');
        assert_eq!(normalize_rune('a'), 'a');
        assert_eq!(normalize_rune('漢'), '漢');
    }

    #[test]
    fn char_class_schemes() {
        assert_eq!(char_class_unicode('/', ScoreScheme::Default), CharClass::Delimiter);
        assert_eq!(char_class_unicode(':', ScoreScheme::Default), CharClass::Delimiter);
        assert_eq!(char_class_unicode('/', ScoreScheme::Path), CharClass::Delimiter);
        assert_eq!(char_class_unicode(':', ScoreScheme::Path), CharClass::NonWord);
        assert_eq!(char_class_unicode('/', ScoreScheme::History), CharClass::NonWord);
        assert_eq!(char_class_unicode('é', ScoreScheme::Default), CharClass::Lower);
        assert_eq!(char_class_unicode('É', ScoreScheme::Default), CharClass::Upper);
        assert_eq!(char_class_unicode('漢', ScoreScheme::Default), CharClass::Letter);
        assert_eq!(char_class_unicode('٣', ScoreScheme::Default), CharClass::Number);
        assert_eq!(char_class_unicode('\u{00A0}', ScoreScheme::Default), CharClass::White);
    }
}
