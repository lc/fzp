use std::borrow::Cow;

use crate::domain::{FieldDelimiter, FieldRange};

use super::ansi::display_width::{WIDE_RANGES, ZERO_WIDTH_RANGES};
use super::ansi::{
    ansi_escape_len, char_display_width, rendered_char_width, str_display_width, strip_ansi_cow,
    strip_ansi_into, write_ansi_highlighted_line, AnsiColor, SgrState,
};
use super::ansi_fields::apply_with_nth_ansi_into;

fn field_idx(n: i32) -> FieldRange {
    FieldRange {
        begin: Some(n),
        end: Some(n),
    }
}

#[test]
fn strip_ansi_cow_borrows_without_alloc_when_no_escape() {
    let short = b"plain text";
    let res_short = strip_ansi_cow(short);
    assert!(matches!(res_short, Cow::Borrowed(_)));
    assert_eq!(res_short.as_ptr(), short.as_ptr());

    // Exercise SIMD >= 16-byte path.
    let long = b"src/pipeline/interactive/render_without_any_ansi_escape_sequences.rs";
    let res_long = strip_ansi_cow(long);
    assert!(matches!(res_long, Cow::Borrowed(_)));
    assert_eq!(res_long.as_ptr(), long.as_ptr());
}

#[test]
fn strip_ansi_into_reuses_scratch_and_borrows_plain() {
    let mut scratch = b"stale".to_vec();
    let plain = b"no_escapes_here_at_all_1234567890";
    let out_plain = strip_ansi_into(plain, &mut scratch);
    assert_eq!(out_plain.as_ptr(), plain.as_ptr());
    assert_eq!(scratch, b"stale");

    let colored = b"\x1b[1;31mhello\x1b[0m \x1b[38;5;208mworld\x1b[m";
    let out_colored = strip_ansi_into(colored, &mut scratch);
    assert_eq!(out_colored, b"hello world");
    assert_eq!(scratch, b"hello world");
}

#[test]
fn strip_ansi_handles_csi_osc_charset_two_byte_and_truncated_sequences() {
    // CSI SGR, cursor move, private mode, intermediate byte.
    assert_eq!(
        strip_ansi_cow(b"\x1b[31mred\x1b[2K\x1b[?25h\x1b[1 qok\x1b[0m").as_ref(),
        b"redok"
    );
    // OSC terminated by BEL (0x07) and ST (ESC \).
    assert_eq!(
        strip_ansi_cow(b"\x1b]8;;https://example.com\x07click\x1b]8;;\x07").as_ref(),
        b"click"
    );
    assert_eq!(
        strip_ansi_cow(b"\x1b]0;title\x1b\\body\x1b]8;;\x1b\\").as_ref(),
        b"body"
    );
    // Unterminated OSC safely stops at EOF.
    assert_eq!(strip_ansi_cow(b"pre\x1b]0;unterminated").as_ref(), b"pre");
    // Charset designations and 2-byte ESC sequences.
    assert_eq!(
        strip_ansi_cow(b"\x1b(Bhello\x1b)0\x1bMworld\x1bD").as_ref(),
        b"helloworld"
    );
    // Truncated sequences at EOF and stray double ESC.
    assert_eq!(strip_ansi_cow(b"abc\x1b").as_ref(), b"abc");
    assert_eq!(strip_ansi_cow(b"abc\x1b[").as_ref(), b"abc");
    assert_eq!(strip_ansi_cow(b"abc\x1b[38;5").as_ref(), b"abc");
    assert_eq!(strip_ansi_cow(b"abc\x1b(").as_ref(), b"abc");
    assert_eq!(strip_ansi_cow(b"\x1b\x1b[31mhi\x1b[0m").as_ref(), b"hi");
}

#[test]
fn ansi_escape_len_reports_sequence_lengths_and_zero_for_plain_bytes() {
    assert_eq!(ansi_escape_len(b""), 0);
    assert_eq!(ansi_escape_len(b"plain"), 0);
    assert_eq!(ansi_escape_len(b"\x1b[1;31mrest"), 7);
    assert_eq!(ansi_escape_len(b"\x1b]8;;https://example.com\x07link"), 25);
    assert_eq!(ansi_escape_len(b"\x1b]0;title\x1b\\body"), 11);
    assert_eq!(ansi_escape_len(b"\x1b(Brest"), 3);
    assert_eq!(ansi_escape_len(b"\x1bMrest"), 2);
    assert_eq!(ansi_escape_len(b"\x1b"), 1);
}

#[test]
fn write_ansi_highlighted_line_restores_sgr_and_cursor_bg() {
    // Non-cursor row: exiting highlight restores active red SGR.
    let raw = b"\x1b[31mfoo\x1b[0m";
    let mut buf = Vec::new();
    let cols = write_ansi_highlighted_line(&mut buf, raw, &[1], 20, false, false);
    assert_eq!(cols, 3);
    assert_eq!(buf, b"\x1b[31mf\x1b[1;32mo\x1b[0m\x1b[31mo\x1b[0m");

    // Cursor row: exiting highlight restores cursor bg and original red SGR;
    // embedded `\x1b[0m` restores cursor bg.
    buf.clear();
    let cols = write_ansi_highlighted_line(&mut buf, raw, &[1], 20, false, true);
    assert_eq!(cols, 3);
    assert_eq!(
        buf,
        b"\x1b[31mf\x1b[1;32mo\x1b[0m\x1b[48;5;236m\x1b[31mo\x1b[0m\x1b[48;5;236m"
    );

    // SGR transition inside a highlighted span supersedes prior foreground color.
    let multi_sgr = b"\x1b[31mfo\x1b[34mobar\x1b[0m";
    buf.clear();
    let cols = write_ansi_highlighted_line(&mut buf, multi_sgr, &[1, 2], 20, false, false);
    assert_eq!(cols, 6);
    assert_eq!(buf, b"\x1b[31mf\x1b[1;32moo\x1b[0m\x1b[34mbar\x1b[0m");

    // Leading reset combined with color (`\x1b[0;34m`) preserves cursor bg.
    let combined_reset = b"\x1b[0;34mhi";
    buf.clear();
    let cols = write_ansi_highlighted_line(&mut buf, combined_reset, &[0], 20, false, true);
    assert_eq!(cols, 2);
    assert_eq!(
        buf,
        b"\x1b[0m\x1b[48;5;236m\x1b[34m\x1b[1;32mh\x1b[0m\x1b[48;5;236m\x1b[34mi"
    );

    // 256-color index 0 (`\x1b[38;5;0m`) must not be mistaken for SGR reset.
    let color256_zero = b"\x1b[38;5;0mab";
    buf.clear();
    let cols = write_ansi_highlighted_line(&mut buf, color256_zero, &[0], 20, false, false);
    assert_eq!(cols, 2);
    assert_eq!(buf, b"\x1b[38;5;0m\x1b[1;32ma\x1b[0m\x1b[38;5;0mb");
}

#[test]
fn sgr_state_handles_embedded_trailing_resets_default_bg_fg_and_many_truecolor_transitions() {
    let mut buf = Vec::new();

    // Embedded reset (`\x1b[31;0;32m`) clears red, preserves cursor bg, and applies green.
    write_ansi_highlighted_line(&mut buf, b"\x1b[31;0;32mab", &[0], 20, false, true);
    assert_eq!(
        buf,
        b"\x1b[0m\x1b[48;5;236m\x1b[32m\x1b[1;32ma\x1b[0m\x1b[48;5;236m\x1b[32mb"
    );

    // Trailing empty param (`\x1b[31;m`) and trailing zero (`\x1b[31;0m`, `\x1b[0;31;0m`, `\x1b[m`)
    // clear active attributes and re-emit cursor bg.
    for seq in [
        b"\x1b[31;mab".as_slice(),
        b"\x1b[31;0mab".as_slice(),
        b"\x1b[0;31;0mab".as_slice(),
        b"\x1b[mab".as_slice(),
    ] {
        buf.clear();
        write_ansi_highlighted_line(&mut buf, seq, &[0], 20, false, true);
        assert_eq!(
            buf,
            b"\x1b[0m\x1b[48;5;236m\x1b[1;32ma\x1b[0m\x1b[48;5;236mb",
            "unexpected output for reset sequence {:?}",
            String::from_utf8_lossy(seq)
        );
    }

    // `\x1b[49m` (default background) immediately restores cursor bg while keeping foreground.
    buf.clear();
    write_ansi_highlighted_line(&mut buf, b"\x1b[31;44ma\x1b[49mb", &[], 20, false, true);
    assert_eq!(buf, b"\x1b[31;44ma\x1b[49m\x1b[48;5;236mb");

    // `\x1b[49m` inside a highlighted span drops the old background upon highlight exit.
    buf.clear();
    write_ansi_highlighted_line(&mut buf, b"\x1b[31;44ma\x1b[49mb", &[0], 20, false, true);
    assert_eq!(buf, b"\x1b[31;44m\x1b[1;32ma\x1b[0m\x1b[48;5;236m\x1b[31mb");

    // `\x1b[39m` clears foreground without disturbing cursor bg.
    buf.clear();
    write_ansi_highlighted_line(&mut buf, b"\x1b[31ma\x1b[39mbc", &[1], 20, false, true);
    assert_eq!(buf, b"\x1b[31ma\x1b[39m\x1b[1;32mb\x1b[0m\x1b[48;5;236mc");

    // 25 chained truecolor transitions without reset replay only the exact final RGB color.
    let mut long_truecolor = Vec::new();
    for step in 1u8..=25 {
        let seq = format!("\x1b[38;2;{};{};{}m", step, step * 2, step * 3);
        long_truecolor.extend_from_slice(seq.as_bytes());
    }
    long_truecolor.extend_from_slice(b"xy");
    buf.clear();
    let cols = write_ansi_highlighted_line(&mut buf, &long_truecolor, &[0], 20, false, true);
    assert_eq!(cols, 2);
    assert!(
        buf.ends_with(b"\x1b[1;32mx\x1b[0m\x1b[48;5;236m\x1b[38;2;25;50;75my"),
        "expected final truecolor replay, got {:?}",
        String::from_utf8_lossy(&buf)
    );

    // Colon-separated truecolor and 256-color SGR forms parse cleanly.
    let mut st = SgrState::default();
    st.apply_seq(b"\x1b[1;38:2::10:20:30;48:5:208m");
    assert_eq!(st.fg(), Some(AnsiColor::Rgb(10, 20, 30)));
    assert_eq!(st.bg(), Some(AnsiColor::Indexed256(208)));
    buf.clear();
    st.write_sgr(&mut buf);
    assert_eq!(buf, b"\x1b[1;38;2;10;20;30;48;5;208m");
}

#[test]
fn write_ansi_highlighted_line_clips_columns_sanitizes_controls_and_honors_no_color() {
    // Column clipping ignores ANSI bytes.
    let raw = b"\x1b[31mabcdef\x1b[0m";
    let mut buf = Vec::new();
    let cols = write_ansi_highlighted_line(&mut buf, raw, &[1], 3, false, false);
    assert_eq!(cols, 3);
    assert_eq!(buf, b"\x1b[31ma\x1b[1;32mb\x1b[0m\x1b[31mc");

    // Zero max_cols emits nothing.
    buf.clear();
    let cols = write_ansi_highlighted_line(&mut buf, raw, &[0], 0, false, true);
    assert_eq!(cols, 0);
    assert!(buf.is_empty());

    // no_color strips ANSI and replaces control characters with spaces.
    let with_ctrl = b"\x1b[32ma\tb\x07cdef";
    buf.clear();
    let cols = write_ansi_highlighted_line(&mut buf, with_ctrl, &[0, 2], 5, true, true);
    assert_eq!(cols, 5);
    assert_eq!(buf, b"a b c");

    // UTF-8 multi-byte character byte offset matching and column counting.
    let utf8_ansi = "\x1b[36mcafé!\x1b[0m".as_bytes();
    buf.clear();
    // Stripped bytes: 'c'(0), 'a'(1), 'f'(2), 'é'(3..5), '!'(5).
    let cols = write_ansi_highlighted_line(&mut buf, utf8_ansi, &[3], 4, false, false);
    assert_eq!(cols, 4);
    assert_eq!(buf, "\x1b[36mcaf\x1b[1;32mé".as_bytes());

    // Invalid UTF-8 byte becomes U+FFFD without panicking.
    buf.clear();
    let cols = write_ansi_highlighted_line(&mut buf, b"a\xffb", &[2], 10, true, false);
    assert_eq!(cols, 3);
    assert_eq!(buf, "a\u{FFFD}b".as_bytes());
}

#[test]
fn write_ansi_highlighted_line_returns_exact_display_columns_for_wide_combining_and_straddled_utf8()
{
    let mut buf = Vec::new();

    // Two CJK characters occupy 4 cells; max_cols=3 emits only the first (2 cells).
    let cols = write_ansi_highlighted_line(&mut buf, "漢字".as_bytes(), &[], 3, false, false);
    assert_eq!(cols, 2);
    assert_eq!(buf, "漢".as_bytes());

    // Emoji (2 cells) stops before overflowing 1 remaining cell.
    buf.clear();
    let cols = write_ansi_highlighted_line(&mut buf, "a🚀b".as_bytes(), &[], 2, false, false);
    assert_eq!(cols, 1);
    assert_eq!(buf, b"a");

    // NFD combining acute accent occupies 0 extra cells and attaches to the last fitting column.
    buf.clear();
    let cols =
        write_ansi_highlighted_line(&mut buf, "cafe\u{0301}x".as_bytes(), &[], 4, false, false);
    assert_eq!(cols, 4);
    assert_eq!(buf, "cafe\u{0301}".as_bytes());

    // Invalid UTF-8 straddling an ANSI escape emits two U+FFFD cells and returns 2.
    buf.clear();
    let cols = write_ansi_highlighted_line(&mut buf, b"\xc3\x1b[31m\xa9", &[], 5, false, false);
    assert_eq!(cols, 2);
    assert_eq!(buf, "\u{FFFD}\x1b[31m\u{FFFD}".as_bytes());
}

#[test]
fn display_width_tables_are_sorted_and_cover_zero_single_and_wide_glyphs() {
    for table in [ZERO_WIDTH_RANGES, WIDE_RANGES] {
        for &(lo, hi) in table {
            assert!(lo <= hi, "inverted range ({lo:#x}, {hi:#x})");
        }
        for pair in table.windows(2) {
            assert!(
                pair[0].1 < pair[1].0,
                "overlapping or unsorted ranges {:?} and {:?}",
                pair[0],
                pair[1]
            );
        }
    }

    assert_eq!(char_display_width('a'), 1);
    assert_eq!(char_display_width('\t'), 0);
    assert_eq!(char_display_width('\x1b'), 0);
    assert_eq!(char_display_width('\x7f'), 0);
    assert_eq!(char_display_width('\u{0085}'), 0);
    assert_eq!(rendered_char_width('\t'), 1);
    assert_eq!(rendered_char_width('\x1b'), 1);
    assert_eq!(char_display_width('\u{0301}'), 0);
    assert_eq!(char_display_width('\u{200D}'), 0);
    assert_eq!(char_display_width('\u{FE0F}'), 0);
    assert_eq!(char_display_width('漢'), 2);
    assert_eq!(char_display_width('字'), 2);
    assert_eq!(char_display_width('한'), 2);
    assert_eq!(char_display_width('Ａ'), 2);
    assert_eq!(char_display_width('🚀'), 2);
    assert_eq!(char_display_width('🦀'), 2);
    assert_eq!(char_display_width('╭'), 1);
    assert_eq!(char_display_width('─'), 1);
    assert_eq!(str_display_width("漢字"), 4);
    assert_eq!(str_display_width("cafe\u{0301}"), 4);
}

#[test]
fn apply_with_nth_ansi_into_skips_sgr_osc_and_leading_ansi_while_carrying_sgr() {
    let mut out_raw = Vec::new();
    let mut out_stripped = Vec::new();

    // Semicolon inside SGR (`1;31`) must not split `-d ';'`.
    apply_with_nth_ansi_into(
        b"\x1b[1;31malpha\x1b[0m;beta",
        &FieldDelimiter::Byte(b';'),
        &[field_idx(2)],
        &mut out_raw,
        &mut out_stripped,
    );
    assert_eq!(out_raw, b"beta");
    assert_eq!(out_stripped, b"beta");

    // Active SGR carries into selected field when not reset before delimiter.
    apply_with_nth_ansi_into(
        b"\x1b[1;31malpha;beta\x1b[0m",
        &FieldDelimiter::Byte(b';'),
        &[field_idx(2)],
        &mut out_raw,
        &mut out_stripped,
    );
    assert_eq!(out_raw, b"\x1b[1;31mbeta\x1b[0m");
    assert_eq!(out_stripped, b"beta");

    // Colon inside OSC-8 hyperlink URL must not split `-d ':'`.
    apply_with_nth_ansi_into(
        b"\x1b]8;;https://example.com\x07link\x1b]8;;\x07:rest",
        &FieldDelimiter::Byte(b':'),
        &[field_idx(2)],
        &mut out_raw,
        &mut out_stripped,
    );
    assert_eq!(out_raw, b"rest");
    assert_eq!(out_stripped, b"rest");

    // Leading ANSI before whitespace must be skipped when locating token 0.
    apply_with_nth_ansi_into(
        b"\x1b[31m   \x1b[0mfoo bar",
        &FieldDelimiter::Whitespace,
        &[field_idx(2)],
        &mut out_raw,
        &mut out_stripped,
    );
    assert_eq!(out_raw, b"bar");
    assert_eq!(out_stripped, b"bar");

    // Selecting field 1 preserves leading whitespace and ANSI sequence.
    apply_with_nth_ansi_into(
        b"\x1b[31m   \x1b[0mfoo bar",
        &FieldDelimiter::Whitespace,
        &[field_idx(1)],
        &mut out_raw,
        &mut out_stripped,
    );
    assert_eq!(out_raw, b"\x1b[31m   \x1b[0mfoo ");
    assert_eq!(out_stripped, b"   foo ");

    // Non-adjacent field selection resets SGR from field 1 before applying field 3's SGR.
    apply_with_nth_ansi_into(
        b"\x1b[1;31ma;\x1b[0;32mb;c",
        &FieldDelimiter::Byte(b';'),
        &[field_idx(1), field_idx(3)],
        &mut out_raw,
        &mut out_stripped,
    );
    assert_eq!(out_raw, b"\x1b[1;31ma;\x1b[0m\x1b[32mc");
    assert_eq!(out_stripped, b"a;c");

    // CharClass and multi-byte Literal delimiters skip ANSI escapes cleanly.
    apply_with_nth_ansi_into(
        b"\x1b[31ma\x1b[0m/b:c",
        &FieldDelimiter::CharClass(vec![b'/', b':']),
        &[field_idx(3)],
        &mut out_raw,
        &mut out_stripped,
    );
    assert_eq!(out_raw, b"c");
    assert_eq!(out_stripped, b"c");

    apply_with_nth_ansi_into(
        b"a:\x1b[31m:b",
        &FieldDelimiter::Literal(b"::".to_vec()),
        &[field_idx(2)],
        &mut out_raw,
        &mut out_stripped,
    );
    assert_eq!(out_raw, b"\x1b[31mb");
    assert_eq!(out_stripped, b"b");

    // Escape-only line produces zero tokens.
    apply_with_nth_ansi_into(
        b"\x1b[31m\x1b[0m",
        &FieldDelimiter::Byte(b';'),
        &[field_idx(1)],
        &mut out_raw,
        &mut out_stripped,
    );
    assert!(out_raw.is_empty());
    assert!(out_stripped.is_empty());

    // UTF-8 CharClass parity with `fields::apply_with_nth_into`: multi-byte '漢' is a single
    // non-digit delimiter, NOT 3 single-byte delimiters.
    let mut non_digits: Vec<u8> = (0u8..=255).filter(|b| !b.is_ascii_digit()).collect();
    non_digits.sort_unstable();
    let delim = FieldDelimiter::CharClass(non_digits);
    apply_with_nth_ansi_into(
        "漢1b".as_bytes(),
        &delim,
        &[field_idx(2)],
        &mut out_raw,
        &mut out_stripped,
    );
    assert_eq!(out_stripped, b"1b");
    assert_eq!(out_raw, b"1b");

    // ANSI-styled version matches stripped output identically and carries active SGR.
    // Here `'b'` is itself a trailing non-digit delimiter, so `\x1b[0m` sits in empty token 3.
    apply_with_nth_ansi_into(
        "\x1b[31m漢1b\x1b[0m".as_bytes(),
        &delim,
        &[field_idx(2)],
        &mut out_raw,
        &mut out_stripped,
    );
    assert_eq!(out_stripped, b"1b");
    assert_eq!(out_raw, b"\x1b[31m1b");

    // When token 2 is the final token (`"漢12"`), trailing `\x1b[0m` stays attached to token 2.
    apply_with_nth_ansi_into(
        "\x1b[31m漢12\x1b[0m".as_bytes(),
        &delim,
        &[field_idx(2)],
        &mut out_raw,
        &mut out_stripped,
    );
    assert_eq!(out_stripped, b"12");
    assert_eq!(out_raw, b"\x1b[31m12\x1b[0m");

    // Invalid UTF-8 bytes straddling an ANSI escape survive stripping and SGR carry without panic.
    let straddling = b"\xc3\x1b[31m\xa9:tail\x1b[0m";
    apply_with_nth_ansi_into(
        straddling,
        &FieldDelimiter::Byte(b':'),
        &[field_idx(2)],
        &mut out_raw,
        &mut out_stripped,
    );
    assert_eq!(out_stripped, b"tail");
    assert_eq!(out_raw, b"\x1b[31mtail\x1b[0m");

    // Consecutive escapes at token boundary belong to the upcoming token.
    apply_with_nth_ansi_into(
        b"a;\x1b[1m\x1b[32mb;c",
        &FieldDelimiter::Byte(b';'),
        &[field_idx(1), field_idx(3)],
        &mut out_raw,
        &mut out_stripped,
    );
    assert_eq!(out_stripped, b"a;c");
    assert_eq!(out_raw, b"a;\x1b[1;32mc");
}
