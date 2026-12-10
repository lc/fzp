//! Shared fixtures and helpers for frame-renderer unit tests.

mod ansi_and_width;
mod layout_and_chrome;

use std::collections::BTreeSet;

use crate::domain::{
    InteractiveConfig, ItemSpan, MatchTrace, PreviewWindowSpec, QueryPlan, ScoreScheme,
    SearchConfig, Term, TermMatch, TermSize,
};
use crate::ingest::{CorpusArena, CorpusSnapshot};
use crate::matcher::FzfV2Evaluator;
use crate::ports::{MatcherScratch, PlanEvaluator};
use crate::text::ansi::{char_display_width, strip_ansi_cow};

use super::{render_frame, MatchWindow, PreviewView, RenderView, VisibleMatch};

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

fn build_arena(lines: &[&[u8]]) -> (CorpusArena, Vec<VisibleMatch>) {
    let mut raw = Vec::new();
    let mut items = Vec::with_capacity(lines.len());
    for (idx, line) in lines.iter().enumerate() {
        let off = raw.len() as u32;
        raw.extend_from_slice(line);
        raw.push(b'\n');
        let len = line.len() as u32;
        items.push(VisibleMatch {
            item_id: idx as u32,
            span: ItemSpan {
                slab_id: 0,
                offset: off,
                len,
                index: idx as u32,
            },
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
    matches: &'a [VisibleMatch],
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
        corpus: arena,
        header_lines: &[],
        matches: MatchWindow {
            total_matches: matches.len(),
            offset: 0,
            rows: matches,
        },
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
fn render_frame_supports_viewport_window_on_corpus_snapshot() {
    let arena = CorpusArena::from_bytes(b"zero\none\ntwo\nthree\nfour\nfive\n".to_vec());
    let (snapshot, headers): (CorpusSnapshot, _) = arena.into_snapshot(b'\n', 0, 1);
    assert!(headers.is_empty());

    let visible: Vec<VisibleMatch> = [2u32, 3, 4]
        .into_iter()
        .map(|seq| VisibleMatch {
            item_id: seq,
            span: snapshot.span_for_seq(seq).unwrap(),
        })
        .collect();

    let ui_cfg = InteractiveConfig {
        no_color: true,
        layout: crate::domain::LayoutMode::Reverse,
        ..Default::default()
    };
    let search_cfg = SearchConfig::default();
    let plan = empty_plan();
    let mut selected = BTreeSet::new();
    selected.insert(3);

    let view = RenderView {
        size: TermSize { cols: 40, rows: 5 },
        origin_row: 1,
        effective_rows: 5,
        ui_cfg: &ui_cfg,
        search_cfg: &search_cfg,
        prompt: "> ",
        query: "",
        cursor_byte: 0,
        plan: &plan,
        corpus: &snapshot,
        header_lines: &[],
        matches: MatchWindow {
            total_matches: 6,
            offset: 2,
            rows: &visible,
        },
        total_items: snapshot.total_items(),
        stream_done: true,
        cursor_pos: 3,
        scroll_offset: 2,
        selected: &selected,
        preview: None,
    };

    let frame = render_stub(&view);
    let text = String::from_utf8(frame).unwrap();
    assert!(text.contains("6/6"), "info line must report total_matches");
    assert!(text.contains("two"));
    assert!(text.contains("three"));
    assert!(text.contains("four"));
    assert!(!text.contains("zero"));
    assert!(!text.contains("five"));
}
