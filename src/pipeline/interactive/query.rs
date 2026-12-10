//! Query editing, incremental refinement, lazy viewport ranking, corpus indexing,
//! stream ingestion, and item formatting for interactive sessions.

use std::sync::mpsc;

use crate::domain::{
    ItemSpan, QueryPlan, RefinementRelation, ScoredItem, SearchConfig, WalkedBatch,
};
use crate::ingest::CorpusArena;
use crate::matcher::simd::find_byte;
use crate::ports::{CorpusStore, KeyCode, PlanEvaluator, QueryCompiler, ResultRanker};
use crate::text::ansi::strip_ansi_cow;
use crate::text::placeholder::{expand_template, ExpandedCommand, PlaceholderContext};

use super::super::scan::{score_spans_parallel, score_spans_parallel_transformed, EvalCtx};
use super::{SessionCtx, SessionState};

/// Indexes a pre-loaded corpus into matchable `ItemSpan`s and pinned `--header-lines`.
pub(super) fn index_static_corpus(
    corpus: &CorpusArena,
    search_cfg: &SearchConfig,
) -> (Vec<ItemSpan>, Vec<Vec<u8>>) {
    let mut header_lines = Vec::with_capacity(search_cfg.header_lines);
    let mut spans = Vec::new();
    let delim = search_cfg.delimiter;
    let mut seq: u32 = 0;

    for slab_id in 0..corpus.slab_count() {
        let slab = corpus.slab_bytes(slab_id);
        let mut pos = 0usize;
        while pos < slab.len() {
            let rem = &slab[pos..];
            let end = match find_byte(rem, delim) {
                Some(rel) => pos + rel,
                None => slab.len(),
            };
            if header_lines.len() < search_cfg.header_lines {
                header_lines.push(slab[pos..end].to_vec());
            } else {
                spans.push(ItemSpan {
                    slab_id: slab_id as u32,
                    offset: pos as u32,
                    len: (end - pos) as u32,
                    index: encode_item_index(seq, search_cfg.tac),
                });
                seq = seq.saturating_add(1);
            }
            pos = if end < slab.len() {
                end + 1
            } else {
                slab.len()
            };
        }
    }

    (spans, header_lines)
}

/// Appends a single streamed batch into `state` (extracting `--header-lines` first).
/// Returns `true` if any matchable item spans were appended.
fn push_walked_batch_into_state(
    state: &mut SessionState,
    mut batch: WalkedBatch,
    ctx: &SessionCtx<'_>,
) -> bool {
    if extract_header_lines(
        &mut batch,
        &mut state.header_lines,
        ctx.search_cfg.header_lines,
    ) {
        state.dirty = true;
    }
    if batch.spans.is_empty() {
        return false;
    }
    let mut new_spans = state.arena.push_walked_batch(batch, &mut state.next_seq);
    if ctx.search_cfg.tac {
        for sp in &mut new_spans {
            sp.index = u32::MAX - sp.index;
        }
    }
    state.all_spans.extend(new_spans);
    true
}

/// Incrementally scores newly appended spans `&state.all_spans[state.indexed_up_to..]`
/// against `state.current_plan`.
fn score_unindexed_tail(
    state: &mut SessionState,
    ctx: &SessionCtx<'_>,
    evaluator: &dyn PlanEvaluator,
) {
    let new_slice = &state.all_spans[state.indexed_up_to..];
    if new_slice.is_empty() {
        return;
    }
    if state.current_plan.is_empty() {
        for &sp in new_slice {
            state.matches.push(unscored_item(sp));
        }
    } else {
        let new_matches = score_spans_for_interactive(
            &state.arena,
            new_slice,
            &state.current_plan,
            ctx,
            evaluator,
        );
        state.matches.extend(new_matches);
    }
    state.indexed_up_to = state.all_spans.len();
    state.ranked_prefix = 0;
    state.dirty = true;
    state.need_result_events = true;
}

/// Drains up to 32 available background batches without blocking the UI loop,
/// appending new items and incrementally scoring them against `state.current_plan`.
/// Returns `true` if the stream disconnected during this drain.
pub(super) fn drain_stream_batches(
    state: &mut SessionState,
    ctx: &SessionCtx<'_>,
    evaluator: &dyn PlanEvaluator,
) -> bool {
    if state.stream_done {
        return false;
    }

    let Some(receiver) = state.rx.take() else {
        return false;
    };

    let mut stream_just_finished = false;
    let mut got_new = false;
    for _ in 0..32 {
        match receiver.try_recv() {
            Ok(batch) => {
                if push_walked_batch_into_state(state, batch, ctx) {
                    got_new = true;
                }
            }
            Err(mpsc::TryRecvError::Empty) => break,
            Err(mpsc::TryRecvError::Disconnected) => {
                state.stream_done = true;
                stream_just_finished = true;
                state.dirty = true;
                state.need_result_events = true;
                break;
            }
        }
    }
    if !stream_just_finished {
        state.rx = Some(receiver);
    }

    if got_new {
        score_unindexed_tail(state, ctx, evaluator);
    }

    stream_just_finished
}

/// Blocking pre-drain used before opening/entering the interactive TUI when `-1`/`-0`
/// auto-exit is armed. Stops immediately once enough matches arrive to preclude auto-exit
/// or when the input stream reaches EOF.
pub(super) fn pre_drain_for_auto_exit(
    state: &mut SessionState,
    ctx: &SessionCtx<'_>,
    evaluator: &dyn PlanEvaluator,
) {
    if !state.auto_exit_armed || state.stream_done {
        return;
    }
    let Some(receiver) = state.rx.take() else {
        return;
    };

    let stop_threshold = if ctx.ui_cfg.select_1 { 2 } else { 1 };
    while state.matches.len() < stop_threshold {
        match receiver.recv() {
            Ok(batch) => {
                if push_walked_batch_into_state(state, batch, ctx) {
                    score_unindexed_tail(state, ctx, evaluator);
                }
            }
            Err(_) => {
                state.stream_done = true;
                state.dirty = true;
                state.need_result_events = true;
                return;
            }
        }
    }

    state.rx = Some(receiver);
}

/// Drains up to `max_headers - header_lines.len()` leading lines from `batch`.
/// Returns `true` if any header lines were extracted.
fn extract_header_lines(
    batch: &mut WalkedBatch,
    header_lines: &mut Vec<Vec<u8>>,
    max_headers: usize,
) -> bool {
    if header_lines.len() >= max_headers {
        return false;
    }
    let need = max_headers - header_lines.len();
    let take = need.min(batch.spans.len());
    for i in 0..take {
        header_lines.push(batch.get(i).to_vec());
    }
    if take > 0 {
        batch.spans.drain(..take);
        return true;
    }
    false
}

#[inline]
fn encode_item_index(seq: u32, tac: bool) -> u32 {
    if tac {
        u32::MAX - seq
    } else {
        seq
    }
}

#[inline]
fn span_seq(item_index: u32, tac: bool) -> usize {
    if tac {
        (u32::MAX - item_index) as usize
    } else {
        item_index as usize
    }
}

#[inline]
pub(super) fn format_accepted_item(raw: &[u8], ansi: bool) -> Vec<u8> {
    if ansi {
        strip_ansi_cow(raw).into_owned()
    } else {
        raw.to_vec()
    }
}

#[inline]
fn unscored_item(sp: ItemSpan) -> ScoredItem {
    ScoredItem {
        score: 0,
        match_begin: 0,
        match_min_end: 0,
        match_end: 0,
        item_len: sp.len,
        sort_len: sp.len,
        pathname_base_start: 0,
        item_index: sp.index,
        slab_id: sp.slab_id,
        offset: sp.offset,
    }
}

pub(super) fn clamp_viewport(state: &mut SessionState, list_rows: usize) {
    let rows = list_rows.max(1);
    if state.cursor_pos >= state.matches.len() {
        state.cursor_pos = state.matches.len().saturating_sub(1);
    }
    let max_scroll = state.matches.len().saturating_sub(rows);
    if state.scroll_offset > max_scroll {
        state.scroll_offset = max_scroll;
    }
    if state.cursor_pos < state.scroll_offset {
        state.scroll_offset = state.cursor_pos;
    } else if state.cursor_pos >= state.scroll_offset.saturating_add(rows) {
        state.scroll_offset = state.cursor_pos + 1 - rows;
    }
}

/// Ensures `state.matches[idx]` sits in its final ranked position.
pub(super) fn ensure_ranked_at(
    state: &mut SessionState,
    idx: usize,
    ranker: &dyn ResultRanker,
    ctx: &SessionCtx<'_>,
) {
    if idx >= state.ranked_prefix && !state.matches.is_empty() {
        let target_k = (idx + 1).min(state.matches.len());
        state.ranked_prefix = ranker.rank_top_k(
            &mut state.matches,
            target_k,
            &ctx.tiebreaks,
            ctx.search_cfg.sort,
        );
    }
}

/// Lazily ranks enough of the prefix to cover the visible viewport plus one page,
/// marking `state.dirty` whenever ranking advances into the visible viewport.
pub(super) fn ensure_viewport_ranked(
    state: &mut SessionState,
    list_rows: usize,
    ranker: &dyn ResultRanker,
    ctx: &SessionCtx<'_>,
) {
    let needed_rank = state
        .scroll_offset
        .saturating_add(list_rows)
        .min(state.matches.len());
    if needed_rank > state.ranked_prefix && !state.matches.is_empty() {
        let prev_prefix = state.ranked_prefix;
        let target_k = needed_rank
            .saturating_add(list_rows)
            .min(state.matches.len());
        state.ranked_prefix = ranker.rank_top_k(
            &mut state.matches,
            target_k,
            &ctx.tiebreaks,
            ctx.search_cfg.sort,
        );
        if state.ranked_prefix > prev_prefix {
            state.dirty = true;
        }
    }
}

pub(super) fn collect_accepted_items(
    state: &mut SessionState,
    ctx: &SessionCtx<'_>,
    ranker: &dyn ResultRanker,
) -> Vec<Vec<u8>> {
    if ctx.ui_cfg.multi && !state.selected_order.is_empty() {
        let mut out = Vec::with_capacity(state.selected_order.len());
        for &idx in &state.selected_order {
            let seq = span_seq(idx, ctx.search_cfg.tac);
            if let Some(&sp) = state.all_spans.get(seq) {
                out.push(format_accepted_item(
                    state.arena.get_bytes(sp),
                    ctx.search_cfg.ansi,
                ));
            }
        }
        return out;
    }
    if state.matches.is_empty() {
        return Vec::new();
    }
    ensure_ranked_at(state, state.cursor_pos, ranker, ctx);
    let raw = state
        .arena
        .get_bytes(state.matches[state.cursor_pos].span());
    vec![format_accepted_item(raw, ctx.search_cfg.ansi)]
}

pub(super) fn expand_for_state(
    template: &str,
    state: &mut SessionState,
    ctx: &SessionCtx<'_>,
    ranker: &dyn ResultRanker,
) -> ExpandedCommand {
    ensure_ranked_at(state, state.cursor_pos, ranker, ctx);
    let current = state.matches.get(state.cursor_pos).map(|m| {
        let seq = span_seq(m.item_index, ctx.search_cfg.tac) as u32;
        (seq, state.arena.get_bytes(m.span()))
    });
    let mut selected_buf: Vec<(u32, &[u8])> = Vec::with_capacity(state.selected_order.len());
    for &idx in &state.selected_order {
        let seq = span_seq(idx, ctx.search_cfg.tac);
        if let Some(&sp) = state.all_spans.get(seq) {
            selected_buf.push((seq as u32, state.arena.get_bytes(sp)));
        }
    }
    let ph = PlaceholderContext {
        query: &state.query,
        current,
        selected: &selected_buf,
        delimiter: &ctx.search_cfg.field_transform.delimiter,
        ansi: ctx.search_cfg.ansi,
    };
    expand_template(template, &ph)
}

fn score_spans_for_interactive(
    arena: &CorpusArena,
    spans: &[ItemSpan],
    plan: &QueryPlan,
    ctx: &SessionCtx<'_>,
    evaluator: &dyn PlanEvaluator,
) -> Vec<ScoredItem> {
    let eval_ctx = EvalCtx {
        plan,
        scheme: ctx.search_cfg.scheme,
        needs_pathname: ctx.needs_pathname,
        trim_begin: ctx.trim_begin,
        needs_span: true,
        evaluator,
    };
    if ctx.search_cfg.has_line_transforms() {
        return score_spans_parallel_transformed(
            arena,
            spans,
            &eval_ctx,
            ctx.search_cfg,
            ctx.threads,
        );
    }
    score_spans_parallel(arena, spans, &eval_ctx, ctx.threads)
}

/// Recomputes `state.matches` for `state.current_plan`, narrowing against
/// `state.prev_match_spans` whenever `compiler.refinement_relation` proves
/// monotonicity, and resets `indexed_up_to` and `ranked_prefix`.
pub(super) fn recompute_matches(
    state: &mut SessionState,
    compiler: &dyn QueryCompiler,
    evaluator: &dyn PlanEvaluator,
    ctx: &SessionCtx<'_>,
    cache_hits: &mut usize,
) {
    if state.current_plan.is_empty() {
        state.matches.clear();
        state.matches.reserve(state.all_spans.len());
        if ctx.search_cfg.tac {
            for &sp in state.all_spans.iter().rev() {
                state.matches.push(unscored_item(sp));
            }
        } else {
            for &sp in &state.all_spans {
                state.matches.push(unscored_item(sp));
            }
        }
        state.indexed_up_to = state.all_spans.len();
        state.ranked_prefix = 0;
        return;
    }

    if let Some(prev) = state.prev_plan.as_ref() {
        let rel = compiler.refinement_relation(prev, &state.current_plan);
        if rel == RefinementRelation::Equivalent
            && prev == &state.current_plan
            && state.indexed_up_to == state.all_spans.len()
        {
            *cache_hits += 1;
            state.ranked_prefix = 0;
            return;
        }
        if matches!(
            rel,
            RefinementRelation::StrictRefinement | RefinementRelation::Equivalent
        ) {
            // M(next) is a subset of M(prev): rescore previous matches plus any unindexed tail.
            *cache_hits += 1;
            let mut next_matches = score_spans_for_interactive(
                &state.arena,
                &state.prev_match_spans,
                &state.current_plan,
                ctx,
                evaluator,
            );
            if state.indexed_up_to < state.all_spans.len() {
                let tail = score_spans_for_interactive(
                    &state.arena,
                    &state.all_spans[state.indexed_up_to..],
                    &state.current_plan,
                    ctx,
                    evaluator,
                );
                next_matches.extend(tail);
            }
            state.matches = next_matches;
            state.indexed_up_to = state.all_spans.len();
            state.ranked_prefix = 0;
            return;
        }
    }

    state.matches = score_spans_for_interactive(
        &state.arena,
        &state.all_spans,
        &state.current_plan,
        ctx,
        evaluator,
    );
    state.indexed_up_to = state.all_spans.len();
    state.ranked_prefix = 0;
}

/// Applies query line-editing keys, returning `true` if `state.query` changed.
pub(super) fn handle_query_edit_key(key: KeyCode, state: &mut SessionState) -> bool {
    match key {
        KeyCode::Char(c) => {
            state.query.insert(state.cursor_byte, c);
            state.cursor_byte += c.len_utf8();
            true
        }
        KeyCode::Backspace | KeyCode::CtrlH => {
            if state.cursor_byte > 0 {
                let prev = prev_char_boundary(&state.query, state.cursor_byte);
                state.query.drain(prev..state.cursor_byte);
                state.cursor_byte = prev;
                return true;
            }
            false
        }
        KeyCode::Delete => {
            if state.cursor_byte < state.query.len() {
                let next = next_char_boundary(&state.query, state.cursor_byte);
                state.query.drain(state.cursor_byte..next);
                return true;
            }
            false
        }
        KeyCode::Left | KeyCode::CtrlB => {
            state.cursor_byte = prev_char_boundary(&state.query, state.cursor_byte);
            state.dirty = true;
            false
        }
        KeyCode::Right | KeyCode::CtrlF => {
            state.cursor_byte = next_char_boundary(&state.query, state.cursor_byte);
            state.dirty = true;
            false
        }
        KeyCode::Home | KeyCode::CtrlA => {
            state.cursor_byte = 0;
            state.dirty = true;
            false
        }
        KeyCode::End | KeyCode::CtrlE => {
            state.cursor_byte = state.query.len();
            state.dirty = true;
            false
        }
        KeyCode::CtrlU => {
            if state.cursor_byte > 0 {
                state.query.drain(..state.cursor_byte);
                state.cursor_byte = 0;
                return true;
            }
            false
        }
        KeyCode::CtrlW | KeyCode::AltBackspace => delete_word_backward(state),
        _ => false,
    }
}

fn delete_word_backward(state: &mut SessionState) -> bool {
    if state.cursor_byte == 0 {
        return false;
    }
    let prefix = &state.query[..state.cursor_byte];
    let mut cut = state.cursor_byte;
    let mut in_word = false;
    for (idx, ch) in prefix.char_indices().rev() {
        if ch.is_whitespace() {
            if in_word {
                break;
            }
            cut = idx;
        } else {
            in_word = true;
            cut = idx;
        }
    }
    state.query.drain(cut..state.cursor_byte);
    state.cursor_byte = cut;
    true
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
