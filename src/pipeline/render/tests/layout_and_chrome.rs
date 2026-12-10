use std::collections::BTreeSet;

use crate::domain::{
    BorderStyle, InteractiveConfig, LayoutMode, PreviewPosition, PreviewSpec, PreviewWindowSpec,
    SearchConfig, TermSize,
};
use crate::ingest::CorpusArena;
use crate::text::ansi::strip_ansi_cow;

use super::super::{
    compute_list_rows, compute_list_rows_at, compute_preview_rows, compute_preview_rows_at,
};
use super::{
    build_arena, empty_plan, make_view, parse_cup_spans, preview_view, render_stub, with_query,
};

#[test]
fn tiny_terminal_never_panics_with_borders_headers_and_preview() {
    let pv_spec = PreviewWindowSpec {
        position: PreviewPosition::Right,
        size_percent: 50,
        border: BorderStyle::Rounded,
        wrap: true,
        ..Default::default()
    };
    let ui_cfg = InteractiveConfig {
        border: BorderStyle::Rounded,
        header: vec!["H1".to_string(), "H2".to_string()],
        preview: Some(PreviewSpec {
            command: "echo hi".to_string(),
            window: pv_spec.clone(),
        }),
        ..Default::default()
    };
    let search_cfg = SearchConfig::default();
    let (arena, matches) = build_arena(&[b"alpha", b"beta"]);
    let plan = empty_plan();
    let selected = BTreeSet::from([1u32]);
    let preview_lines = vec![b"\x1b[32m0123456789abcdef\x1b[0m".to_vec()];
    let headers = [b"COL".to_vec()];

    for (cols, rows) in [(0, 0), (0, 10), (1, 1), (2, 2), (3, 6), (10, 4), (40, 12)] {
        let size = TermSize { cols, rows };
        let list_rows = compute_list_rows(size, rows, &ui_cfg, 1, false);
        let pv_rows = compute_preview_rows(size, rows, &ui_cfg, false);
        assert!(list_rows <= rows as usize);
        assert!(pv_rows <= rows as usize);

        let mut view = with_query(
            make_view(
                size,
                &ui_cfg,
                &search_cfg,
                &plan,
                &arena,
                &matches,
                &selected,
            ),
            "abc",
        );
        view.header_lines = &headers;
        view.preview = preview_view(&preview_lines, &pv_spec);

        let buf = render_stub(&view);
        if cols == 0 || rows == 0 {
            assert!(buf.is_empty());
            assert_eq!(list_rows, 0);
            assert_eq!(pv_rows, 0);
        } else {
            let frame = String::from_utf8_lossy(&buf);
            assert!(frame.starts_with("\x1b[?25l"));
            assert!(frame.ends_with("\x1b[?25h"));
            if (cols, rows) == (40, 12) {
                assert!(frame.contains("╭"));
                assert!(frame.contains("H1"));
                assert!(frame.contains("alpha"));
            }
        }
    }
}

#[test]
fn inline_origin_positions_strictly_inside_allocated_region() {
    let ui_cfg = InteractiveConfig {
        layout: LayoutMode::Reverse,
        ..Default::default()
    };
    let search_cfg = SearchConfig::default();
    let (arena, matches) = build_arena(&[b"item_one"]);
    let plan = empty_plan();
    let selected = BTreeSet::new();

    let mut view = with_query(
        make_view(
            TermSize { cols: 40, rows: 24 },
            &ui_cfg,
            &search_cfg,
            &plan,
            &arena,
            &matches,
            &selected,
        ),
        "it",
    );
    view.origin_row = 15;
    view.effective_rows = 10;
    view.prompt = ">> ";

    let buf = render_stub(&view);
    let frame = String::from_utf8_lossy(&buf);
    assert!(
        frame.contains("\x1b[15;1H"),
        "prompt must start at origin_row 15"
    );
    assert!(
        frame.ends_with("\x1b[15;6H\x1b[?25h"),
        "cursor must sit on prompt at col 6"
    );

    let spans = parse_cup_spans(&buf);
    assert!(
        spans.len() >= 10,
        "expected full inline frame rows, saw {} CUPs",
        spans.len()
    );
    for (r, c, _) in spans {
        assert!(
            (15..=24).contains(&r) && (1..=40).contains(&c),
            "CUP ({r}, {c}) escaped inline region"
        );
    }
}

#[test]
fn preview_wrap_carries_chunk_start_sgr_and_scroll_indicator() {
    let pv_spec = PreviewWindowSpec {
        position: PreviewPosition::Left,
        size_fixed: Some(7),
        border: BorderStyle::Rounded,
        wrap: true,
        ..Default::default()
    };
    let ui_cfg = InteractiveConfig {
        border: BorderStyle::Rounded,
        preview: Some(PreviewSpec {
            command: "cat".to_string(),
            window: pv_spec.clone(),
        }),
        ..Default::default()
    };
    let preview_lines = vec![
        b"abcde\x1b[31mfghij\x1b[32mkl\x1b[0m".to_vec(),
        b"second".to_vec(),
    ];
    let search_cfg = SearchConfig::default();
    let arena = CorpusArena::empty();
    let plan = empty_plan();
    let selected = BTreeSet::new();

    let mut view = with_query(
        make_view(
            TermSize { cols: 30, rows: 10 },
            &ui_cfg,
            &search_cfg,
            &plan,
            &arena,
            &[],
            &selected,
        ),
        "x",
    );
    view.preview = preview_view(&preview_lines, &pv_spec);

    let buf = render_stub(&view);
    let frame = String::from_utf8_lossy(&buf);

    // Preview inner width = 7 - 2 = 5: chunk 2 carries red, chunk 3 carries superseded green.
    assert!(
        frame.contains(" 1/2 "),
        "top border must display scroll indicator"
    );
    assert!(frame.contains("\x1b[3;3Habcde"));
    assert!(frame.contains("\x1b[4;3H\x1b[31mfghij"));
    assert!(frame.contains("\x1b[5;3H\x1b[32mkl"));
    // List pane starts at x = 1 (outer border) + 7 (left preview) + 1 = col 9; prompt at row 9.
    assert!(frame.ends_with("\x1b[9;12H\x1b[?25h"));
}

#[test]
fn gutter_distinguishes_focused_selected_from_focused_unselected_rows() {
    let (arena, matches) = build_arena(&[b"one", b"two", b"three", b"four"]);
    let search_cfg = SearchConfig::default();
    let plan = empty_plan();
    let selected = BTreeSet::from([0u32, 2u32]);
    let ui_color = InteractiveConfig {
        layout: LayoutMode::Reverse,
        multi: true,
        no_color: false,
        ..Default::default()
    };
    let size = TermSize { cols: 20, rows: 8 };
    let view_color = make_view(
        size,
        &ui_color,
        &search_cfg,
        &plan,
        &arena,
        &matches,
        &selected,
    );
    let spans = parse_cup_spans(&render_stub(&view_color));
    let row_vis = |r: usize| -> String {
        let p = &spans.iter().find(|s| s.0 == r && s.1 == 1).unwrap().2;
        String::from_utf8(strip_ansi_cow(p).into_owned()).unwrap()
    };
    assert!(row_vis(3).starts_with(">*one"));
    assert!(row_vis(4).starts_with("  two"));
    assert!(row_vis(5).starts_with("* three"));

    let ui_plain = InteractiveConfig {
        no_color: true,
        ..ui_color
    };
    let mut view_plain = make_view(
        size,
        &ui_plain,
        &search_cfg,
        &plan,
        &arena,
        &matches,
        &selected,
    );
    view_plain.cursor_pos = 1;
    let buf_plain = render_stub(&view_plain);
    let frame_plain = String::from_utf8_lossy(&buf_plain);
    assert!(frame_plain.contains("\x1b[3;1H* one"));
    assert!(frame_plain.contains("\x1b[4;1H> two"));

    view_plain.cursor_pos = 0;
    assert!(String::from_utf8_lossy(&render_stub(&view_plain)).contains("\x1b[3;1H>*one"));
}

#[test]
fn compute_list_and_preview_rows_agree_with_render_frame_on_zero_cols_and_clamped_origin() {
    let pv_spec = PreviewWindowSpec {
        position: PreviewPosition::Down,
        size_percent: 40,
        border: BorderStyle::Rounded,
        ..Default::default()
    };
    let ui_cfg = InteractiveConfig {
        layout: LayoutMode::Reverse,
        border: BorderStyle::None,
        header: vec!["HDR".to_string()],
        preview: Some(PreviewSpec {
            command: "cat".to_string(),
            window: pv_spec.clone(),
        }),
        ..Default::default()
    };
    let item_lines: Vec<Vec<u8>> = (0..8).map(|i| format!("item_{i}").into_bytes()).collect();
    let item_refs: Vec<&[u8]> = item_lines.iter().map(Vec::as_slice).collect();
    let (arena, matches) = build_arena(&item_refs);
    let preview_lines: Vec<Vec<u8>> = (0..8).map(|i| format!("pv{i}").into_bytes()).collect();
    let search_cfg = SearchConfig::default();
    let plan = empty_plan();
    let selected = BTreeSet::new();

    // cols == 0 yields 0 for list rows, preview rows, and empty render output.
    let zero_cols = TermSize { cols: 0, rows: 20 };
    assert_eq!(compute_list_rows(zero_cols, 20, &ui_cfg, 0, false), 0);
    assert_eq!(compute_preview_rows(zero_cols, 20, &ui_cfg, false), 0);
    assert_eq!(compute_list_rows_at(zero_cols, 5, 20, &ui_cfg, 0, false), 0);
    assert_eq!(compute_preview_rows_at(zero_cols, 5, 20, &ui_cfg, false), 0);

    // origin_row > size.rows clamps frame height to 0.
    let term = TermSize { cols: 40, rows: 20 };
    assert_eq!(compute_list_rows_at(term, 25, 10, &ui_cfg, 0, false), 0);
    assert_eq!(compute_preview_rows_at(term, 25, 10, &ui_cfg, false), 0);

    // Inline origin_row = 12 on 20-row terminal with effective_rows = 15 clamps to 9 rows.
    let origin = 12u16;
    let eff = 15u16;
    let expected_list = compute_list_rows_at(term, origin, eff, &ui_cfg, 0, false);
    let expected_pv = compute_preview_rows_at(term, origin, eff, &ui_cfg, false);
    let clamped = eff.min(term.rows.saturating_sub(origin.saturating_sub(1)));
    assert_eq!(
        compute_list_rows(term, clamped, &ui_cfg, 0, false),
        expected_list
    );
    assert_eq!(
        compute_preview_rows(term, clamped, &ui_cfg, false),
        expected_pv
    );

    let mut view = make_view(
        term,
        &ui_cfg,
        &search_cfg,
        &plan,
        &arena,
        &matches,
        &selected,
    );
    view.origin_row = origin;
    view.effective_rows = eff;
    view.preview = preview_view(&preview_lines, &pv_spec);
    let spans = parse_cup_spans(&render_stub(&view));
    let rendered_pv_rows = spans
        .iter()
        .filter(|(_, _, p)| String::from_utf8_lossy(strip_ansi_cow(p).as_ref()).contains("pv"))
        .count();
    let rendered_list_rows = (0..8usize)
        .filter(|&idx| {
            let needle = format!("item_{idx}");
            spans.iter().any(|(_, _, p)| {
                String::from_utf8_lossy(strip_ansi_cow(p).as_ref()).contains(&needle)
            })
        })
        .count();
    assert_eq!(rendered_pv_rows, expected_pv);
    assert_eq!(rendered_list_rows, expected_list);
    assert!(expected_list > 0 && expected_pv > 0);
}
