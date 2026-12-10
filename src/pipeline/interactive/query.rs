//! Query editing, chunk-cached evaluation, causal `SyncNeed` barriers, stream ingestion,
//! and item formatting for interactive sessions.

use std::io;
use std::sync::{mpsc, Arc};

use crate::domain::WalkedBatch;
use crate::ingest::{CorpusSnapshot, ItemChunk};
use crate::ports::KeyCode;
use crate::text::ansi::strip_ansi_cow;
use crate::text::placeholder::{expand_template, ExpandedCommand, PlaceholderContext};

use super::cache::CACHED_TOPK_MAX_ITEMS;
use super::engine::SessionEngine;
use super::{SessionCtx, SessionState};

/// Synchronization requirement before executing an interactive key or `--bind` action.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum SyncNeed {
    /// Does not depend on fresh match results (e.g., Abort, query edits, prompt/preview controls).
    None,
    /// Requires fresh matches for `desired_version` covering at least top `k` ranks.
    FreshTop(usize),
    /// Requires fresh fully-ranked matches for `desired_version` (e.g., `Bottom`, `SelectAll`, `ToggleAll`).
    FreshFull,
}

/// Outcome of a non-blocking drain pass over the background input channel (`Sync` mode).
#[derive(Debug, Clone, Copy, Default)]
pub(super) struct DrainResult {
    pub(super) got_new: bool,
    pub(super) more_pending: bool,
}

/// Drains up to `max_headers - header_lines.len()` leading lines from `batch`,
/// appending remaining records as immutable sealed chunks into `snapshot`.
/// Returns `(headers_changed, items_added)`.
pub(super) fn push_walked_batch_into_snapshot(
    snapshot: &mut CorpusSnapshot,
    header_lines: &mut Vec<Vec<u8>>,
    mut batch: WalkedBatch,
    max_headers: usize,
) -> (bool, bool) {
    let headers_changed = extract_header_lines(&mut batch, header_lines, max_headers);
    if batch.spans.is_empty() {
        return (headers_changed, false);
    }
    let mut added = false;
    for chunk in ItemChunk::from_walked_batch(batch) {
        if snapshot.push_sealed_chunk(Arc::new(chunk)) {
            added = true;
        }
    }
    (headers_changed, added)
}

/// Non-blocking poll applying the latest `SearchResult` from `AsyncSearchEngine` (no-op in `Sync`).
/// Returns `true` if a new result was applied to `state`.
#[cfg(unix)]
pub(super) fn poll_async_results(state: &mut SessionState) -> bool {
    let res = match &state.engine {
        SessionEngine::Async(eng) => eng.poll_result(),
        _ => None,
    };
    let Some(res) = res else {
        return false;
    };
    apply_async_result(state, res);
    true
}

#[cfg(not(unix))]
pub(super) fn poll_async_results(_state: &mut SessionState) -> bool {
    false
}

#[cfg(unix)]
fn apply_async_result(state: &mut SessionState, res: super::engine::SearchResult) {
    if res.version.corpus_epoch != state.corpus_epoch {
        return;
    }
    state.snapshot = res.snapshot;
    if state.header_lines.as_slice() != res.header_lines.as_ref() {
        state.header_lines = res.header_lines.to_vec();
    }
    state.active_matches = res.matches;
    state.applied_version = res.version;
    state.dirty = true;
    state.need_result_events = true;
}

/// Ensures `state` satisfies `need` for `state.desired_version`.
///
/// O(1) no-op in steady state (`applied_version == desired_version` and `active_matches`
/// already covers `need_k`). Never waits for stream EOF on live/infinite streams.
/// Returns `Err` if the background matcher coordinator panicked so callers never accept or
/// execute external commands against stale results.
pub(super) fn satisfy_sync_need(state: &mut SessionState, need: SyncNeed) -> io::Result<()> {
    let need_k = match need {
        SyncNeed::None => return Ok(()),
        SyncNeed::FreshTop(k) => k.max(1),
        SyncNeed::FreshFull => usize::MAX,
    };

    let _ = poll_async_results(state);
    #[cfg(unix)]
    if state.engine.coordinator_panicked() {
        return Err(io::Error::other("interactive matcher coordinator panicked"));
    }
    if state.applied_version == state.desired_version && state.active_matches.covers_rank(need_k) {
        return Ok(());
    }

    match &mut state.engine {
        SessionEngine::Sync { .. } => {
            recompute_matches(state, need_k);
        }
        #[cfg(unix)]
        SessionEngine::Async(eng) => {
            let need_resubmit =
                state.applied_version == state.desired_version || need_k > CACHED_TOPK_MAX_ITEMS;
            if need_resubmit {
                state.desired_version.request_gen =
                    state.desired_version.request_gen.wrapping_add(1);
                eng.submit_query(state.desired_version, state.current_plan.clone(), need_k);
            }
            let target_ver = state.desired_version;
            let res = eng.wait_for(target_ver, need_k);
            if eng.coordinator_panicked() {
                return Err(io::Error::other("interactive matcher coordinator panicked"));
            }
            if let Some(res) = res {
                apply_async_result(state, res);
            }
        }
        #[cfg(unix)]
        SessionEngine::Transitioning => {}
    }
    Ok(())
}

/// Drains up to 64 available background batches in `Sync` mode without blocking the UI loop.
pub(super) fn drain_stream_batches(state: &mut SessionState, ctx: &SessionCtx<'_>) -> DrainResult {
    if state.stream_done() || state.is_async() {
        return DrainResult::default();
    }

    let receiver = match &mut state.engine {
        SessionEngine::Sync { rx, .. } => match rx.take() {
            Some(r) => r,
            None => return DrainResult::default(),
        },
        #[cfg(unix)]
        _ => return DrainResult::default(),
    };

    const MAX_DRAIN_BATCHES: usize = 64;
    let mut stream_just_finished = false;
    let mut got_new = false;
    let mut drained = 0usize;
    while drained < MAX_DRAIN_BATCHES {
        match receiver.try_recv() {
            Ok(batch) => {
                drained += 1;
                let (hdr, added) = SessionEngine::ingest_sync_batch(
                    Arc::make_mut(&mut state.snapshot),
                    &mut state.header_lines,
                    batch,
                    ctx.search_cfg.header_lines,
                );
                if hdr {
                    state.dirty = true;
                }
                if added {
                    got_new = true;
                }
            }
            Err(mpsc::TryRecvError::Empty) => break,
            Err(mpsc::TryRecvError::Disconnected) => {
                Arc::make_mut(&mut state.snapshot).stream_done = true;
                stream_just_finished = true;
                state.dirty = true;
                state.need_result_events = true;
                break;
            }
        }
    }
    let more_pending = !stream_just_finished && drained == MAX_DRAIN_BATCHES;
    if !stream_just_finished {
        match &mut state.engine {
            SessionEngine::Sync { rx, .. } => *rx = Some(receiver),
            #[cfg(unix)]
            _ => {}
        }
    }

    if got_new {
        recompute_matches(state, CACHED_TOPK_MAX_ITEMS);
        state.dirty = true;
        state.need_result_events = true;
    }

    DrainResult {
        got_new,
        more_pending,
    }
}

/// Blocking pre-drain used before opening/entering the interactive TUI when `-1`/`-0`
/// auto-exit is armed. Always runs synchronously on `SearchCore` before opening `/dev/tty`.
pub(super) fn pre_drain_for_auto_exit(state: &mut SessionState, ctx: &SessionCtx<'_>) {
    if !state.auto_exit_armed || state.stream_done() {
        return;
    }
    let receiver = match &mut state.engine {
        SessionEngine::Sync { rx, .. } => match rx.take() {
            Some(r) => r,
            None => return,
        },
        #[cfg(unix)]
        _ => return,
    };

    let stop_threshold = if ctx.ui_cfg.select_1 { 2 } else { 1 };
    while state.active_matches.len() < stop_threshold {
        match receiver.recv() {
            Ok(batch) => {
                let (hdr, added) = SessionEngine::ingest_sync_batch(
                    Arc::make_mut(&mut state.snapshot),
                    &mut state.header_lines,
                    batch,
                    ctx.search_cfg.header_lines,
                );
                if hdr {
                    state.dirty = true;
                }
                if added {
                    recompute_matches(state, CACHED_TOPK_MAX_ITEMS);
                    state.dirty = true;
                    state.need_result_events = true;
                }
            }
            Err(_) => {
                Arc::make_mut(&mut state.snapshot).stream_done = true;
                state.dirty = true;
                state.need_result_events = true;
                return;
            }
        }
    }

    match &mut state.engine {
        SessionEngine::Sync { rx, .. } => *rx = Some(receiver),
        #[cfg(unix)]
        _ => {}
    }
}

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
pub(super) fn format_accepted_item(raw: &[u8], ansi: bool) -> Vec<u8> {
    if ansi {
        strip_ansi_cow(raw).into_owned()
    } else {
        raw.to_vec()
    }
}

pub(super) fn clamp_viewport(state: &mut SessionState, list_rows: usize) {
    let rows = list_rows.max(1);
    let total = state.active_matches.len();
    if state.cursor_pos >= total {
        state.cursor_pos = total.saturating_sub(1);
    }
    let max_scroll = total.saturating_sub(rows);
    if state.scroll_offset > max_scroll {
        state.scroll_offset = max_scroll;
    }
    if state.cursor_pos < state.scroll_offset {
        state.scroll_offset = state.cursor_pos;
    } else if state.cursor_pos >= state.scroll_offset.saturating_add(rows) {
        state.scroll_offset = state.cursor_pos + 1 - rows;
    }
}

/// Ensures `state.active_matches` covers rank `idx` (O(1) no-op in steady state).
pub(super) fn ensure_ranked_at(state: &mut SessionState, idx: usize) {
    let total = state.active_matches.len();
    if total == 0 {
        return;
    }
    let target_k = (idx + 1).min(total);
    if !state.active_matches.covers_rank(target_k) {
        let _ = satisfy_sync_need(state, SyncNeed::FreshTop(target_k));
    }
}

/// Ensures `state.active_matches` covers the visible viewport plus one page.
pub(super) fn ensure_viewport_ranked(state: &mut SessionState, list_rows: usize) {
    if !state.is_settled() {
        return;
    }
    let total = state.active_matches.len();
    if total == 0 {
        return;
    }
    let needed = state.scroll_offset.saturating_add(list_rows).min(total);
    if !state.active_matches.covers_rank(needed) {
        let target_k = needed.saturating_add(list_rows).min(total);
        let _ = satisfy_sync_need(state, SyncNeed::FreshTop(target_k));
        state.dirty = true;
    }
}

/// Evaluates `state.current_plan` inline (`Sync`) or submits an async request (`Async`).
pub(super) fn recompute_matches(state: &mut SessionState, desired_k: usize) {
    match &mut state.engine {
        SessionEngine::Sync {
            search,
            search_cancel,
            ..
        } => {
            let epoch = search_cancel.current();
            if let Some(matches) = search.evaluate(
                &state.snapshot,
                &state.current_plan,
                desired_k,
                search_cancel,
                epoch,
            ) {
                state.active_matches = matches;
                state.applied_version = state.desired_version;
            }
        }
        #[cfg(unix)]
        SessionEngine::Async(eng) => {
            eng.submit_query(state.desired_version, state.current_plan.clone(), desired_k);
        }
        #[cfg(unix)]
        SessionEngine::Transitioning => {}
    }
}

pub(super) fn collect_accepted_items(
    state: &mut SessionState,
    ctx: &SessionCtx<'_>,
) -> Vec<Vec<u8>> {
    if ctx.ui_cfg.multi && !state.selected_order.is_empty() {
        let mut out = Vec::with_capacity(state.selected_order.len());
        for &seq in &state.selected_order {
            if let Some(raw) = state.snapshot.get_by_seq(seq) {
                out.push(format_accepted_item(raw, ctx.search_cfg.ansi));
            }
        }
        return out;
    }
    if state.active_matches.is_empty() {
        return Vec::new();
    }
    ensure_ranked_at(state, state.cursor_pos);
    let Some(seq) = state
        .active_matches
        .seq_at(state.cursor_pos, ctx.search_cfg.tac)
    else {
        return Vec::new();
    };
    let Some(raw) = state.snapshot.get_by_seq(seq) else {
        return Vec::new();
    };
    vec![format_accepted_item(raw, ctx.search_cfg.ansi)]
}

pub(super) fn expand_for_state(
    template: &str,
    state: &mut SessionState,
    ctx: &SessionCtx<'_>,
) -> ExpandedCommand {
    ensure_ranked_at(state, state.cursor_pos);
    let current = state
        .active_matches
        .seq_at(state.cursor_pos, ctx.search_cfg.tac)
        .and_then(|seq| state.snapshot.get_by_seq(seq).map(|raw| (seq, raw)));
    let mut selected_buf: Vec<(u32, &[u8])> = Vec::with_capacity(state.selected_order.len());
    for &seq in &state.selected_order {
        if let Some(raw) = state.snapshot.get_by_seq(seq) {
            selected_buf.push((seq, raw));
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

/// True iff `key` is a pure line-editing / prompt-cursor key given the current `query`.
/// Notably excludes `CtrlD` when `query.is_empty()` because `CtrlD` on empty query aborts.
#[cfg(unix)]
#[inline]
pub(super) fn is_pure_edit_key(key: KeyCode, query: &str) -> bool {
    match key {
        KeyCode::Char(_)
        | KeyCode::Backspace
        | KeyCode::CtrlH
        | KeyCode::Delete
        | KeyCode::Left
        | KeyCode::CtrlB
        | KeyCode::Right
        | KeyCode::CtrlF
        | KeyCode::Home
        | KeyCode::CtrlA
        | KeyCode::End
        | KeyCode::CtrlE
        | KeyCode::CtrlU
        | KeyCode::CtrlW
        | KeyCode::AltBackspace => true,
        KeyCode::CtrlD => !query.is_empty(),
        _ => false,
    }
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
