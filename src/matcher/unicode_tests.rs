use super::*;

#[test]
fn normalize_latin_diacritics_across_all_blocks() {
    // Latin-1 Supplement
    assert_eq!(normalize_rune('é'), 'e');
    assert_eq!(normalize_rune('É'), 'E');
    assert_eq!(normalize_rune('ü'), 'u');
    assert_eq!(normalize_rune('Ü'), 'U');
    assert_eq!(normalize_rune('ñ'), 'n');
    assert_eq!(normalize_rune('ç'), 'c');
    assert_eq!(normalize_rune('ø'), 'o');
    assert_eq!(normalize_rune('ß'), 's');
    // Ð / ð and ligatures remain unmapped (matching fzf 0.70.0)
    assert_eq!(normalize_rune('Ð'), 'Ð');
    assert_eq!(normalize_rune('ð'), 'ð');
    assert_eq!(normalize_rune('Æ'), 'Æ');
    assert_eq!(normalize_rune('æ'), 'æ');

    // Latin Extended-A
    assert_eq!(normalize_rune('ł'), 'l');
    assert_eq!(normalize_rune('Ł'), 'L');
    assert_eq!(normalize_rune('İ'), 'I');
    assert_eq!(normalize_rune('ı'), 'i');
    assert_eq!(normalize_rune('ž'), 'z');
    assert_eq!(normalize_rune('Ž'), 'Z');
    assert_eq!(normalize_rune('ſ'), 's');

    // Latin Extended-B (Romanian, Pinyin, Vietnamese horn vowels)
    assert_eq!(normalize_rune('ș'), 's');
    assert_eq!(normalize_rune('Ș'), 'S');
    assert_eq!(normalize_rune('ț'), 't');
    assert_eq!(normalize_rune('Ț'), 'T');
    assert_eq!(normalize_rune('ǎ'), 'a');
    assert_eq!(normalize_rune('ǒ'), 'o');
    assert_eq!(normalize_rune('ơ'), 'o');
    assert_eq!(normalize_rune('Ơ'), 'O');
    assert_eq!(normalize_rune('ư'), 'u');
    assert_eq!(normalize_rune('Ư'), 'U');

    // Latin Extended Additional (Vietnamese stacked diacritics)
    assert_eq!(normalize_rune('ệ'), 'e');
    assert_eq!(normalize_rune('Ệ'), 'E');
    assert_eq!(normalize_rune('ộ'), 'o');
    assert_eq!(normalize_rune('Ộ'), 'O');
    assert_eq!(normalize_rune('ạ'), 'a');
    assert_eq!(normalize_rune('ắ'), 'a');
    assert_eq!(normalize_rune('ấ'), 'a');
    assert_eq!(normalize_rune('ề'), 'e');

    // Non-Latin and ASCII passthrough
    assert_eq!(normalize_rune('a'), 'a');
    assert_eq!(normalize_rune('漢'), '漢');
}

#[test]
fn normalize_commutes_with_lowercase_for_every_mapped_entry() {
    for cp in (0x00C0..=0x02AF).chain(0x1E00..=0x1EFF) {
        if let Some(c) = char::from_u32(cp) {
            let folded = normalize_rune(c);
            if folded != c {
                assert!(
                    folded.is_ascii_alphabetic(),
                    "mapped U+{cp:04X} ({c}) to non-letter {folded:?}"
                );
                let lo = lowercase_char(c);
                assert_eq!(
                    normalize_rune(lo),
                    folded.to_ascii_lowercase(),
                    "case commutation failed for U+{cp:04X} ({c})"
                );
            }
        }
    }
}

#[test]
fn char_class_schemes() {
    assert_eq!(
        char_class_unicode('/', ScoreScheme::Default),
        CharClass::Delimiter
    );
    assert_eq!(
        char_class_unicode(':', ScoreScheme::Default),
        CharClass::Delimiter
    );
    assert_eq!(
        char_class_unicode('/', ScoreScheme::Path),
        CharClass::Delimiter
    );
    assert_eq!(
        char_class_unicode(':', ScoreScheme::Path),
        CharClass::NonWord
    );
    assert_eq!(
        char_class_unicode('/', ScoreScheme::History),
        CharClass::NonWord
    );
    assert_eq!(
        char_class_unicode('\x0b', ScoreScheme::Default),
        CharClass::White
    );
    assert_eq!(
        char_class_unicode('é', ScoreScheme::Default),
        CharClass::Lower
    );
    assert_eq!(
        char_class_unicode('É', ScoreScheme::Default),
        CharClass::Upper
    );
    assert_eq!(
        char_class_unicode('漢', ScoreScheme::Default),
        CharClass::Letter
    );
    assert_eq!(
        char_class_unicode('٣', ScoreScheme::Default),
        CharClass::Number
    );
    assert_eq!(
        char_class_unicode('\u{00A0}', ScoreScheme::Default),
        CharClass::White
    );
}
