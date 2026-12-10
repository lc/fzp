//! Unicode normalization, case folding, and character classification matching `fzf 0.70.0`.

use crate::domain::ScoreScheme;

use super::unicode_table::normalize_latin;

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

/// Normalizes Latin diacritic characters across Latin-1 Supplement, Latin Extended-A/B,
/// IPA Extensions, and Latin Extended Additional to their ASCII base letters, matching `fzf`.
#[inline]
pub const fn normalize_rune(c: char) -> char {
    normalize_latin(c)
}

/// Lowercases a single Unicode scalar value (taking the primary mapping when multi-char).
#[inline]
pub fn lowercase_char(c: char) -> char {
    if c.is_ascii() {
        c.to_ascii_lowercase()
    } else {
        c.to_lowercase().next().unwrap_or(c)
    }
}

/// Case-folds a single Unicode scalar value according to `case_sensitive`, without accent folding.
/// Used for compiling `Term::norm_chars` under `fzf`'s asymmetric Unicode normalization.
#[inline]
pub fn case_fold_char(c: char, case_sensitive: bool) -> char {
    if case_sensitive {
        c
    } else {
        lowercase_char(c)
    }
}

/// Case-folds and optionally accent-folds a text character according to `case_sensitive` and `literal`.
#[inline]
pub fn normalize_char_for_match(c: char, case_sensitive: bool, literal: bool) -> char {
    let folded = case_fold_char(c, case_sensitive);
    if literal {
        folded
    } else {
        normalize_rune(folded)
    }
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
#[path = "unicode_tests.rs"]
mod tests;
