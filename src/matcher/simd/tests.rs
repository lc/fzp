use super::scalar::{
    scalar_find_byte, scalar_find_byte_ci, scalar_find_delim_and_ascii, scalar_find_subslice,
    scalar_is_all_ascii, scalar_rfind_byte, scalar_rfind_byte_ci, scalar_rfind_subslice,
    scalar_subsequence_advance_ascii,
};
use super::*;

#[test]
fn simd_matches_scalar_all_lengths_and_alignments() {
    for len in 0..=100 {
        let mut buf = vec![b'x'; len];
        assert_eq!(is_all_ascii(&buf), scalar_is_all_ascii(&buf));
        assert_eq!(find_byte(&buf, b'a'), scalar_find_byte(&buf, b'a'));
        assert_eq!(find_byte_ci(&buf, b'a'), scalar_find_byte_ci(&buf, b'a'));
        assert_eq!(rfind_byte(&buf, b'a'), scalar_rfind_byte(&buf, b'a'));
        assert_eq!(rfind_byte_ci(&buf, b'a'), scalar_rfind_byte_ci(&buf, b'a'));

        for pos in 0..len {
            buf[pos] = 0x80;
            assert!(!is_all_ascii(&buf));
            assert_eq!(is_all_ascii(&buf), scalar_is_all_ascii(&buf));
            buf[pos] = 0xFF;
            assert!(!is_all_ascii(&buf));

            buf[pos] = b'a';
            assert_eq!(find_byte(&buf, b'a'), Some(pos));
            assert_eq!(find_byte(&buf, b'a'), scalar_find_byte(&buf, b'a'));
            assert_eq!(rfind_byte(&buf, b'a'), Some(pos));
            assert_eq!(rfind_byte(&buf, b'a'), scalar_rfind_byte(&buf, b'a'));
            assert_eq!(find_byte_ci(&buf, b'a'), Some(pos));
            assert_eq!(rfind_byte_ci(&buf, b'a'), Some(pos));

            buf[pos] = b'A';
            assert_eq!(find_byte(&buf, b'a'), None);
            assert_eq!(find_byte_ci(&buf, b'a'), Some(pos));
            assert_eq!(find_byte_ci(&buf, b'a'), scalar_find_byte_ci(&buf, b'a'));
            assert_eq!(rfind_byte_ci(&buf, b'a'), Some(pos));
            assert_eq!(rfind_byte_ci(&buf, b'a'), scalar_rfind_byte_ci(&buf, b'a'));

            buf[pos] = b'/';
            assert_eq!(find_byte_ci(&buf, b'/'), Some(pos));
            assert_eq!(rfind_byte_ci(&buf, b'/'), Some(pos));

            buf[pos] = b'z';
            for start in 0..len.min(16) {
                let sub = &buf[start..];
                assert_eq!(find_byte(sub, b'z'), scalar_find_byte(sub, b'z'));
                assert_eq!(rfind_byte(sub, b'z'), scalar_rfind_byte(sub, b'z'));
                assert_eq!(find_byte_ci(sub, b'z'), scalar_find_byte_ci(sub, b'z'));
                assert_eq!(rfind_byte_ci(sub, b'z'), scalar_rfind_byte_ci(sub, b'z'));
            }

            buf[pos] = b'x';
        }
    }
}

#[test]
fn ci_has_zero_false_positives_over_all_256_bytes() {
    let all_bytes: Vec<u8> = (0u8..=255).collect();
    for needle in 0u8..=255 {
        assert_eq!(
            find_byte_ci(&all_bytes, needle),
            scalar_find_byte_ci(&all_bytes, needle),
            "find_byte_ci mismatch for needle {needle:#x}"
        );
        assert_eq!(
            rfind_byte_ci(&all_bytes, needle),
            scalar_rfind_byte_ci(&all_bytes, needle),
            "rfind_byte_ci mismatch for needle {needle:#x}"
        );
    }
    let high_bytes: Vec<u8> = (0x80u8..=0xFF).collect();
    for letter in b'a'..=b'z' {
        assert_eq!(find_byte_ci(&high_bytes, letter), None);
        assert_eq!(rfind_byte_ci(&high_bytes, letter), None);
    }
}

#[test]
fn multiple_matches_find_and_rfind_exact_endpoints() {
    let mut buf = vec![b'.'; 97];
    buf[5] = b'K';
    buf[15] = b'k';
    buf[16] = b'K';
    buf[63] = b'k';
    buf[95] = b'K';
    assert_eq!(find_byte(&buf, b'k'), Some(15));
    assert_eq!(rfind_byte(&buf, b'k'), Some(63));
    assert_eq!(find_byte_ci(&buf, b'k'), Some(5));
    assert_eq!(rfind_byte_ci(&buf, b'k'), Some(95));
}

#[test]
fn subslice_and_subsequence_match_scalar() {
    let haystack = b"src/matcher/smith_waterman_FzfV2_Evaluator.rs";
    let needles: &[&[u8]] = &[
        b"",
        b"s",
        b"S",
        b"smith",
        b"SMITH",
        b"rs",
        b"RS",
        b"fzf",
        b"notfound",
        b"src/matcher/smith_waterman_FzfV2_Evaluator.rs",
        b"src/matcher/smith_waterman_FzfV2_Evaluator.rs!",
    ];
    for &n in needles {
        for cs in [true, false] {
            assert_eq!(
                find_subslice(haystack, n, cs),
                scalar_find_subslice(haystack, n, cs)
            );
            assert_eq!(
                rfind_subslice(haystack, n, cs),
                scalar_rfind_subslice(haystack, n, cs)
            );
            for start_k in 0..=n.len() {
                assert_eq!(
                    subsequence_advance_ascii(haystack, n, cs, start_k),
                    scalar_subsequence_advance_ascii(haystack, n, cs, start_k)
                );
            }
        }
    }
}

#[test]
fn find_delim_and_ascii_16_exhaustive_and_no_post_delim_taint() {
    for delim in [b'\n', b'\0', 0x7F, 0x80] {
        for len in 0..=100 {
            let fill = if delim == b'a' { b'b' } else { b'a' };
            let mut buf = vec![fill; len];
            assert_eq!(
                find_delim_and_ascii_16(&buf, delim),
                scalar_find_delim_and_ascii(&buf, delim)
            );

            for pos in 0..len {
                buf[pos] = delim;
                assert_eq!(
                    find_delim_and_ascii_16(&buf, delim),
                    scalar_find_delim_and_ascii(&buf, delim),
                    "clean delim mismatch delim={delim:#x} len={len} pos={pos}"
                );

                // Non-ASCII bytes after delim (even in the same 16-byte lane) must not taint is_ascii.
                if pos + 1 < len {
                    for &na in &[0x80u8, 0xC3, 0xFE, 0xFF] {
                        if na == delim {
                            continue;
                        }
                        buf[pos + 1] = na;
                        assert_eq!(
                            find_delim_and_ascii_16(&buf, delim),
                            (Some(pos), true),
                            "post-delim taint delim={delim:#x} len={len} pos={pos} na={na:#x}"
                        );
                    }
                    for x in &mut buf[pos + 1..] {
                        *x = 0xFF;
                    }
                    assert_eq!(
                        find_delim_and_ascii_16(&buf, delim),
                        scalar_find_delim_and_ascii(&buf, delim)
                    );
                    for x in &mut buf[pos + 1..] {
                        *x = fill;
                    }
                }

                // Non-ASCII bytes before delim must clear is_ascii.
                if pos > 0 {
                    for &na_pos in &[0usize, pos - 1, pos / 2] {
                        for &na in &[0x80u8, 0xFF] {
                            if na == delim {
                                continue;
                            }
                            buf[na_pos] = na;
                            assert_eq!(
                                find_delim_and_ascii_16(&buf, delim),
                                (Some(pos), false),
                                "pre-delim miss delim={delim:#x} len={len} pos={pos} na_pos={na_pos}"
                            );
                            buf[na_pos] = fill;
                        }
                    }
                }

                // 0x7F is the highest ASCII byte and must keep is_ascii true.
                if pos > 0 && delim != 0x7F {
                    buf[pos - 1] = 0x7F;
                    assert_eq!(
                        find_delim_and_ascii_16(&buf, delim),
                        scalar_find_delim_and_ascii(&buf, delim)
                    );
                    buf[pos - 1] = fill;
                }

                buf[pos] = fill;
            }
        }
    }
}

#[test]
fn find_byte_or_non_ascii_64_exhaustive_including_ci_without_non_ascii() {
    // Case-insensitive search with non-ASCII scanning disabled must match uppercase across >64B buffers.
    let hay = b"aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaZaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";
    assert_eq!(find_byte_or_non_ascii(hay, b'z', false, false), Some(36));
    assert_eq!(find_byte_or_non_ascii(hay, b'Z', false, false), Some(36));
    assert_eq!(find_byte_or_non_ascii(hay, b'z', true, false), None);
    assert_eq!(find_byte_or_non_ascii(hay, b'Z', true, false), Some(36));

    let ref_fn = |buf: &[u8], needle: u8, cs: bool, check_na: bool| -> Option<usize> {
        let ci = !cs && needle.is_ascii_alphabetic();
        let target = if ci {
            needle.to_ascii_lowercase()
        } else {
            needle
        };
        for (i, &b) in buf.iter().enumerate() {
            if check_na && b >= 0x80 {
                return Some(i);
            }
            if ci {
                if (b | 0x20) == target {
                    return Some(i);
                }
            } else if b == target {
                return Some(i);
            }
        }
        None
    };

    let needles = [b'z', b'Z', b'a', b'0', b'/', 0x00, 0x7F];
    let probes = [
        0x00u8, 0x20, b'z', b'Z', b'a', b'A', b'0', b'/', 0x7F, 0x80, 0xFF,
    ];

    for len in 0..=140 {
        let mut buf = vec![b'x'; len];
        for &needle in &needles {
            for cs in [false, true] {
                for check_na in [false, true] {
                    assert_eq!(
                        find_byte_or_non_ascii(&buf, needle, cs, check_na),
                        ref_fn(&buf, needle, cs, check_na)
                    );
                }
            }
        }
        for pos in 0..len {
            for &pb in &probes {
                buf[pos] = pb;
                for &needle in &[b'z', b'Z', 0x00, 0x7F] {
                    for cs in [false, true] {
                        for check_na in [false, true] {
                            assert_eq!(
                                find_byte_or_non_ascii(&buf, needle, cs, check_na),
                                ref_fn(&buf, needle, cs, check_na),
                                "mismatch len={len} pos={pos} pb={pb:#x} needle={needle:#x} cs={cs} na={check_na}"
                            );
                        }
                    }
                }
            }
            buf[pos] = b'x';
        }
    }

    // Earliest-lane ordering when both non-ASCII and needle hit in adjacent lanes.
    for len in [64usize, 65, 128, 129, 192] {
        for pos in [0, 15, 16, 31, 32, 47, 48, 63] {
            if pos + 1 >= len {
                continue;
            }
            let mut buf = vec![b'x'; len];
            buf[pos] = 0x80;
            buf[pos + 1] = b'Z';
            assert_eq!(find_byte_or_non_ascii(&buf, b'z', false, true), Some(pos));
            buf[pos] = b'Z';
            buf[pos + 1] = 0x80;
            assert_eq!(find_byte_or_non_ascii(&buf, b'z', false, true), Some(pos));
        }
    }
}

#[test]
fn trimmed_char_len_ascii_hint_matches_trimmed_char_len() {
    let cases: &[&[u8]] = &[
        b"",
        b"   ",
        b"\t\r\n ",
        b"src/main.rs",
        b"  src/main.rs  ",
        b"\tsrc/main.rs\n",
        b"\x0bfoo",
        b"foo\x0b",
        b"\x0b \t\x0b",
        "\x0bfoö".as_bytes(),
        "src/café/résumé.rs".as_bytes(),
        "  café  ".as_bytes(),
    ];
    for &c in cases {
        let ascii = is_all_ascii(c);
        assert_eq!(trimmed_char_len_ascii_hint(c, ascii), trimmed_char_len(c));
        assert_eq!(trimmed_char_len_ascii_hint(c, false), trimmed_char_len(c));
    }

    assert_eq!(trimmed_char_len(b"\x0bfoo"), 3);
    assert_eq!(trimmed_char_len("\x0bfoö".as_bytes()), 3);
    assert_eq!(trimmed_char_len(b"foo\x0b"), 3);
    assert_eq!(trimmed_char_len(b"\x0b \t\x0b"), 0);
    assert_eq!(trimmed_char_len_ascii_hint(b"\x0bfoo", true), 3);
    assert_eq!(trimmed_char_len_ascii_hint("\x0bfoö".as_bytes(), false), 3);
}
