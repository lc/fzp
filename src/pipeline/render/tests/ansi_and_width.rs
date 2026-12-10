use std::collections::BTreeSet;

use crate::domain::{
    BorderStyle, FieldDelimiter, FieldRange, FieldTransform, InteractiveConfig, LayoutMode,
    PreviewPosition, PreviewSpec, PreviewWindowSpec, SearchConfig, TermSize,
};
use crate::ingest::CorpusArena;
use crate::matcher::FzfQueryCompiler;
use crate::ports::QueryCompiler;

use super::{
    build_arena, empty_plan, make_view, parse_cup_spans, preview_view, render_real, render_stub,
    visible_cell_width, with_query,
};

#[test]
fn non_ansi_nth_and_with_nth_never_interpret_escapes_and_highlight_exact_bytes() {
    let ui_cfg = InteractiveConfig {
        layout: LayoutMode::Reverse,
        ..Default::default()
    };
    let (arena, matches) = build_arena(&[b"key:\x1b[31mvalue"]);
    let selected = BTreeSet::new();
    let field_2 = vec![FieldRange {
        begin: Some(2),
        end: Some(2),
    }];

    let search_with_nth = SearchConfig {
        ansi: false,
        field_transform: FieldTransform {
            delimiter: FieldDelimiter::Byte(b':'),
            nth: Vec::new(),
            with_nth: field_2.clone(),
        },
        ..Default::default()
    };
    let plan = FzfQueryCompiler.compile("val", &search_with_nth);
    let view = with_query(
        make_view(
            TermSize { cols: 30, rows: 5 },
            &ui_cfg,
            &search_with_nth,
            &plan,
            &arena,
            &matches,
            &selected,
        ),
        "val",
    );
    let buf = render_real(&view);
    let frame = String::from_utf8_lossy(&buf);
    assert!(
        !frame.contains("\x1b[31m"),
        "non-ANSI --with-nth emitted raw red SGR: {frame:?}"
    );
    assert!(
        frame.contains(" [31m\x1b[1;32mval\x1b[0m\x1b[48;5;236mue"),
        "expected sanitized ESC and exact byte highlight: {frame:?}"
    );

    let search_nth = SearchConfig {
        ansi: false,
        field_transform: FieldTransform {
            delimiter: FieldDelimiter::Byte(b':'),
            nth: field_2,
            with_nth: Vec::new(),
        },
        ..Default::default()
    };
    let plan_nth = FzfQueryCompiler.compile("val", &search_nth);
    let view_nth = with_query(
        make_view(
            TermSize { cols: 30, rows: 5 },
            &ui_cfg,
            &search_nth,
            &plan_nth,
            &arena,
            &matches,
            &selected,
        ),
        "val",
    );
    let buf_nth = render_real(&view_nth);
    let frame_nth = String::from_utf8_lossy(&buf_nth);
    assert!(!frame_nth.contains("\x1b[31m"));
    assert!(
        frame_nth.contains("key: [31m\x1b[1;32mval\x1b[0m\x1b[48;5;236mue"),
        "expected exact highlight on --nth=2 without ANSI: {frame_nth:?}"
    );
}

#[test]
fn ansi_with_nth_projects_osc8_and_carries_sgr_while_highlighting() {
    let ui_cfg = InteractiveConfig {
        layout: LayoutMode::Reverse,
        ..Default::default()
    };
    let (arena, matches) = build_arena(&[
        b"\x1b]8;;https://example.com\x07link\x1b]8;;\x07:rest",
        b"\x1b[1;31malpha:beta\x1b[0m",
    ]);
    let search_cfg = SearchConfig {
        ansi: true,
        field_transform: FieldTransform {
            delimiter: FieldDelimiter::Byte(b':'),
            nth: Vec::new(),
            with_nth: vec![FieldRange {
                begin: Some(2),
                end: Some(2),
            }],
        },
        ..Default::default()
    };
    let plan = FzfQueryCompiler.compile("e", &search_cfg);
    let selected = BTreeSet::new();
    let view = with_query(
        make_view(
            TermSize { cols: 30, rows: 6 },
            &ui_cfg,
            &search_cfg,
            &plan,
            &arena,
            &matches,
            &selected,
        ),
        "e",
    );
    let buf = render_real(&view);
    let frame = String::from_utf8_lossy(&buf);
    assert!(
        !frame.contains("example.com"),
        "OSC-8 URL leaked: {frame:?}"
    );
    assert!(
        frame.contains("r\x1b[1;32me\x1b[0m\x1b[48;5;236mst"),
        "OSC-8 field 2 must highlight 'e': {frame:?}"
    );
    assert!(
        frame.contains("\x1b[1;31mb\x1b[1;32me\x1b[0m\x1b[1;31mta\x1b[0m"),
        "colored field 2 must carry bold-red SGR: {frame:?}"
    );
}

#[test]
fn header_lines_enforce_ansi_gate_and_preserve_default_cyan() {
    let ui_cfg = InteractiveConfig {
        layout: LayoutMode::Reverse,
        ..Default::default()
    };
    let arena = CorpusArena::empty();
    let plan = empty_plan();
    let selected = BTreeSet::new();
    let headers = [b"\x1b[31mREDHDR".to_vec(), b"PLAINHDR".to_vec()];
    let no_ansi_cfg = SearchConfig {
        ansi: false,
        ..Default::default()
    };
    let mut view = make_view(
        TermSize { cols: 30, rows: 6 },
        &ui_cfg,
        &no_ansi_cfg,
        &plan,
        &arena,
        &[],
        &selected,
    );
    view.header_lines = &headers;
    let buf_plain = render_stub(&view);
    let frame_plain = String::from_utf8_lossy(&buf_plain);
    assert!(
        !frame_plain.contains("\x1b[31m"),
        "non-ANSI headers emitted raw red SGR: {frame_plain:?}"
    );
    assert!(frame_plain.contains("  \x1b[36m [31mREDHDR\x1b[0m"));
    assert!(frame_plain.contains("  \x1b[36mPLAINHDR\x1b[0m"));

    let ansi_cfg = SearchConfig {
        ansi: true,
        ..Default::default()
    };
    view.search_cfg = &ansi_cfg;
    let buf_ansi = render_stub(&view);
    let frame_ansi = String::from_utf8_lossy(&buf_ansi);
    assert!(frame_ansi.contains("  \x1b[36m\x1b[31mREDHDR\x1b[0m"));
    assert!(frame_ansi.contains("  \x1b[36mPLAINHDR\x1b[0m"));
}

#[test]
fn invalid_utf8_highlights_exact_bytes_and_straddled_ansi_fits_bordered_pane() {
    let pv_spec = PreviewWindowSpec {
        position: PreviewPosition::Right,
        size_fixed: Some(10),
        border: BorderStyle::Rounded,
        ..Default::default()
    };
    let ui_cfg = InteractiveConfig {
        layout: LayoutMode::Reverse,
        border: BorderStyle::Rounded,
        preview: Some(PreviewSpec {
            command: "cat".to_string(),
            window: pv_spec.clone(),
        }),
        ..Default::default()
    };
    let selected = BTreeSet::new();

    // Invalid leading byte `\xff` followed by `abc`: query `"ab"` must highlight `'a'` and `'b'`.
    let (arena_invalid, matches_invalid) = build_arena(&[b"\xffabc"]);
    let search_plain = SearchConfig::default();
    let plan_ab = FzfQueryCompiler.compile("ab", &search_plain);
    let mut view_invalid = with_query(
        make_view(
            TermSize { cols: 30, rows: 8 },
            &ui_cfg,
            &search_plain,
            &plan_ab,
            &arena_invalid,
            &matches_invalid,
            &selected,
        ),
        "ab",
    );
    view_invalid.preview = preview_view(&[], &pv_spec);
    let buf_invalid = render_real(&view_invalid);
    let frame_invalid = String::from_utf8_lossy(&buf_invalid);
    assert!(
        frame_invalid.contains("\u{FFFD}\x1b[1;32mab\x1b[0m\x1b[48;5;236mc"),
        "expected exact highlight on 'ab' after invalid 0xff byte: {frame_invalid:?}"
    );

    // Invalid UTF-8 bytes straddling an ANSI escape (`\xc3\x1b[31m\xa9`) must pad to exact width.
    let (arena_straddle, matches_straddle) = build_arena(&[b"\xc3\x1b[31m\xa9"]);
    let search_ansi = SearchConfig {
        ansi: true,
        ..Default::default()
    };
    let plan_empty = empty_plan();
    let mut view_straddle = make_view(
        TermSize { cols: 30, rows: 8 },
        &ui_cfg,
        &search_ansi,
        &plan_empty,
        &arena_straddle,
        &matches_straddle,
        &selected,
    );
    view_straddle.preview = preview_view(&[], &pv_spec);
    let buf_straddle = render_stub(&view_straddle);

    // Outer inner width = 28; right preview = 10; list pane occupies cols 2..=19 (width 18).
    let list_row_spans: Vec<_> = parse_cup_spans(&buf_straddle)
        .into_iter()
        .filter(|&(r, c, _)| r == 4 && c == 2)
        .collect();
    assert_eq!(list_row_spans.len(), 1);
    assert_eq!(
        visible_cell_width(&list_row_spans[0].2),
        18,
        "straddled ANSI/UTF-8 row must equal exact list width without overflowing border"
    );
}

#[test]
fn display_width_prevents_border_overflow_and_places_prompt_cursor_accurately() {
    let pv_spec = PreviewWindowSpec {
        position: PreviewPosition::Right,
        size_fixed: Some(7),
        border: BorderStyle::Rounded,
        wrap: true,
        ..Default::default()
    };
    let ui_cfg = InteractiveConfig {
        layout: LayoutMode::Reverse,
        border: BorderStyle::Rounded,
        preview: Some(PreviewSpec {
            command: "cat".to_string(),
            window: pv_spec.clone(),
        }),
        ..Default::default()
    };
    // Outer inner width = 20 - 2 = 18; preview = 7 (content width 5); list width = 11.
    let (arena, matches) =
        build_arena(&["a漢字漢字漢字".as_bytes(), "cafe\u{0301}🚀end".as_bytes()]);
    let preview_lines = vec![
        "a漢字b".as_bytes().to_vec(),
        "cafe\u{0301}🚀".as_bytes().to_vec(),
    ];
    let headers = ["見出し漢字".as_bytes().to_vec()];
    let search_cfg = SearchConfig::default();
    let plan = empty_plan();
    let selected = BTreeSet::new();

    // Query `"漢字"` occupies 4 cells after `"> "` (2 cells) at list.x = 2 -> cursor at col 8.
    let mut view = with_query(
        make_view(
            TermSize { cols: 20, rows: 10 },
            &ui_cfg,
            &search_cfg,
            &plan,
            &arena,
            &matches,
            &selected,
        ),
        "漢字",
    );
    view.header_lines = &headers;
    view.preview = preview_view(&preview_lines, &pv_spec);
    let buf = render_stub(&view);
    let frame_cjk = String::from_utf8_lossy(&buf);
    assert!(
        frame_cjk.ends_with("\x1b[2;8H\x1b[?25h"),
        "CJK cursor mismatch: {frame_cjk:?}"
    );

    let mut list_checked = 0usize;
    let mut pv_checked = 0usize;
    for (r, c, payload) in parse_cup_spans(&buf) {
        if r == 2 && c == 8 {
            continue;
        }
        if c == 2 && (2..=9).contains(&r) {
            list_checked += 1;
            assert_eq!(
                visible_cell_width(&payload),
                11,
                "list row {r} width mismatch"
            );
        }
        if c == 14 && (3..=8).contains(&r) {
            pv_checked += 1;
            assert_eq!(
                visible_cell_width(&payload),
                5,
                "preview row {r} width mismatch"
            );
        }
    }
    assert_eq!(list_checked, 8);
    assert_eq!(pv_checked, 6);

    // Query `"cafe\u{0301}"` is 5 chars but 4 cells -> cursor at col 2 + 2 + 4 = 8.
    let view_nfd = with_query(view, "cafe\u{0301}");
    assert!(String::from_utf8_lossy(&render_stub(&view_nfd)).ends_with("\x1b[2;8H\x1b[?25h"));

    // Narrow 1-column preview wrap with 2-cell CJK terminates cleanly without overflowing.
    let narrow_pv_spec = PreviewWindowSpec {
        position: PreviewPosition::Right,
        size_fixed: Some(3),
        border: BorderStyle::Rounded,
        wrap: true,
        ..Default::default()
    };
    let narrow_ui = InteractiveConfig {
        border: BorderStyle::None,
        preview: Some(PreviewSpec {
            command: "cat".to_string(),
            window: narrow_pv_spec.clone(),
        }),
        ..Default::default()
    };
    let narrow_pv_lines = vec!["漢a".as_bytes().to_vec()];
    let mut narrow_view = with_query(
        make_view(
            TermSize { cols: 10, rows: 6 },
            &narrow_ui,
            &search_cfg,
            &plan,
            &arena,
            &matches,
            &selected,
        ),
        "漢字",
    );
    narrow_view.preview = preview_view(&narrow_pv_lines, &narrow_pv_spec);
    let narrow_buf = render_stub(&narrow_view);
    let mut narrow_checked = 0usize;
    for (r, c, payload) in parse_cup_spans(&narrow_buf) {
        if c == 9 && (2..=5).contains(&r) {
            narrow_checked += 1;
            assert_eq!(
                visible_cell_width(&payload),
                1,
                "1-col preview row {r} overflow"
            );
        }
    }
    assert_eq!(narrow_checked, 4);
}
