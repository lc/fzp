use std::collections::BTreeSet;

use crate::domain::{
    BorderStyle, FieldDelimiter, FieldRange, FieldTransform, InteractiveConfig, LayoutMode,
    MatchTrace, PreviewPosition, PreviewSpec, PreviewWindowSpec, QueryPlan, ScoreScheme,
    ScoredItem, SearchConfig, Term, TermMatch, TermSize,
};
use crate::ingest::CorpusArena;
use crate::matcher::{FzfQueryCompiler, FzfV2Evaluator};
use crate::ports::{MatcherScratch, PlanEvaluator, QueryCompiler};
use crate::text::ansi::{char_display_width, strip_ansi_cow};

use super::{
    compute_list_rows, compute_list_rows_at, compute_preview_rows, compute_preview_rows_at,
    render_frame, PreviewView, RenderView,
};

struct StubEvaluator;

impl PlanEvaluator for StubEvaluator {
    fn match_term(
        &self,
        _term: &Term,
        _text: &[u8],
        _scheme: ScoreScheme,
        _literal: bool,
        _scratch: &mut MatcherScratch,
    ) -> Option<TermMatch> {
        None
    }

    fn eval_plan(
        &self,
        _plan: &QueryPlan,
        _text: &[u8],
        _scheme: ScoreScheme,
        _scratch: &mut MatcherScratch,
    ) -> Option<TermMatch> {
        None
    }

    fn eval_plan_trace(
        &self,
        _plan: &QueryPlan,
        _text: &[u8],
        _scheme: ScoreScheme,
        _scratch: &mut MatcherScratch,
    ) -> Option<MatchTrace> {
        None
    }
}

fn empty_plan() -> QueryPlan {
    QueryPlan {
        clauses: Vec::new(),
        literal: false,
        forward: true,
    }
}

fn build_arena(lines: &[&[u8]]) -> (CorpusArena, Vec<ScoredItem>) {
    let mut raw = Vec::new();
    let mut items = Vec::with_capacity(lines.len());
    for (idx, line) in lines.iter().enumerate() {
        let off = raw.len() as u32;
        raw.extend_from_slice(line);
        raw.push(b'\n');
        let len = line.len() as u32;
        items.push(ScoredItem {
            score: 10,
            match_begin: 0,
            match_min_end: len,
            match_end: len,
            item_len: len,
            sort_len: len,
            pathname_base_start: 0,
            item_index: idx as u32,
            slab_id: 0,
            offset: off,
        });
    }
    (CorpusArena::from_bytes(raw), items)
}

fn make_view<'a>(
    size: TermSize,
    ui_cfg: &'a InteractiveConfig,
    search_cfg: &'a SearchConfig,
    plan: &'a QueryPlan,
    arena: &'a CorpusArena,
    matches: &'a [ScoredItem],
    selected: &'a BTreeSet<u32>,
) -> RenderView<'a> {
    RenderView {
        size,
        origin_row: 1,
        effective_rows: size.rows,
        ui_cfg,
        search_cfg,
        prompt: "> ",
        query: "",
        cursor_byte: 0,
        plan,
        arena,
        header_lines: &[],
        matches,
        total_items: matches.len(),
        stream_done: true,
        cursor_pos: 0,
        scroll_offset: 0,
        selected,
        preview: None,
    }
}

fn with_query<'a>(mut view: RenderView<'a>, q: &'a str) -> RenderView<'a> {
    view.query = q;
    view.cursor_byte = q.len();
    view
}

fn render_stub(view: &RenderView<'_>) -> Vec<u8> {
    let mut scratch = MatcherScratch::default();
    let mut buf = Vec::new();
    render_frame(&mut buf, view, &StubEvaluator, &mut scratch);
    buf
}

fn render_real(view: &RenderView<'_>) -> Vec<u8> {
    let mut scratch = MatcherScratch::default();
    let mut buf = Vec::new();
    render_frame(&mut buf, view, &FzfV2Evaluator, &mut scratch);
    buf
}

/// Splits a rendered frame at every CSI cursor-position escape (`\x1b[row;colH`),
/// returning `(row, col, payload_bytes)` in emission order.
fn parse_cup_spans(frame: &[u8]) -> Vec<(usize, usize, Vec<u8>)> {
    let mut out: Vec<(usize, usize, Vec<u8>)> = Vec::new();
    let mut i = 0usize;
    while i < frame.len() {
        if frame[i] == 0x1b && i + 1 < frame.len() && frame[i + 1] == b'[' {
            let start = i + 2;
            let mut j = start;
            while j < frame.len() && (frame[j].is_ascii_digit() || frame[j] == b';') {
                j += 1;
            }
            if j < frame.len() && frame[j] == b'H' {
                if let Ok(coords) = std::str::from_utf8(&frame[start..j]) {
                    if let Some((r_s, c_s)) = coords.split_once(';') {
                        if let (Ok(r), Ok(c)) = (r_s.parse::<usize>(), c_s.parse::<usize>()) {
                            out.push((r, c, Vec::new()));
                            i = j + 1;
                            continue;
                        }
                    }
                }
            }
        }
        if let Some(last) = out.last_mut() {
            last.2.push(frame[i]);
        }
        i += 1;
    }
    out
}

fn visible_cell_width(bytes: &[u8]) -> usize {
    let stripped = strip_ansi_cow(bytes);
    let text = std::str::from_utf8(stripped.as_ref()).expect("rendered output must be valid UTF-8");
    text.chars().map(char_display_width).sum()
}

fn preview_view<'a>(lines: &'a [Vec<u8>], spec: &'a PreviewWindowSpec) -> Option<PreviewView<'a>> {
    Some(PreviewView {
        lines,
        scroll: 0,
        running: false,
        hidden: false,
        spec,
    })
}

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
