use std::collections::BTreeSet;

use crate::domain::{
    BorderStyle, InteractiveConfig, LayoutMode, MatchTrace, PreviewPosition, PreviewSpec,
    PreviewWindowSpec, QueryPlan, ScoreScheme, ScoredItem, SearchConfig, Term, TermMatch, TermSize,
};
use crate::ingest::CorpusArena;
use crate::ports::{MatcherScratch, PlanEvaluator};

use super::{compute_list_rows, compute_preview_rows, render_frame, PreviewView, RenderView};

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

#[test]
fn tiny_terminal_never_panics_with_borders_headers_and_preview() {
    let ui_cfg = InteractiveConfig {
        border: BorderStyle::Rounded,
        header: vec!["H1".to_string(), "H2".to_string()],
        preview: Some(PreviewSpec {
            command: "echo hi".to_string(),
            window: PreviewWindowSpec {
                position: PreviewPosition::Right,
                size_percent: 50,
                border: BorderStyle::Rounded,
                wrap: true,
                ..Default::default()
            },
        }),
        ..Default::default()
    };

    let search_cfg = SearchConfig::default();
    let arena = CorpusArena::from_bytes(b"alpha\nbeta\n".to_vec());
    let matches = [
        ScoredItem {
            score: 10,
            match_begin: 0,
            match_end: 5,
            item_len: 5,
            sort_len: 5,
            pathname_len: 5,
            item_index: 0,
            slab_id: 0,
            offset: 0,
        },
        ScoredItem {
            score: 8,
            match_begin: 0,
            match_end: 4,
            item_len: 4,
            sort_len: 4,
            pathname_len: 4,
            item_index: 1,
            slab_id: 0,
            offset: 6,
        },
    ];
    let plan = empty_plan();
    let selected = BTreeSet::from([1u32]);
    let preview_lines = vec![b"\x1b[32m0123456789abcdef\x1b[0m".to_vec()];
    let pv_spec = ui_cfg.preview.as_ref().unwrap().window.clone();
    let mut scratch = MatcherScratch::default();
    let mut buf = Vec::new();

    for (cols, rows) in [(0, 0), (1, 1), (2, 2), (3, 6), (10, 4), (40, 12)] {
        let size = TermSize { cols, rows };
        let list_rows = compute_list_rows(size, rows, &ui_cfg, 1, false);
        let pv_rows = compute_preview_rows(size, rows, &ui_cfg, false);
        assert!(list_rows <= rows as usize);
        assert!(pv_rows <= rows as usize);
        let view = RenderView {
            size,
            origin_row: 1,
            effective_rows: rows,
            ui_cfg: &ui_cfg,
            search_cfg: &search_cfg,
            prompt: "> ",
            query: "abc",
            cursor_byte: 3,
            plan: &plan,
            arena: &arena,
            header_lines: &[b"COL".to_vec()],
            matches: &matches,
            total_items: 2,
            stream_done: true,
            cursor_pos: 0,
            scroll_offset: 0,
            selected: &selected,
            preview: Some(PreviewView {
                lines: &preview_lines,
                scroll: 0,
                running: false,
                hidden: false,
                spec: &pv_spec,
            }),
        };
        render_frame(&mut buf, &view, &StubEvaluator, &mut scratch);
        if cols == 0 || rows == 0 {
            assert!(buf.is_empty());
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
    let arena = CorpusArena::from_bytes(b"item_one".to_vec());
    let matches = [ScoredItem {
        score: 10,
        match_begin: 0,
        match_end: 4,
        item_len: 8,
        sort_len: 8,
        pathname_len: 8,
        item_index: 0,
        slab_id: 0,
        offset: 0,
    }];
    let plan = empty_plan();
    let selected = BTreeSet::new();
    let mut scratch = MatcherScratch::default();
    let mut buf = Vec::new();

    let view = RenderView {
        size: TermSize { cols: 40, rows: 24 },
        origin_row: 15,
        effective_rows: 10,
        ui_cfg: &ui_cfg,
        search_cfg: &search_cfg,
        prompt: ">> ",
        query: "it",
        cursor_byte: 2,
        plan: &plan,
        arena: &arena,
        header_lines: &[],
        matches: &matches,
        total_items: 1,
        stream_done: true,
        cursor_pos: 0,
        scroll_offset: 0,
        selected: &selected,
        preview: None,
    };
    render_frame(&mut buf, &view, &StubEvaluator, &mut scratch);
    let frame = String::from_utf8_lossy(&buf);
    assert!(frame.contains("\x1b[15;1H"), "prompt must start at origin_row 15");
    assert!(
        frame.ends_with("\x1b[15;6H\x1b[?25h"),
        "cursor must sit on prompt at col 6"
    );

    // Every CSI cursor-position escape (`\x1b[row;colH`) must stay within rows 15..=24, cols 1..=40.
    let mut cup_count = 0usize;
    let bytes = frame.as_bytes();
    let mut i = 0;
    while i + 2 < bytes.len() {
        if bytes[i] == 0x1b && bytes[i + 1] == b'[' {
            let start = i + 2;
            let mut j = start;
            while j < bytes.len() && (bytes[j].is_ascii_digit() || bytes[j] == b';') {
                j += 1;
            }
            if j < bytes.len() && bytes[j] == b'H' {
                let coords = &frame[start..j];
                let (r_s, c_s) = coords.split_once(';').expect("CUP must have row;col");
                let r: u16 = r_s.parse().unwrap();
                let c: u16 = c_s.parse().unwrap();
                assert!(
                    (15..=24).contains(&r) && (1..=40).contains(&c),
                    "CUP ({r}, {c}) escaped inline region"
                );
                cup_count += 1;
                i = j + 1;
                continue;
            }
        }
        i += 1;
    }
    assert!(cup_count >= 10, "expected full inline frame rows, saw {cup_count} CUPs");
}

#[test]
fn preview_wrap_carries_chunk_start_sgr_and_scroll_indicator() {
    let ui_cfg = InteractiveConfig {
        border: BorderStyle::Rounded,
        preview: Some(PreviewSpec {
            command: "cat".to_string(),
            window: PreviewWindowSpec {
                position: PreviewPosition::Left,
                size_fixed: Some(7),
                border: BorderStyle::Rounded,
                wrap: true,
                ..Default::default()
            },
        }),
        ..Default::default()
    };
    let pv_spec = ui_cfg.preview.as_ref().unwrap().window.clone();
    let preview_lines = vec![
        b"abcde\x1b[31mfghij\x1b[32mkl\x1b[0m".to_vec(),
        b"second".to_vec(),
    ];
    let search_cfg = SearchConfig::default();
    let arena = CorpusArena::empty();
    let plan = empty_plan();
    let selected = BTreeSet::new();
    let mut scratch = MatcherScratch::default();
    let mut buf = Vec::new();

    let view = RenderView {
        size: TermSize { cols: 30, rows: 10 },
        origin_row: 1,
        effective_rows: 10,
        ui_cfg: &ui_cfg,
        search_cfg: &search_cfg,
        prompt: "> ",
        query: "x",
        cursor_byte: 1,
        plan: &plan,
        arena: &arena,
        header_lines: &[],
        matches: &[],
        total_items: 0,
        stream_done: true,
        cursor_pos: 0,
        scroll_offset: 0,
        selected: &selected,
        preview: Some(PreviewView {
            lines: &preview_lines,
            scroll: 0,
            running: false,
            hidden: false,
            spec: &pv_spec,
        }),
    };
    render_frame(&mut buf, &view, &StubEvaluator, &mut scratch);
    let frame = String::from_utf8_lossy(&buf);

    // Preview inner width = 7 - 2 = 5: chunk 2 ("fghij") starts with red, chunk 3 ("kl") carries red+green.
    assert!(
        frame.contains(" 1/2 "),
        "top border must display scroll indicator"
    );
    assert!(frame.contains("\x1b[3;3Habcde"));
    assert!(frame.contains("\x1b[4;3H\x1b[31mfghij"));
    assert!(frame.contains("\x1b[5;3H\x1b[31m\x1b[32mkl"));
    // List pane starts at x = 1 (outer border) + 7 (left preview) + 1 = col 9; prompt at row 9 (Default).
    assert!(frame.ends_with("\x1b[9;12H\x1b[?25h"));
}
