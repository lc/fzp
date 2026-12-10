//! Interactive terminal UI controller and event loop.
//!
//! Splits responsibilities across five modules:
//! - `mod`: controller entrypoints, lazy TTY open, RAII teardown, event loop, frame rendering
//! - `state`: session state, configuration context, adaptive inline height, one-shot auto-exit
//! - `actions`: `--bind` event dispatch, default key handling, selection, and subprocess actions
//! - `preview_sync`: preview placeholder dependency analysis, async synchronization, and monotonic scrolling
//! - `query`: static/streaming ingestion, query editing, incremental refinement, lazy ranking, formatting

mod actions;
mod preview_sync;
mod query;
mod state;
#[cfg(test)]
mod tests;

use std::io;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{mpsc, Arc};

use crate::domain::{BindAction, BindEvent, SearchConfig, WalkedBatch};
pub use crate::domain::{InteractiveConfig, LayoutMode};
use crate::ingest::CorpusArena;
use crate::ports::{
    ActionExecutor, PlanEvaluator, PreviewRunner, QueryCompiler, ResultRanker, TermEvent,
    TermSize, TerminalBackend,
};

use super::render::{render_frame, PreviewView, RenderView};

use actions::find_binding;
use query::{
    clamp_viewport, collect_accepted_items, drain_stream_batches, ensure_ranked_at,
    ensure_viewport_ranked, index_static_corpus, pre_drain_for_auto_exit, recompute_matches,
};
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
/// Streams background batches into the arena while running, narrows queries
/// against the previous match set when `compiler.refinement_relation` proves
/// monotonicity, ranks only the visible viewport via `rank_top_k`, drives
/// async previews and `--bind` actions, and delegates frame layout to `render`.
pub struct InteractiveController {
    compiler: Arc<dyn QueryCompiler>,
    evaluator: Arc<dyn PlanEvaluator>,
    ranker: Arc<dyn ResultRanker>,
    preview_runner: Option<Box<dyn PreviewRunner>>,
    action_executor: Option<Arc<dyn ActionExecutor>>,
    /// Number of query updates served from the incremental narrowing cache.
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
        let (all_spans, header_lines) = index_static_corpus(&corpus, search_cfg);
        let input = InitialInput {
            arena: corpus,
            all_spans,
            header_lines,
            rx: None,
            stream_done: true,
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
        let mut state = SessionState::new(input, initial_plan, term_size, ctx.ui_cfg);

        recompute_matches(
            &mut state,
            self.compiler.as_ref(),
            self.evaluator.as_ref(),
            ctx,
            &mut self.refinement_cache_hits,
        );
        if state.auto_exit_armed && !state.stream_done {
            pre_drain_for_auto_exit(&mut state, ctx, self.evaluator.as_ref());
        }
        state
    }

    fn cleanup_without_raw_mode(&mut self, state: SessionState) {
        self.last_query = state.query;
        state.cancel.store(true, Ordering::Relaxed);
        if let Some(ref mut runner) = self.preview_runner {
            runner.cancel();
        }
        if let Some(ref exec) = self.action_executor {
            exec.cancel_reloads();
        }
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
        if state.stream_done {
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
        loop {
            let stream_just_finished = drain_stream_batches(state, ctx, self.evaluator.as_ref());
            if stream_just_finished {
                if let Some(out) = self.dispatch_event(&BindEvent::Load, state, backend, ctx, 0)? {
                    return Ok(out);
                }
            }

            update_adaptive_height(state, backend, ctx.ui_cfg)?;

            let geom = compute_frame_geometry(state, backend, ctx.ui_cfg);
            clamp_viewport(state, geom.list_rows);
            ensure_viewport_ranked(state, geom.list_rows, self.ranker.as_ref(), ctx);

            // Fire reactive match-count and focus events after ranking settles.
            if let Some(out) = self.fire_reactive_events(state, backend, ctx)? {
                return Ok(out);
            }

            // Recompute adaptive height and geometry in case reactive hooks toggled preview,
            // ran a foreground command, or modified the match list.
            update_adaptive_height(state, backend, ctx.ui_cfg)?;
            let geom = compute_frame_geometry(state, backend, ctx.ui_cfg);
            clamp_viewport(state, geom.list_rows);
            ensure_viewport_ranked(state, geom.list_rows, self.ranker.as_ref(), ctx);
            if !state.matches.is_empty() {
                ensure_ranked_at(state, state.cursor_pos, self.ranker.as_ref(), ctx);
            }
            self.sync_preview(state, ctx, geom.preview_rows);
            self.render_if_dirty(state, backend, ctx, geom, scratch)?;

            let poll_ms = if !state.stream_done || state.preview_running {
                15
            } else {
                50
            };
            let Some(event) = backend.poll_event(poll_ms)? else {
                continue;
            };

            if let Some(out) = self.handle_term_event(event, state, backend, ctx, geom)? {
                return Ok(out);
            }
        }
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
            arena: &state.arena,
            header_lines: &state.header_lines,
            matches: &state.matches,
            total_items: state.all_spans.len(),
            stream_done: state.stream_done,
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
                    self.last_expect_key = Some(name.to_string());
                    if !state.has_accepted_items(ctx.ui_cfg) {
                        return Ok(Some(InteractiveOutcome::NoMatch));
                    }
                    let items = collect_accepted_items(state, ctx, self.ranker.as_ref());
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

/// RAII cleanup guard ensuring terminal raw mode, background stream cancellation,
/// preview workers, and reload subprocesses are torn down on every exit path.
struct SessionGuard<'a> {
    controller: &'a mut InteractiveController,
    backend: &'a mut dyn TerminalBackend,
    state: SessionState,
    raw_mode_entered: bool,
}

impl Drop for SessionGuard<'_> {
    fn drop(&mut self) {
        self.controller.last_query = std::mem::take(&mut self.state.query);
        self.state.cancel.store(true, Ordering::Relaxed);
        if let Some(ref mut runner) = self.controller.preview_runner {
            runner.cancel();
        }
        if let Some(ref exec) = self.controller.action_executor {
            exec.cancel_reloads();
        }
        if self.raw_mode_entered && !self.state.raw_mode_left {
            let _ = self.backend.leave_raw_mode();
        }
    }
}
