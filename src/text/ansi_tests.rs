use std::borrow::Cow;

use super::ansi::{strip_ansi_cow, strip_ansi_into, write_ansi_highlighted_line};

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
fn write_ansi_highlighted_line_restores_sgr_and_cursor_bg() {
    // Non-cursor row: exiting highlight restores active red SGR.
    let raw = b"\x1b[31mfoo\x1b[0m";
    let mut buf = Vec::new();
    write_ansi_highlighted_line(&mut buf, raw, &[1], 20, false, false);
    assert_eq!(buf, b"\x1b[31mf\x1b[1;32mo\x1b[0m\x1b[31mo\x1b[0m");

    // Cursor row: exiting highlight restores cursor bg AND original red SGR;
    // embedded `\x1b[0m` restores cursor bg.
    buf.clear();
    write_ansi_highlighted_line(&mut buf, raw, &[1], 20, false, true);
    assert_eq!(
        buf,
        b"\x1b[31mf\x1b[1;32mo\x1b[0m\x1b[48;5;236m\x1b[31mo\x1b[0m\x1b[48;5;236m"
    );

    // SGR change inside a contiguous highlighted span defers until highlight exits.
    let multi_sgr = b"\x1b[31mfo\x1b[34mobar\x1b[0m";
    buf.clear();
    write_ansi_highlighted_line(&mut buf, multi_sgr, &[1, 2], 20, false, false);
    assert_eq!(
        buf,
        b"\x1b[31mf\x1b[1;32moo\x1b[0m\x1b[31m\x1b[34mbar\x1b[0m"
    );

    // Leading reset combined with color (`\x1b[0;34m`) preserves cursor bg.
    let combined_reset = b"\x1b[0;34mhi";
    buf.clear();
    write_ansi_highlighted_line(&mut buf, combined_reset, &[0], 20, false, true);
    assert_eq!(
        buf,
        b"\x1b[0m\x1b[48;5;236m\x1b[34m\x1b[1;32mh\x1b[0m\x1b[48;5;236m\x1b[34mi"
    );

    // 256-color index 0 (`\x1b[38;5;0m`) must not be mistaken for SGR reset.
    let color256_zero = b"\x1b[38;5;0mab";
    buf.clear();
    write_ansi_highlighted_line(&mut buf, color256_zero, &[0], 20, false, false);
    assert_eq!(buf, b"\x1b[38;5;0m\x1b[1;32ma\x1b[0m\x1b[38;5;0mb");
}

#[test]
fn write_ansi_highlighted_line_clips_columns_sanitizes_controls_and_honors_no_color() {
    // Column clipping ignores ANSI bytes.
    let raw = b"\x1b[31mabcdef\x1b[0m";
    let mut buf = Vec::new();
    write_ansi_highlighted_line(&mut buf, raw, &[1], 3, false, false);
    assert_eq!(buf, b"\x1b[31ma\x1b[1;32mb\x1b[0m\x1b[31mc");

    // Zero max_cols emits nothing.
    buf.clear();
    write_ansi_highlighted_line(&mut buf, raw, &[0], 0, false, true);
    assert!(buf.is_empty());

    // no_color strips ANSI and replaces control characters with spaces.
    let with_ctrl = b"\x1b[32ma\tb\x07cdef";
    buf.clear();
    write_ansi_highlighted_line(&mut buf, with_ctrl, &[0, 2], 5, true, true);
    assert_eq!(buf, b"a b c");

    // UTF-8 multi-byte character byte offset matching and column counting.
    let utf8_ansi = "\x1b[36mcafé!\x1b[0m".as_bytes();
    buf.clear();
    // Stripped bytes: 'c'(0), 'a'(1), 'f'(2), 'é'(3..5), '!'(5).
    write_ansi_highlighted_line(&mut buf, utf8_ansi, &[3], 4, false, false);
    assert_eq!(buf, "\x1b[36mcaf\x1b[1;32mé".as_bytes());

    // Invalid UTF-8 byte becomes U+FFFD without panicking.
    buf.clear();
    write_ansi_highlighted_line(&mut buf, b"a\xffb", &[2], 10, true, false);
    assert_eq!(buf, "a\u{FFFD}b".as_bytes());
}
