use std::collections::BTreeSet;
use std::io;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{mpsc, Arc};

use crate::domain::{
    ItemSpan, QueryPlan, RefinementRelation, ScoreScheme, ScoredItem, SearchConfig,
    TiebreakCriterion,
};
use crate::ingest::CorpusArena;
use crate::matcher::simd::find_byte;
use crate::ports::{
    CorpusStore, KeyCode, MatcherScratch, PlanEvaluator, QueryCompiler, ResultRanker, TermEvent,
    TermSize, TerminalBackend,
};
use crate::walker::WalkedBatch;

use super::filter::resolve_matcher_threads;
use super::scan::score_spans_parallel;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum LayoutMode {
    #[default]
    Default,
    Reverse,
}

#[derive(Debug, Clone)]
pub struct InteractiveConfig {
    pub initial_query: String,
    pub prompt: String,
    pub multi: bool,
    pub layout: LayoutMode,
    pub select_1: bool,
    pub exit_0: bool,
    pub no_color: bool,
    pub explicit_tiebreak: bool,
}

impl Default for InteractiveConfig {
    fn default() -> Self {
        Self {
            initial_query: String::new(),
            prompt: "> ".to_string(),
            multi: false,
            layout: LayoutMode::Default,
            select_1: false,
            exit_0: false,
            no_color: false,
            explicit_tiebreak: false,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum InteractiveOutcome {
    Selected(Vec<Vec<u8>>),
    NoMatch,
    Aborted,
}

/// Interactive terminal UI controller.
///
/// Streams background batches into the arena while running, narrows queries
/// against the previous match set when `compiler.refinement_relation` proves
/// monotonicity, ranks only the visible viewport via `rank_top_k`, and computes
/// highlight positions only for rendered rows.
pub struct InteractiveController {
    compiler: Arc<dyn QueryCompiler>,
    evaluator: Arc<dyn PlanEvaluator>,
    ranker: Arc<dyn ResultRanker>,
    /// Number of query updates served from the incremental narrowing cache.
    pub refinement_cache_hits: usize,
}

impl InteractiveController {
    pub fn new(
        compiler: Arc<dyn QueryCompiler>,
        evaluator: Arc<dyn PlanEvaluator>,
        ranker: Arc<dyn ResultRanker>,
    ) -> Self {
        Self {
            compiler,
            evaluator,
            ranker,
            refinement_cache_hits: 0,
        }
    }

    /// Run an interactive session over a pre-loaded corpus.
    pub fn run_static(
        &mut self,
        backend: &mut dyn TerminalBackend,
        corpus: CorpusArena,
        search_cfg: &SearchConfig,
        ui_cfg: &InteractiveConfig,
    ) -> io::Result<InteractiveOutcome> {
        let mut spans = Vec::new();
        let delim = search_cfg.delimiter;
        let mut idx: u32 = 0;
        for slab_id in 0..corpus.slab_count() {
            let slab = corpus.slab_bytes(slab_id);
            let mut pos = 0usize;
            while pos < slab.len() {
                let rem = &slab[pos..];
                let end = match find_byte(rem, delim) {
                    Some(rel) => pos + rel,
                    None => slab.len(),
                };
                spans.push(ItemSpan {
                    slab_id: slab_id as u32,
                    offset: pos as u32,
                    len: (end - pos) as u32,
                    index: idx,
                });
                idx = idx.saturating_add(1);
                pos = if end < slab.len() { end + 1 } else { slab.len() };
            }
        }
        let (_tx, rx) = mpsc::channel::<WalkedBatch>();
        let cancel = Arc::new(AtomicBool::new(false));
        self.run_loop(backend, corpus, spans, Some(rx), true, cancel, search_cfg, ui_cfg)
    }

    /// Run an interactive session while streaming batches from a background walker.
    pub fn run_streaming(
        &mut self,
        backend: &mut dyn TerminalBackend,
        rx: mpsc::Receiver<WalkedBatch>,
        cancel: Arc<AtomicBool>,
        search_cfg: &SearchConfig,
        ui_cfg: &InteractiveConfig,
    ) -> io::Result<InteractiveOutcome> {
        self.run_loop(
            backend,
            CorpusArena::empty(),
            Vec::new(),
            Some(rx),
            false,
            cancel,
            search_cfg,
            ui_cfg,
        )
    }

    #[allow(clippy::too_many_arguments)]
    fn run_loop(
        &mut self,
        backend: &mut dyn TerminalBackend,
        mut arena: CorpusArena,
        mut all_spans: Vec<ItemSpan>,
        rx: Option<mpsc::Receiver<WalkedBatch>>,
        mut stream_done: bool,
        cancel: Arc<AtomicBool>,
        search_cfg: &SearchConfig,
        ui_cfg: &InteractiveConfig,
    ) -> io::Result<InteractiveOutcome> {
        let tiebreaks = search_cfg.effective_tiebreaks(ui_cfg.explicit_tiebreak);
        let needs_pathname = tiebreaks.contains(&TiebreakCriterion::Pathname);
        let threads = resolve_matcher_threads(search_cfg);

        let mut next_item_index: u32 = all_spans.len() as u32;
        let mut query = ui_cfg.initial_query.clone();
        let mut cursor_byte = query.len();
        let mut current_plan = self.compiler.compile(&query, search_cfg);

        let mut matches: Vec<ScoredItem> = Vec::new();
        let mut ranked_prefix: usize;
        let mut cursor_pos: usize = 0;
        let mut scroll_offset: usize = 0;
        let mut selected_indices: BTreeSet<u32> = BTreeSet::new();

        // Incremental refinement state: `indexed_up_to` items have been evaluated for `current_plan`.
        let mut indexed_up_to: usize = 0;
        let mut prev_plan: Option<QueryPlan> = None;
        let mut prev_match_spans: Vec<ItemSpan> = Vec::new();

        recompute_matches(
            &arena,
            &all_spans,
            &current_plan,
            prev_plan.as_ref(),
            &prev_match_spans,
            indexed_up_to,
            self.compiler.as_ref(),
            self.evaluator.as_ref(),
            search_cfg.scheme,
            needs_pathname,
            threads,
            &mut matches,
            &mut self.refinement_cache_hits,
        );
        indexed_up_to = all_spans.len();
        ranked_prefix = 0;

        // Honor -0 / -1 before entering raw mode when all input is already loaded.
        if stream_done {
            if ui_cfg.exit_0 && matches.is_empty() {
                return Ok(InteractiveOutcome::NoMatch);
            }
            if ui_cfg.select_1 && matches.len() == 1 {
                let bytes = arena.get_bytes(matches[0].span()).to_vec();
                return Ok(InteractiveOutcome::Selected(vec![bytes]));
            }
        }

        backend.enter_raw_mode()?;
        let mut term_size = backend.size();
        let mut dirty = true;
        let mut frame_buf = Vec::with_capacity(16 * 1024);
        let mut trace_scratch = MatcherScratch::with_capacity(256);

        let outcome = loop {
            // Drain available batches without blocking the input loop.
            if !stream_done {
                if let Some(ref receiver) = rx {
                    let mut got_new = false;
                    for _ in 0..32 {
                        match receiver.try_recv() {
                            Ok(batch) => {
                                let new_spans = arena.push_walked_batch(batch, &mut next_item_index);
                                all_spans.extend(new_spans);
                                got_new = true;
                            }
                            Err(mpsc::TryRecvError::Empty) => break,
                            Err(mpsc::TryRecvError::Disconnected) => {
                                stream_done = true;
                                dirty = true;
                                break;
                            }
                        }
                    }
                    if got_new {
                        // Score only items that arrived since the previous tick.
                        let new_slice = &all_spans[indexed_up_to..];
                        if current_plan.is_empty() {
                            for &sp in new_slice {
                                matches.push(unscored_item(sp));
                            }
                        } else {
                            let new_matches = score_spans_parallel(
                                &arena,
                                new_slice,
                                &current_plan,
                                search_cfg.scheme,
                                needs_pathname,
                                self.evaluator.as_ref(),
                                threads,
                            );
                            matches.extend(new_matches);
                        }
                        indexed_up_to = all_spans.len();
                        ranked_prefix = 0;
                        dirty = true;
                    }
                }
            }

            if stream_done && ui_cfg.exit_0 && matches.is_empty() {
                break InteractiveOutcome::NoMatch;
            }
            if stream_done && ui_cfg.select_1 && matches.len() == 1 {
                let bytes = arena.get_bytes(matches[0].span()).to_vec();
                break InteractiveOutcome::Selected(vec![bytes]);
            }

            let list_rows = (term_size.rows as usize).saturating_sub(2).max(1);
            if cursor_pos >= matches.len() {
                cursor_pos = matches.len().saturating_sub(1);
            }
            if cursor_pos < scroll_offset {
                scroll_offset = cursor_pos;
            } else if cursor_pos >= scroll_offset + list_rows {
                scroll_offset = cursor_pos + 1 - list_rows;
            }

            // Lazily rank enough of the prefix to cover the visible viewport plus one page.
            let needed_rank = (scroll_offset + list_rows).min(matches.len());
            if needed_rank > ranked_prefix && !matches.is_empty() {
                let target_k = (needed_rank + list_rows).min(matches.len());
                ranked_prefix = self
                    .ranker
                    .rank_top_k(&mut matches, target_k, &tiebreaks, search_cfg.sort);
            }

            if dirty {
                render_frame(
                    &mut frame_buf,
                    term_size,
                    ui_cfg,
                    &query,
                    cursor_byte,
                    &current_plan,
                    search_cfg.scheme,
                    &arena,
                    &matches,
                    all_spans.len(),
                    stream_done,
                    cursor_pos,
                    scroll_offset,
                    &selected_indices,
                    self.evaluator.as_ref(),
                    &mut trace_scratch,
                );
                backend.write_frame(&frame_buf)?;
                dirty = false;
            }

            // Poll with a short timeout while streaming so new batches render promptly.
            let poll_ms = if stream_done { 50 } else { 15 };
            let ev = backend.poll_event(poll_ms)?;
            let Some(event) = ev else {
                // Exit once the stream is complete and a non-blocking mock backend has no events left.
                if stream_done && rx.is_none() {
                    break InteractiveOutcome::Aborted;
                }
                continue;
            };

            match event {
                TermEvent::Resize(sz) => {
                    term_size = sz;
                    dirty = true;
                }
                TermEvent::Key(key) => {
                    let mut query_changed = false;
                    match key {
                        KeyCode::Esc | KeyCode::CtrlC | KeyCode::CtrlG => {
                            break InteractiveOutcome::Aborted;
                        }
                        KeyCode::CtrlD => {
                            if query.is_empty() {
                                break InteractiveOutcome::Aborted;
                            }
                        }
                        KeyCode::Enter => {
                            if matches.is_empty() {
                                break InteractiveOutcome::NoMatch;
                            }
                            if ui_cfg.multi && !selected_indices.is_empty() {
                                let mut out = Vec::with_capacity(selected_indices.len());
                                for &idx in &selected_indices {
                                    if let Some(sp) = all_spans.get(idx as usize) {
                                        out.push(arena.get_bytes(*sp).to_vec());
                                    }
                                }
                                break InteractiveOutcome::Selected(out);
                            } else {
                                // Ensure cursor_pos is ranked before accepting
                                if cursor_pos >= ranked_prefix {
                                    let _ = self.ranker.rank_top_k(
                                        &mut matches,
                                        cursor_pos + 1,
                                        &tiebreaks,
                                        search_cfg.sort,
                                    );
                                }
                                let bytes = arena.get_bytes(matches[cursor_pos].span()).to_vec();
                                break InteractiveOutcome::Selected(vec![bytes]);
                            }
                        }
                        KeyCode::Up | KeyCode::CtrlK | KeyCode::CtrlP => {
                            if ui_cfg.layout == LayoutMode::Reverse {
                                cursor_pos = cursor_pos.saturating_sub(1);
                            } else if cursor_pos + 1 < matches.len() {
                                cursor_pos += 1;
                            }
                            dirty = true;
                        }
                        KeyCode::Down | KeyCode::CtrlJ | KeyCode::CtrlN => {
                            if ui_cfg.layout == LayoutMode::Reverse {
                                if cursor_pos + 1 < matches.len() {
                                    cursor_pos += 1;
                                }
                            } else {
                                cursor_pos = cursor_pos.saturating_sub(1);
                            }
                            dirty = true;
                        }
                        KeyCode::PageUp => {
                            if ui_cfg.layout == LayoutMode::Reverse {
                                cursor_pos = cursor_pos.saturating_sub(list_rows);
                            } else {
                                cursor_pos = (cursor_pos + list_rows).min(matches.len().saturating_sub(1));
                            }
                            dirty = true;
                        }
                        KeyCode::PageDown => {
                            if ui_cfg.layout == LayoutMode::Reverse {
                                cursor_pos = (cursor_pos + list_rows).min(matches.len().saturating_sub(1));
                            } else {
                                cursor_pos = cursor_pos.saturating_sub(list_rows);
                            }
                            dirty = true;
                        }
                        KeyCode::Tab => {
                            if ui_cfg.multi && !matches.is_empty() {
                                let idx = matches[cursor_pos].item_index;
                                if !selected_indices.remove(&idx) {
                                    selected_indices.insert(idx);
                                }
                                if ui_cfg.layout == LayoutMode::Reverse {
                                    if cursor_pos + 1 < matches.len() {
                                        cursor_pos += 1;
                                    }
                                } else {
                                    cursor_pos = cursor_pos.saturating_sub(1);
                                }
                                dirty = true;
                            }
                        }
                        KeyCode::BackTab => {
                            if ui_cfg.multi && !matches.is_empty() {
                                let idx = matches[cursor_pos].item_index;
                                if !selected_indices.remove(&idx) {
                                    selected_indices.insert(idx);
                                }
                                if ui_cfg.layout == LayoutMode::Reverse {
                                    cursor_pos = cursor_pos.saturating_sub(1);
                                } else if cursor_pos + 1 < matches.len() {
                                    cursor_pos += 1;
                                }
                                dirty = true;
                            }
                        }
                        KeyCode::Char(c) => {
                            query.insert(cursor_byte, c);
                            cursor_byte += c.len_utf8();
                            query_changed = true;
                        }
                        KeyCode::Backspace => {
                            if cursor_byte > 0 {
                                let prev = prev_char_boundary(&query, cursor_byte);
                                query.drain(prev..cursor_byte);
                                cursor_byte = prev;
                                query_changed = true;
                            }
                        }
                        KeyCode::Delete => {
                            if cursor_byte < query.len() {
                                let next = next_char_boundary(&query, cursor_byte);
                                query.drain(cursor_byte..next);
                                query_changed = true;
                            }
                        }
                        KeyCode::Left => {
                            cursor_byte = prev_char_boundary(&query, cursor_byte);
                            dirty = true;
                        }
                        KeyCode::Right => {
                            cursor_byte = next_char_boundary(&query, cursor_byte);
                            dirty = true;
                        }
                        KeyCode::Home | KeyCode::CtrlA => {
                            cursor_byte = 0;
                            dirty = true;
                        }
                        KeyCode::End | KeyCode::CtrlE => {
                            cursor_byte = query.len();
                            dirty = true;
                        }
                        KeyCode::CtrlU => {
                            if cursor_byte > 0 {
                                query.drain(..cursor_byte);
                                cursor_byte = 0;
                                query_changed = true;
                            }
                        }
                        KeyCode::CtrlW => {
                            if cursor_byte > 0 {
                                let mut cut = cursor_byte;
                                while cut > 0 && query.as_bytes()[cut - 1].is_ascii_whitespace() {
                                    cut -= 1;
                                }
                                while cut > 0 && !query.as_bytes()[cut - 1].is_ascii_whitespace() {
                                    cut -= 1;
                                }
                                query.drain(cut..cursor_byte);
                                cursor_byte = cut;
                                query_changed = true;
                            }
                        }
                    }

                    if query_changed {
                        // Snapshot current matches before recompiling so narrowing queries can reuse them.
                        prev_match_spans.clear();
                        prev_match_spans.extend(matches.iter().map(|m| m.span()));
                        prev_plan = Some(current_plan);
                        current_plan = self.compiler.compile(&query, search_cfg);

                        recompute_matches(
                            &arena,
                            &all_spans,
                            &current_plan,
                            prev_plan.as_ref(),
                            &prev_match_spans,
                            indexed_up_to,
                            self.compiler.as_ref(),
                            self.evaluator.as_ref(),
                            search_cfg.scheme,
                            needs_pathname,
                            threads,
                            &mut matches,
                            &mut self.refinement_cache_hits,
                        );
                        indexed_up_to = all_spans.len();
                        ranked_prefix = 0;
                        cursor_pos = 0;
                        scroll_offset = 0;
                        dirty = true;
                    }
                }
            }
        };

        cancel.store(true, Ordering::Relaxed);
        let _ = backend.leave_raw_mode();
        Ok(outcome)
    }
}

#[inline]
fn unscored_item(sp: ItemSpan) -> ScoredItem {
    ScoredItem {
        score: 0,
        match_begin: 0,
        match_end: 0,
        item_len: sp.len,
        sort_len: sp.len,
        pathname_len: 0,
        item_index: sp.index,
        slab_id: sp.slab_id,
        offset: sp.offset,
    }
}

#[allow(clippy::too_many_arguments)]
fn recompute_matches(
    arena: &CorpusArena,
    all_spans: &[ItemSpan],
    next_plan: &QueryPlan,
    prev_plan: Option<&QueryPlan>,
    prev_match_spans: &[ItemSpan],
    prev_indexed_up_to: usize,
    compiler: &dyn QueryCompiler,
    evaluator: &dyn PlanEvaluator,
    scheme: ScoreScheme,
    needs_pathname: bool,
    threads: usize,
    out_matches: &mut Vec<ScoredItem>,
    cache_hits: &mut usize,
) {
    if next_plan.is_empty() {
        out_matches.clear();
        out_matches.reserve(all_spans.len());
        for &sp in all_spans {
            out_matches.push(unscored_item(sp));
        }
        return;
    }

    if let Some(prev) = prev_plan {
        let rel = compiler.refinement_relation(prev, next_plan);
        if rel == RefinementRelation::Equivalent && prev_indexed_up_to == all_spans.len() {
            *cache_hits += 1;
            return;
        }
        if matches!(
            rel,
            RefinementRelation::StrictRefinement | RefinementRelation::Equivalent
        ) {
            // M(next) is a subset of M(prev): only rescore previous matches plus any unindexed tail.
            *cache_hits += 1;
            let mut next_matches = score_spans_parallel(
                arena,
                prev_match_spans,
                next_plan,
                scheme,
                needs_pathname,
                evaluator,
                threads,
            );
            if prev_indexed_up_to < all_spans.len() {
                let tail = score_spans_parallel(
                    arena,
                    &all_spans[prev_indexed_up_to..],
                    next_plan,
                    scheme,
                    needs_pathname,
                    evaluator,
                    threads,
                );
                next_matches.extend(tail);
            }
            *out_matches = next_matches;
            return;
        }
    }

    *out_matches = score_spans_parallel(
        arena,
        all_spans,
        next_plan,
        scheme,
        needs_pathname,
        evaluator,
        threads,
    );
}

#[allow(clippy::too_many_arguments)]
fn render_frame(
    buf: &mut Vec<u8>,
    size: TermSize,
    ui_cfg: &InteractiveConfig,
    query: &str,
    cursor_byte: usize,
    plan: &QueryPlan,
    scheme: ScoreScheme,
    arena: &CorpusArena,
    matches: &[ScoredItem],
    total_items: usize,
    stream_done: bool,
    cursor_pos: usize,
    scroll_offset: usize,
    selected: &BTreeSet<u32>,
    evaluator: &dyn PlanEvaluator,
    scratch: &mut MatcherScratch,
) {
    buf.clear();
    let cols = size.cols as usize;
    let rows = size.rows as usize;
    let list_rows = rows.saturating_sub(2);

    // Hide cursor + move home
    buf.extend_from_slice(b"\x1b[?25l\x1b[H");

    let spinner = if stream_done { "" } else { " [walking...]" };
    let info_line = if ui_cfg.multi && !selected.is_empty() {
        format!(
            "  {}/{} ({}){}",
            matches.len(),
            total_items,
            selected.len(),
            spinner
        )
    } else {
        format!("  {}/{}{}", matches.len(), total_items, spinner)
    };

    let render_prompt = |buf: &mut Vec<u8>| {
        if !ui_cfg.no_color {
            buf.extend_from_slice(b"\x1b[1;34m");
        }
        buf.extend_from_slice(ui_cfg.prompt.as_bytes());
        if !ui_cfg.no_color {
            buf.extend_from_slice(b"\x1b[0m");
        }
        buf.extend_from_slice(query.as_bytes());
        buf.extend_from_slice(b"\x1b[K");
    };

    let render_info = |buf: &mut Vec<u8>| {
        if !ui_cfg.no_color {
            buf.extend_from_slice(b"\x1b[33m");
        }
        let clipped = &info_line[..info_line.len().min(cols)];
        buf.extend_from_slice(clipped.as_bytes());
        if !ui_cfg.no_color {
            buf.extend_from_slice(b"\x1b[0m");
        }
        buf.extend_from_slice(b"\x1b[K");
    };

    let mut render_row = |buf: &mut Vec<u8>, match_idx: Option<usize>| {
        if let Some(mi) = match_idx {
            if let Some(item) = matches.get(mi) {
                let is_cur = mi == cursor_pos;
                let is_sel = selected.contains(&item.item_index);
                let bytes = arena.get_bytes(item.span());
                let trace = if !plan.is_empty() {
                    evaluator.eval_plan_trace(plan, bytes, scheme, scratch)
                } else {
                    None
                };

                if is_cur && !ui_cfg.no_color {
                    buf.extend_from_slice(b"\x1b[48;5;236m\x1b[1;31m> \x1b[0m\x1b[48;5;236m");
                } else if is_cur {
                    buf.extend_from_slice(b"> ");
                } else if is_sel && !ui_cfg.no_color {
                    buf.extend_from_slice(b"\x1b[1;35m* \x1b[0m");
                } else if is_sel {
                    buf.extend_from_slice(b"* ");
                } else {
                    buf.extend_from_slice(b"  ");
                }

                let max_text_cols = cols.saturating_sub(2);
                let positions = trace.as_ref().map(|t| t.positions.as_slice()).unwrap_or(&[]);
                write_highlighted_line(buf, bytes, positions, max_text_cols, ui_cfg.no_color, is_cur);
                if !ui_cfg.no_color {
                    buf.extend_from_slice(b"\x1b[0m");
                }
            }
        }
        buf.extend_from_slice(b"\x1b[K");
    };

    match ui_cfg.layout {
        LayoutMode::Reverse => {
            render_prompt(buf);
            buf.extend_from_slice(b"\r\n");
            render_info(buf);
            for r in 0..list_rows {
                buf.extend_from_slice(b"\r\n");
                let mi = scroll_offset + r;
                render_row(buf, if mi < matches.len() { Some(mi) } else { None });
            }
            // Place cursor at prompt row 1
            let col = ui_cfg.prompt.chars().count() + query[..cursor_byte].chars().count() + 1;
            let _ = std::io::Write::write_fmt(buf, format_args!("\x1b[1;{}H\x1b[?25h", col));
        }
        LayoutMode::Default => {
            // Top-down rows map to descending match indices so match 0 sits right above info/prompt
            for r in 0..list_rows {
                let offset_from_bottom = list_rows - 1 - r;
                let mi = scroll_offset + offset_from_bottom;
                render_row(buf, if mi < matches.len() { Some(mi) } else { None });
                buf.extend_from_slice(b"\r\n");
            }
            render_info(buf);
            buf.extend_from_slice(b"\r\n");
            render_prompt(buf);
            let prompt_row = list_rows + 2;
            let col = ui_cfg.prompt.chars().count() + query[..cursor_byte].chars().count() + 1;
            let _ =
                std::io::Write::write_fmt(buf, format_args!("\x1b[{};{}H\x1b[?25h", prompt_row, col));
        }
    }
}

fn write_highlighted_line(
    buf: &mut Vec<u8>,
    bytes: &[u8],
    positions: &[usize],
    max_cols: usize,
    no_color: bool,
    is_cur: bool,
) {
    let text = String::from_utf8_lossy(bytes);
    let mut pos_ptr = 0usize;
    let mut col = 0usize;
    let mut in_hl = false;

    for (byte_idx, ch) in text.char_indices() {
        if col >= max_cols {
            break;
        }
        while pos_ptr < positions.len() && positions[pos_ptr] < byte_idx {
            pos_ptr += 1;
        }
        let is_match = pos_ptr < positions.len() && positions[pos_ptr] == byte_idx;
        if !no_color {
            if is_match && !in_hl {
                buf.extend_from_slice(b"\x1b[1;32m");
                in_hl = true;
            } else if !is_match && in_hl {
                if is_cur {
                    buf.extend_from_slice(b"\x1b[0m\x1b[48;5;236m");
                } else {
                    buf.extend_from_slice(b"\x1b[0m");
                }
                in_hl = false;
            }
        }
        if ch.is_control() {
            buf.push(b' ');
        } else {
            let mut tmp = [0u8; 4];
            buf.extend_from_slice(ch.encode_utf8(&mut tmp).as_bytes());
        }
        col += 1;
    }
}

fn prev_char_boundary(s: &str, idx: usize) -> usize {
    if idx == 0 {
        return 0;
    }
    let mut i = idx - 1;
    while i > 0 && !s.is_char_boundary(i) {
        i -= 1;
    }
    i
}

fn next_char_boundary(s: &str, idx: usize) -> usize {
    if idx >= s.len() {
        return s.len();
    }
    let mut i = idx + 1;
    while i < s.len() && !s.is_char_boundary(i) {
        i += 1;
    }
    i
}
