//! Interactive terminal UI controller and event loop.
//!
//! Splits responsibilities across three modules:
//! - `mod`: session lifecycle, event loop, adaptive inline geometry, frame rendering
//! - `actions`: `--bind` event dispatch, key navigation, selection, preview/subprocess actions
//! - `query`: static/streaming ingestion, query editing, incremental refinement, lazy ranking, formatting

mod actions;
mod query;

use std::collections::BTreeSet;
use std::io;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{mpsc, Arc};

use crate::domain::{
    BindAction, BindEvent, ItemSpan, PreviewPosition, QueryPlan, ScoredItem, SearchConfig,
    TiebreakCriterion, WalkedBatch,
};
pub use crate::domain::{InteractiveConfig, LayoutMode};
use crate::ingest::CorpusArena;
use crate::ports::{
    ActionExecutor, CorpusStore, MatcherScratch, PlanEvaluator, PreviewRunner, QueryCompiler,
    ResultRanker, ScreenMode, TermEvent, TermSize, TerminalBackend,
};
use crate::text::placeholder::ExpandedCommand;

use super::render::{compute_list_rows, compute_preview_rows, render_frame, PreviewView, RenderView};

use actions::find_binding;
use query::{
    clamp_viewport, collect_accepted_items, drain_stream_batches, ensure_ranked_at,
    ensure_viewport_ranked, format_accepted_item, index_static_corpus, recompute_matches,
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
        self.run_loop(backend, input, &ctx)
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
        let input = InitialInput {
            arena: CorpusArena::empty(),
            all_spans: Vec::new(),
            header_lines: Vec::new(),
            rx: Some(rx),
            stream_done: false,
            cancel,
        };
        let ctx = SessionCtx::new(search_cfg, ui_cfg);
        self.run_loop(backend, input, &ctx)
    }

    fn run_loop(
        &mut self,
        backend: &mut dyn TerminalBackend,
        input: InitialInput,
        ctx: &SessionCtx<'_>,
    ) -> io::Result<InteractiveOutcome> {
        self.last_query.clear();
        self.last_expect_key = None;

        let initial_plan = self
            .compiler
            .compile(&ctx.ui_cfg.initial_query, ctx.search_cfg);
        let mut state = SessionState::new(input, initial_plan, backend.size(), ctx.ui_cfg);

        recompute_matches(
            &mut state,
            self.compiler.as_ref(),
            self.evaluator.as_ref(),
            ctx,
            &mut self.refinement_cache_hits,
        );

        // Honor -0 / -1 before entering raw mode when all input is loaded and no `start` hook runs.
        if state.stream_done && find_binding(ctx.ui_cfg, &BindEvent::Start).is_none() {
            if let Some(outcome) = try_auto_exit(&state, ctx) {
                self.last_query = state.query;
                return Ok(outcome);
            }
        }

        backend.set_screen_mode(resolve_screen_mode(state.term_size.rows, ctx.ui_cfg));
        backend.enter_raw_mode()?;
        state.term_size = backend.size();

        let mut scratch = FrameScratch::new();
        let outcome = if let Some(out) = self.run_startup_hooks(&mut state, backend, ctx)? {
            out
        } else {
            self.run_event_loop(&mut state, backend, ctx, &mut scratch)?
        };

        self.last_query = state.query;
        state.cancel.store(true, Ordering::Relaxed);
        if let Some(ref mut runner) = self.preview_runner {
            runner.cancel();
        }
        let _ = backend.leave_raw_mode();
        Ok(outcome)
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

            if let Some(out) = try_auto_exit(state, ctx) {
                return Ok(out);
            }

            update_adaptive_height(state, backend, ctx.ui_cfg)?;

            let geom = compute_frame_geometry(state, backend, ctx.ui_cfg);
            clamp_viewport(state, geom.list_rows);
            ensure_viewport_ranked(state, geom.list_rows, self.ranker.as_ref(), ctx);

            // Fire reactive match-count and focus events after ranking settles.
            if let Some(out) = self.fire_reactive_events(state, backend, ctx)? {
                return Ok(out);
            }

            clamp_viewport(state, geom.list_rows);
            let cur = state.cursor_pos;
            ensure_ranked_at(state, cur, self.ranker.as_ref(), ctx);
            self.sync_preview(state, ctx, geom.effective_rows);
            self.render_if_dirty(state, backend, ctx, geom, scratch)?;

            let poll_ms = if !state.stream_done || state.preview_running {
                15
            } else {
                50
            };
            let Some(event) = backend.poll_event(poll_ms)? else {
                continue;
            };

            if let Some(out) = self.handle_term_event(event, state, backend, ctx, geom.list_rows)? {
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
        list_rows: usize,
    ) -> io::Result<Option<InteractiveOutcome>> {
        match event {
            TermEvent::Resize(sz) => {
                state.term_size = sz;
                state.dirty = true;
                Ok(None)
            }
            TermEvent::Key(key) => {
                if ctx.ui_cfg.expect.contains(&key) {
                    self.last_expect_key = Some(key.fzf_name());
                    let items = collect_accepted_items(state, ctx, self.ranker.as_ref());
                    return Ok(Some(InteractiveOutcome::Selected(items)));
                }

                if let Some(actions) =
                    find_binding(ctx.ui_cfg, &BindEvent::Key(key)).map(<[BindAction]>::to_vec)
                {
                    return self.execute_action_chain(&actions, state, backend, ctx, 0);
                }

                self.handle_default_key(key, state, backend, ctx, list_rows)
            }
        }
    }
}

struct SessionCtx<'a> {
    search_cfg: &'a SearchConfig,
    ui_cfg: &'a InteractiveConfig,
    tiebreaks: Vec<TiebreakCriterion>,
    needs_pathname: bool,
    trim_begin: bool,
    threads: usize,
}

impl<'a> SessionCtx<'a> {
    fn new(search_cfg: &'a SearchConfig, ui_cfg: &'a InteractiveConfig) -> Self {
        let tiebreaks = search_cfg.effective_tiebreaks(ui_cfg.explicit_tiebreak);
        let needs_pathname = tiebreaks.contains(&TiebreakCriterion::Pathname);
        let trim_begin = tiebreaks.contains(&TiebreakCriterion::Begin)
            || tiebreaks.contains(&TiebreakCriterion::End);
        let threads = search_cfg.resolve_matcher_threads();
        Self {
            search_cfg,
            ui_cfg,
            tiebreaks,
            needs_pathname,
            trim_begin,
            threads,
        }
    }
}

struct InitialInput {
    arena: CorpusArena,
    all_spans: Vec<ItemSpan>,
    header_lines: Vec<Vec<u8>>,
    rx: Option<mpsc::Receiver<WalkedBatch>>,
    stream_done: bool,
    cancel: Arc<AtomicBool>,
}

#[derive(Clone, Copy)]
struct FrameGeometry {
    effective_rows: u16,
    origin_row: u16,
    list_rows: usize,
}

struct FrameScratch {
    frame_buf: Vec<u8>,
    trace_scratch: MatcherScratch,
}

impl FrameScratch {
    fn new() -> Self {
        Self {
            frame_buf: Vec::with_capacity(16 * 1024),
            trace_scratch: MatcherScratch::with_capacity(256),
        }
    }
}

struct SessionState {
    arena: CorpusArena,
    all_spans: Vec<ItemSpan>,
    header_lines: Vec<Vec<u8>>,
    next_seq: u32,
    rx: Option<mpsc::Receiver<WalkedBatch>>,
    stream_done: bool,
    cancel: Arc<AtomicBool>,
    prompt: String,
    query: String,
    cursor_byte: usize,
    current_plan: QueryPlan,
    matches: Vec<ScoredItem>,
    ranked_prefix: usize,
    cursor_pos: usize,
    scroll_offset: usize,
    selected_set: BTreeSet<u32>,
    selected_order: Vec<u32>,
    indexed_up_to: usize,
    prev_plan: Option<QueryPlan>,
    prev_match_spans: Vec<ItemSpan>,
    preview_hidden: bool,
    preview_gen: u64,
    last_preview_key: Option<(Option<u32>, String)>,
    preview_lines: Vec<Vec<u8>>,
    preview_scroll: usize,
    preview_running: bool,
    active_preview_cmd: Option<ExpandedCommand>,
    active_reload_cmd: Option<ExpandedCommand>,
    term_size: TermSize,
    last_adaptive_rows: u16,
    last_focus_index: Option<u32>,
    last_match_count: Option<usize>,
    dirty: bool,
    need_result_events: bool,
}

impl SessionState {
    fn new(
        input: InitialInput,
        initial_plan: QueryPlan,
        term_size: TermSize,
        ui_cfg: &InteractiveConfig,
    ) -> Self {
        let initial_query = ui_cfg.initial_query.clone();
        let preview_hidden = ui_cfg
            .preview
            .as_ref()
            .map(|p| p.window.hidden)
            .unwrap_or(true);
        let initial_preview_scroll = ui_cfg
            .preview
            .as_ref()
            .map(|p| p.window.scroll_offset)
            .unwrap_or(0);

        Self {
            next_seq: input.all_spans.len() as u32,
            arena: input.arena,
            all_spans: input.all_spans,
            header_lines: input.header_lines,
            rx: input.rx,
            stream_done: input.stream_done,
            cancel: input.cancel,
            prompt: ui_cfg.prompt.clone(),
            cursor_byte: initial_query.len(),
            query: initial_query,
            current_plan: initial_plan,
            matches: Vec::new(),
            ranked_prefix: 0,
            cursor_pos: 0,
            scroll_offset: 0,
            selected_set: BTreeSet::new(),
            selected_order: Vec::new(),
            indexed_up_to: 0,
            prev_plan: None,
            prev_match_spans: Vec::new(),
            preview_hidden,
            preview_gen: 0,
            last_preview_key: None,
            preview_lines: Vec::new(),
            preview_scroll: initial_preview_scroll,
            preview_running: false,
            active_preview_cmd: None,
            active_reload_cmd: None,
            term_size,
            last_adaptive_rows: 0,
            last_focus_index: None,
            last_match_count: None,
            dirty: true,
            need_result_events: true,
        }
    }

    fn reset_for_reload(
        &mut self,
        new_cancel: Arc<AtomicBool>,
        new_rx: mpsc::Receiver<WalkedBatch>,
        expanded: ExpandedCommand,
    ) {
        self.cancel = new_cancel;
        self.rx = Some(new_rx);
        self.arena = CorpusArena::empty();
        self.all_spans.clear();
        self.header_lines.clear();
        self.next_seq = 0;
        self.matches.clear();
        self.ranked_prefix = 0;
        self.cursor_pos = 0;
        self.scroll_offset = 0;
        self.selected_set.clear();
        self.selected_order.clear();
        self.indexed_up_to = 0;
        self.prev_plan = None;
        self.prev_match_spans.clear();
        self.stream_done = false;
        self.last_preview_key = None;
        self.last_focus_index = None;
        self.last_match_count = None;
        self.active_reload_cmd = Some(expanded);
        self.dirty = true;
        self.need_result_events = true;
    }
}

fn resolve_screen_mode(term_rows: u16, ui_cfg: &InteractiveConfig) -> ScreenMode {
    match ui_cfg.height.resolve_max_rows(term_rows, ui_cfg.min_height) {
        None => ScreenMode::Alternate,
        Some(max_rows) => {
            let chrome_min = ((ui_cfg.border.has_top() as u16)
                + (ui_cfg.border.has_bottom() as u16)
                + 2)
            .min(max_rows)
            .max(1);
            ScreenMode::Inline {
                max_rows,
                min_rows: if ui_cfg.height.is_adaptive() {
                    chrome_min
                } else {
                    ui_cfg.min_height.min(max_rows)
                },
                adaptive: ui_cfg.height.is_adaptive(),
            }
        }
    }
}

fn try_auto_exit(state: &SessionState, ctx: &SessionCtx<'_>) -> Option<InteractiveOutcome> {
    if !state.stream_done {
        return None;
    }
    if ctx.ui_cfg.exit_0 && state.matches.is_empty() {
        return Some(InteractiveOutcome::NoMatch);
    }
    if ctx.ui_cfg.select_1 && state.matches.len() == 1 {
        let bytes = format_accepted_item(
            state.arena.get_bytes(state.matches[0].span()),
            ctx.search_cfg.ansi,
        );
        return Some(InteractiveOutcome::Selected(vec![bytes]));
    }
    None
}

fn update_adaptive_height(
    state: &mut SessionState,
    backend: &mut dyn TerminalBackend,
    ui_cfg: &InteractiveConfig,
) -> io::Result<()> {
    if !ui_cfg.height.is_adaptive() {
        return Ok(());
    }
    let Some(max_rows) = ui_cfg
        .height
        .resolve_max_rows(state.term_size.rows, ui_cfg.min_height)
    else {
        return Ok(());
    };

    let border_rows =
        (ui_cfg.border.has_top() as usize) + (ui_cfg.border.has_bottom() as usize);
    let total_headers = ui_cfg.header.len() + state.header_lines.len();
    let preview_extra = match ui_cfg.preview.as_ref() {
        Some(spec) if !state.preview_hidden => match spec.window.position {
            PreviewPosition::Up | PreviewPosition::Down => {
                let pv_border = (spec.window.border.has_top() as usize)
                    + (spec.window.border.has_bottom() as usize);
                compute_preview_rows(state.term_size, max_rows, ui_cfg, state.preview_hidden)
                    + pv_border
            }
            PreviewPosition::Left | PreviewPosition::Right => 0,
        },
        _ => 0,
    };
    let needed = border_rows + 2 + total_headers + state.matches.len() + preview_extra;
    let chrome_min = (border_rows + 2).min(max_rows as usize).max(1);
    let target = needed.clamp(chrome_min, max_rows as usize).max(1) as u16;
    if target != state.last_adaptive_rows {
        backend.set_adaptive_rows(target)?;
        state.last_adaptive_rows = target;
        state.dirty = true;
    }
    Ok(())
}

fn compute_frame_geometry(
    state: &SessionState,
    backend: &dyn TerminalBackend,
    ui_cfg: &InteractiveConfig,
) -> FrameGeometry {
    let effective_rows = backend.effective_rows();
    let origin_row = backend.inline_origin_row();
    let list_rows = compute_list_rows(
        state.term_size,
        effective_rows,
        ui_cfg,
        state.header_lines.len(),
        state.preview_hidden,
    )
    .max(1);
    FrameGeometry {
        effective_rows,
        origin_row,
        list_rows,
    }
}
