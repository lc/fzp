//! Interactive terminal UI controller and event loop.
//!
//! Splits responsibilities across submodules:
//! - `mod`: controller entrypoints, lazy TTY open, RAII teardown, event loop, frame rendering
//! - `matches`: compact per-chunk payloads (`Indices`/`Slim`/`Full`) and 4 B/item `ActiveMatches`
//! - `cache`: bounded two-level LRU `QueryChunkCache` and sealed `CachedTopK`
//! - `chunk_scan`: raw/projected NEON chunk scanning and dual-capped cooperative cancellation
//! - `search`: unified `SearchCore` driving `MatcherPool`, `ChunkProjection`, and L1 top-K
//! - `engine`: `MatcherCoordinator`, `AsyncSearchEngine`, and `SessionEngine`
//! - `ingestor`: background `Ingestor` thread and Bounded Coalescing Tail (`TailBuilder`)
//! - `state`: session state, configuration context, adaptive inline height, one-shot auto-exit
//! - `actions`: `--bind` event dispatch, default keys, `SyncNeed` barriers, selection, subprocesses
//! - `preview_sync`: preview placeholder dependency analysis, async synchronization, and scrolling
//! - `query`: stream ingestion, query editing, causal barriers, and item formatting

mod actions;
pub(crate) mod cache;
mod chunk_scan;
pub(crate) mod engine;
#[cfg(unix)]
pub(crate) mod ingestor;
mod matches;
mod preview_sync;
mod query;
pub(crate) mod search;
mod state;
#[cfg(test)]
mod tests;

use std::io;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{mpsc, Arc};
use std::time::{Duration, Instant};

use crate::domain::{BindAction, BindEvent, SearchConfig, WalkedBatch};
pub use crate::domain::{InteractiveConfig, LayoutMode};
use crate::ingest::CorpusArena;
#[cfg(unix)]
use crate::ports::KeyCode;
use crate::ports::{
    ActionExecutor, PlanEvaluator, PreviewRunner, QueryCompiler, ResultRanker, TermEvent, TermSize,
    TerminalBackend,
};
#[cfg(unix)]
use crate::sys_poll::WakePipe;

use super::render::{render_frame, MatchWindow, PreviewView, RenderView, VisibleMatch};

use actions::find_binding;
use cache::CACHED_TOPK_MAX_ITEMS;
use query::{
    clamp_viewport, collect_accepted_items, drain_stream_batches, ensure_ranked_at,
    ensure_viewport_ranked, poll_async_results, pre_drain_for_auto_exit, recompute_matches,
    satisfy_sync_need, SyncNeed,
};
#[cfg(unix)]
use query::{handle_query_edit_key, is_pure_edit_key};
use search::SearchCore;
use state::{
    compute_frame_geometry, resolve_screen_mode, try_auto_exit, update_adaptive_height,
    FrameGeometry, FrameScratch, InitialInput, SessionCtx, SessionState,
};

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum InteractiveOutcome {
    Selected(Vec<Vec<u8>>),
    NoMatch,
    Aborted,
}

/// Interactive terminal UI controller.
///
/// Streams background batches into immutable `ItemChunk` snapshots while running, narrows
/// and reuses cached per-chunk query results via `QueryChunkCache` and a persistent
/// `MatcherPool`, ranks the viewport via L1 top-K heaps, drives OS-multiplexed async search
/// and preview wakeups via `WakePipe`, and delegates frame layout to `render`.
pub struct InteractiveController {
    compiler: Arc<dyn QueryCompiler>,
    evaluator: Arc<dyn PlanEvaluator>,
    ranker: Arc<dyn ResultRanker>,
    preview_runner: Option<Box<dyn PreviewRunner>>,
    action_executor: Option<Arc<dyn ActionExecutor>>,
    /// Number of query updates served from the refinement/exact chunk cache.
    pub refinement_cache_hits: usize,
    /// Query text at the moment the session exited (used by `--print-query`).
    pub last_query: String,
    /// Matched `--expect` key name if the session exited via an expected key.
    pub last_expect_key: Option<String>,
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
            preview_runner: None,
            action_executor: None,
            refinement_cache_hits: 0,
            last_query: String::new(),
            last_expect_key: None,
        }
    }

    pub fn with_preview_runner(mut self, runner: Box<dyn PreviewRunner>) -> Self {
        self.preview_runner = Some(runner);
        self
    }

    pub fn with_action_executor(mut self, executor: Arc<dyn ActionExecutor>) -> Self {
        self.action_executor = Some(executor);
        self
    }

    /// Run an interactive session over a pre-loaded corpus.
    pub fn run_static(
        &mut self,
        backend: &mut dyn TerminalBackend,
        corpus: CorpusArena,
        search_cfg: &SearchConfig,
        ui_cfg: &InteractiveConfig,
    ) -> io::Result<InteractiveOutcome> {
        let (snapshot, header_lines) =
            corpus.into_snapshot(search_cfg.delimiter, search_cfg.header_lines, 0);
        let input = InitialInput {
            snapshot,
            header_lines,
            rx: None,
            cancel: Arc::new(AtomicBool::new(false)),
        };
        let ctx = SessionCtx::new(search_cfg, ui_cfg);
        self.run_with_backend(backend, input, &ctx)
    }

    /// Run an interactive session while streaming batches from a background source.
    pub fn run_streaming(
        &mut self,
        backend: &mut dyn TerminalBackend,
        rx: mpsc::Receiver<WalkedBatch>,
        cancel: Arc<AtomicBool>,
        search_cfg: &SearchConfig,
        ui_cfg: &InteractiveConfig,
    ) -> io::Result<InteractiveOutcome> {
        let input = InitialInput::streaming(rx, cancel);
        let ctx = SessionCtx::new(search_cfg, ui_cfg);
        self.run_with_backend(backend, input, &ctx)
    }

    /// Run a streaming interactive session, opening the terminal backend lazily only after
    /// one-shot `-1`/`-0` auto-exit checks do not settle the session.
    pub fn run_streaming_lazy<F>(
        &mut self,
        open_backend: F,
        rx: mpsc::Receiver<WalkedBatch>,
        cancel: Arc<AtomicBool>,
        search_cfg: &SearchConfig,
        ui_cfg: &InteractiveConfig,
    ) -> io::Result<InteractiveOutcome>
    where
        F: FnOnce() -> io::Result<Box<dyn TerminalBackend>>,
    {
        let input = InitialInput::streaming(rx, cancel);
        let ctx = SessionCtx::new(search_cfg, ui_cfg);
        let mut state = self.prepare_state(input, TermSize { cols: 80, rows: 24 }, &ctx);
        if let Some(outcome) = try_auto_exit(&state, &ctx) {
            self.cleanup_without_raw_mode(state);
            return Ok(outcome);
        }
        state.auto_exit_armed = false;

        let mut backend = match open_backend() {
            Ok(b) => b,
            Err(err) => {
                self.cleanup_without_raw_mode(state);
                return Err(err);
            }
        };
        state.term_size = backend.size();
        self.run_interactive_session(&mut *backend, state, &ctx)
    }

    fn prepare_state(
        &mut self,
        input: InitialInput,
        term_size: TermSize,
        ctx: &SessionCtx<'_>,
    ) -> SessionState {
        self.last_query.clear();
        self.last_expect_key = None;

        let initial_plan = self
            .compiler
            .compile(&ctx.ui_cfg.initial_query, ctx.search_cfg);
        let search = SearchCore::new(
            Arc::clone(&self.compiler),
            Arc::clone(&self.evaluator),
            Arc::clone(&self.ranker),
            ctx.search_cfg.clone(),
            ctx.tiebreaks.clone(),
            ctx.threads,
        );
        let mut state = SessionState::new(input, search, initial_plan, term_size, ctx.ui_cfg);

        recompute_matches(&mut state, CACHED_TOPK_MAX_ITEMS);
        if state.auto_exit_armed && !state.stream_done() {
            pre_drain_for_auto_exit(&mut state, ctx);
        }
        state
    }

    fn cleanup_without_raw_mode(&mut self, mut state: SessionState) {
        self.refinement_cache_hits += state.engine.refinement_cache_hits();
        self.last_query = state.query;
        state.cancel.store(true, Ordering::Release);
        state.engine.cancel_now();
        if let Some(ref mut runner) = self.preview_runner {
            runner.set_on_update(None);
            runner.cancel();
        }
        if let Some(ref exec) = self.action_executor {
            exec.cancel_reloads();
        }
        state.engine.shutdown_and_join();
    }

    fn run_with_backend(
        &mut self,
        backend: &mut dyn TerminalBackend,
        input: InitialInput,
        ctx: &SessionCtx<'_>,
    ) -> io::Result<InteractiveOutcome> {
        let mut state = self.prepare_state(input, backend.size(), ctx);
        if let Some(outcome) = try_auto_exit(&state, ctx) {
            self.cleanup_without_raw_mode(state);
            return Ok(outcome);
        }
        state.auto_exit_armed = false;
        self.run_interactive_session(backend, state, ctx)
    }

    fn run_interactive_session(
        &mut self,
        backend: &mut dyn TerminalBackend,
        state: SessionState,
        ctx: &SessionCtx<'_>,
    ) -> io::Result<InteractiveOutcome> {
        let mut guard = SessionGuard {
            controller: self,
            backend,
            state,
            raw_mode_entered: false,
            #[cfg(unix)]
            waker_attached: false,
        };

        guard
            .backend
            .set_screen_mode(resolve_screen_mode(guard.state.term_size.rows, ctx.ui_cfg));
        guard.backend.enter_raw_mode()?;
        guard.raw_mode_entered = true;
        guard.state.term_size = guard.backend.size();

        let mut scratch = FrameScratch::new();
        if let Some(out) =
            guard
                .controller
                .run_startup_hooks(&mut guard.state, guard.backend, ctx)?
        {
            return Ok(out);
        }

        #[cfg(unix)]
        if let Ok(wake_pipe) = WakePipe::new() {
            let wake_handle = wake_pipe.handle();
            if guard.backend.attach_waker(Some(wake_pipe)) {
                guard.waker_attached = true;
                guard
                    .state
                    .promote_to_async(wake_handle.clone(), ctx.search_cfg.header_lines);
                if let Some(ref mut runner) = guard.controller.preview_runner {
                    runner.set_on_update(Some(Arc::new(move || wake_handle.wake())));
                }
            }
        }

        guard
            .controller
            .run_event_loop(&mut guard.state, guard.backend, ctx, &mut scratch)
    }

    fn run_startup_hooks(
        &mut self,
        state: &mut SessionState,
        backend: &mut dyn TerminalBackend,
        ctx: &SessionCtx<'_>,
    ) -> io::Result<Option<InteractiveOutcome>> {
        if let Some(out) = self.dispatch_event(&BindEvent::Start, state, backend, ctx, 0)? {
            return Ok(Some(out));
        }
        if state.stream_done() && !state.load_event_fired {
            state.load_event_fired = true;
            if let Some(out) = self.dispatch_event(&BindEvent::Load, state, backend, ctx, 0)? {
                return Ok(Some(out));
            }
        }
        Ok(None)
    }

    fn run_event_loop(
        &mut self,
        state: &mut SessionState,
        backend: &mut dyn TerminalBackend,
        ctx: &SessionCtx<'_>,
        scratch: &mut FrameScratch,
    ) -> io::Result<InteractiveOutcome> {
        const STREAM_FRAME_INTERVAL: Duration = Duration::from_millis(16);
        let mut last_render: Option<Instant> = None;
        let mut idle_stream_ticks: u8 = 0;
        let mut force_echo_render = false;

        loop {
            let mut got_new = false;
            let mut more_pending = false;

            if state.is_async() {
                if poll_async_results(state) {
                    got_new = true;
                }
                #[cfg(unix)]
                if state.engine.coordinator_panicked() {
                    return Err(io::Error::other("interactive matcher coordinator panicked"));
                }
            } else {
                let drain = drain_stream_batches(state, ctx);
                got_new = drain.got_new;
                more_pending = drain.more_pending;
                if got_new {
                    idle_stream_ticks = 0;
                }
            }

            if state.stream_done() && !state.load_event_fired {
                state.load_event_fired = true;
                if let Some(out) = self.dispatch_event(&BindEvent::Load, state, backend, ctx, 0)? {
                    return Ok(out);
                }
            }

            // Process any stashed non-edit key from input coalescing immediately without a
            // throwaway intermediate render (e.g., `Enter` right after a burst paste).
            if let Some(ev) = state.lookahead.pop_front() {
                let geom = compute_frame_geometry(state, backend, ctx.ui_cfg);
                if let Some(out) = self.handle_term_event(ev, state, backend, ctx, geom)? {
                    return Ok(out);
                }
                continue;
            }

            let defer_frame = !force_echo_render
                && (more_pending || (state.is_async() && !state.stream_done() && got_new))
                && last_render.is_some_and(|t| t.elapsed() < STREAM_FRAME_INTERVAL);
            if !state.is_async() && defer_frame {
                if let Some(event) = backend.poll_event(0)? {
                    let geom = compute_frame_geometry(state, backend, ctx.ui_cfg);
                    clamp_viewport(state, geom.list_rows);
                    ensure_viewport_ranked(state, geom.list_rows);
                    if let Some(out) = self.handle_term_event(event, state, backend, ctx, geom)? {
                        return Ok(out);
                    }
                }
                continue;
            }

            update_adaptive_height(state, backend, ctx.ui_cfg)?;

            let geom = compute_frame_geometry(state, backend, ctx.ui_cfg);
            clamp_viewport(state, geom.list_rows);
            ensure_viewport_ranked(state, geom.list_rows);

            if let Some(out) = self.fire_reactive_events(state, backend, ctx)? {
                return Ok(out);
            }

            update_adaptive_height(state, backend, ctx.ui_cfg)?;
            let geom = compute_frame_geometry(state, backend, ctx.ui_cfg);
            clamp_viewport(state, geom.list_rows);
            ensure_viewport_ranked(state, geom.list_rows);
            if state.is_settled() && !state.active_matches.is_empty() {
                ensure_ranked_at(state, state.cursor_pos);
            }
            self.sync_preview(state, ctx, geom.preview_rows);

            let should_render = state.dirty && (force_echo_render || !defer_frame);
            if should_render {
                self.render_if_dirty(state, backend, ctx, geom, scratch)?;
                last_render = Some(Instant::now());
                force_echo_render = false;
            }

            let poll_ms = if state.is_async() {
                if state.dirty && defer_frame {
                    let rem = last_render
                        .map(|t| STREAM_FRAME_INTERVAL.saturating_sub(t.elapsed()))
                        .unwrap_or(Duration::ZERO);
                    (rem.as_millis() as i32).clamp(1, 16)
                } else {
                    -1
                }
            } else if more_pending {
                0
            } else if !state.stream_done() {
                if got_new || idle_stream_ticks < 4 {
                    idle_stream_ticks = idle_stream_ticks.saturating_add(1);
                    1
                } else {
                    15
                }
            } else if state.preview_running {
                15
            } else {
                50
            };

            let Some(event) = backend.poll_event(poll_ms)? else {
                continue;
            };

            #[cfg(unix)]
            let event = if state.is_async() {
                match self.try_coalesce_edit_burst(event, state, backend, ctx)? {
                    CoalesceResult::Coalesced(Some(out)) => return Ok(out),
                    CoalesceResult::Coalesced(None) => {
                        force_echo_render = state.lookahead.is_empty();
                        continue;
                    }
                    CoalesceResult::NotCoalescable(ev) => ev,
                }
            } else {
                event
            };

            if let Some(out) = self.handle_term_event(event, state, backend, ctx, geom)? {
                return Ok(out);
            }
        }
    }

    /// In `Async` mode, coalesces up to 256 immediately buffered pure-edit keystrokes into a
    /// single query submission, stashing any non-edit stop event in `state.lookahead`.
    #[cfg(unix)]
    fn try_coalesce_edit_burst(
        &mut self,
        first: TermEvent,
        state: &mut SessionState,
        backend: &mut dyn TerminalBackend,
        ctx: &SessionCtx<'_>,
    ) -> io::Result<CoalesceResult> {
        let change_bound = find_binding(ctx.ui_cfg, &BindEvent::Change).is_some();
        let is_coalescable = |key: KeyCode, query: &str| -> bool {
            !change_bound
                && ctx.ui_cfg.expect_match(key).is_none()
                && find_binding(ctx.ui_cfg, &BindEvent::Key(key)).is_none()
                && is_pure_edit_key(key, query)
        };

        let first_key = match first {
            TermEvent::Key(k) if is_coalescable(k, &state.query) => k,
            other => return Ok(CoalesceResult::NotCoalescable(other)),
        };

        let mut query_changed = apply_edit_key_with_ctrl_d(first_key, state);
        for _ in 1..256 {
            let Some(next_ev) = backend.try_poll_buffered_event()? else {
                break;
            };
            match next_ev {
                TermEvent::Key(k) if is_coalescable(k, &state.query) => {
                    query_changed |= apply_edit_key_with_ctrl_d(k, state);
                }
                stop_ev => {
                    state.lookahead.push_back(stop_ev);
                    break;
                }
            }
        }

        let outcome = if query_changed {
            self.on_query_changed(state, backend, ctx, 0)?
        } else {
            None
        };
        Ok(CoalesceResult::Coalesced(outcome))
    }

    fn render_if_dirty(
        &self,
        state: &mut SessionState,
        backend: &mut dyn TerminalBackend,
        ctx: &SessionCtx<'_>,
        geom: FrameGeometry,
        scratch: &mut FrameScratch,
    ) -> io::Result<()> {
        if !state.dirty {
            return Ok(());
        }

        let preview_view = ctx.ui_cfg.preview.as_ref().map(|spec| PreviewView {
            lines: &state.preview_lines,
            scroll: state.preview_scroll,
            running: state.preview_running,
            hidden: state.preview_hidden,
            spec: &spec.window,
        });
        let total_matches = state.active_matches.len();
        let offset = state.scroll_offset;
        let end = offset.saturating_add(geom.list_rows).min(total_matches);
        let tac = ctx.search_cfg.tac;
        scratch.visible_rows.clear();
        for rank in offset..end {
            if let Some(seq) = state.active_matches.seq_at(rank, tac) {
                if let Some(span) = state.snapshot.span_for_seq(seq) {
                    scratch
                        .visible_rows
                        .push(VisibleMatch { item_id: seq, span });
                }
            }
        }
        let view = RenderView {
            size: state.term_size,
            origin_row: geom.origin_row,
            effective_rows: geom.effective_rows,
            ui_cfg: ctx.ui_cfg,
            search_cfg: ctx.search_cfg,
            prompt: &state.prompt,
            query: &state.query,
            cursor_byte: state.cursor_byte,
            plan: &state.current_plan,
            corpus: state.snapshot.as_ref(),
            header_lines: &state.header_lines,
            matches: MatchWindow {
                total_matches,
                offset,
                rows: &scratch.visible_rows,
            },
            total_items: state.snapshot.total_items(),
            stream_done: state.stream_done(),
            cursor_pos: state.cursor_pos,
            scroll_offset: state.scroll_offset,
            selected: &state.selected_set,
            preview: preview_view,
        };
        render_frame(
            &mut scratch.frame_buf,
            &view,
            self.evaluator.as_ref(),
            &mut scratch.trace_scratch,
        );
        backend.write_frame(&scratch.frame_buf)?;
        state.dirty = false;
        Ok(())
    }

    fn handle_term_event(
        &mut self,
        event: TermEvent,
        state: &mut SessionState,
        backend: &mut dyn TerminalBackend,
        ctx: &SessionCtx<'_>,
        geom: FrameGeometry,
    ) -> io::Result<Option<InteractiveOutcome>> {
        match event {
            TermEvent::Resize(sz) => {
                state.term_size = sz;
                state.last_adaptive_rows = 0;
                state.dirty = true;
                Ok(None)
            }
            TermEvent::Key(key) => {
                if let Some(name) = ctx.ui_cfg.expect_match(key) {
                    if !ctx.ui_cfg.multi || state.selected_order.is_empty() {
                        satisfy_sync_need(
                            state,
                            SyncNeed::FreshTop(state.cursor_pos.saturating_add(1)),
                        )?;
                    }
                    self.last_expect_key = Some(name.to_string());
                    if !state.has_accepted_items(ctx.ui_cfg) {
                        return Ok(Some(InteractiveOutcome::NoMatch));
                    }
                    let items = collect_accepted_items(state, ctx);
                    return Ok(Some(InteractiveOutcome::Selected(items)));
                }

                if let Some(actions) =
                    find_binding(ctx.ui_cfg, &BindEvent::Key(key)).map(<[BindAction]>::to_vec)
                {
                    return self.execute_action_chain(&actions, state, backend, ctx, 0);
                }

                self.handle_default_key(key, state, backend, ctx, geom)
            }
        }
    }
}

#[cfg(unix)]
enum CoalesceResult {
    NotCoalescable(TermEvent),
    Coalesced(Option<InteractiveOutcome>),
}

#[cfg(unix)]
#[inline]
fn apply_edit_key_with_ctrl_d(key: KeyCode, state: &mut SessionState) -> bool {
    if key == KeyCode::CtrlD {
        handle_query_edit_key(KeyCode::Delete, state)
    } else {
        handle_query_edit_key(key, state)
    }
}

/// RAII cleanup guard ensuring terminal raw mode, background stream cancellation,
/// preview workers, reload subprocesses, waker detachment, and engine teardown execute
/// in strict order on every exit path.
struct SessionGuard<'a> {
    controller: &'a mut InteractiveController,
    backend: &'a mut dyn TerminalBackend,
    state: SessionState,
    raw_mode_entered: bool,
    #[cfg(unix)]
    waker_attached: bool,
}

impl Drop for SessionGuard<'_> {
    fn drop(&mut self) {
        self.controller.refinement_cache_hits += self.state.engine.refinement_cache_hits();
        self.controller.last_query = std::mem::take(&mut self.state.query);
        self.state.cancel.store(true, Ordering::Release);
        self.state.engine.cancel_now();
        if let Some(ref mut runner) = self.controller.preview_runner {
            runner.set_on_update(None);
            runner.cancel();
        }
        if let Some(ref exec) = self.controller.action_executor {
            exec.cancel_reloads();
        }
        #[cfg(unix)]
        if self.waker_attached {
            let _ = self.backend.attach_waker(None);
        }
        if self.raw_mode_entered && !self.state.raw_mode_left {
            let _ = self.backend.leave_raw_mode();
        }
        self.state.engine.shutdown_and_join();
    }
}
