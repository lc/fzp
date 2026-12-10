//! Interactive session state, configuration context, adaptive inline height calculation,
//! and one-shot `-1`/`-0` auto-exit checks.

use std::collections::{BTreeSet, VecDeque};
use std::io;
use std::sync::atomic::AtomicBool;
use std::sync::{mpsc, Arc};

use crate::domain::{
    BindEvent, InteractiveConfig, PreviewPosition, QueryPlan, SearchConfig, TiebreakCriterion,
    WalkedBatch,
};
use crate::ingest::CorpusSnapshot;
use crate::ports::{MatcherScratch, ScreenMode, TermEvent, TermSize, TerminalBackend};
#[cfg(unix)]
use crate::sys_poll::WakeHandle;
use crate::text::placeholder::ExpandedCommand;

use super::super::render::{compute_list_rows_at, compute_preview_rows_at, VisibleMatch};
use super::actions::find_binding;
use super::cache::ActiveMatches;
use super::engine::{SearchVersion, SessionEngine};
use super::preview_sync::{preview_template_deps, PreviewDeps, PreviewKey};
use super::query::format_accepted_item;
use super::search::SearchCore;
use super::InteractiveOutcome;

pub(super) struct SessionCtx<'a> {
    pub(super) search_cfg: &'a SearchConfig,
    pub(super) ui_cfg: &'a InteractiveConfig,
    pub(super) tiebreaks: Vec<TiebreakCriterion>,
    pub(super) threads: usize,
    pub(super) preview_deps: PreviewDeps,
}

impl<'a> SessionCtx<'a> {
    pub(super) fn new(search_cfg: &'a SearchConfig, ui_cfg: &'a InteractiveConfig) -> Self {
        let tiebreaks = search_cfg.effective_tiebreaks(ui_cfg.explicit_tiebreak);
        let threads = search_cfg.resolve_matcher_threads();
        let preview_deps = ui_cfg
            .preview
            .as_ref()
            .map(|p| preview_template_deps(&p.command))
            .unwrap_or_default();
        Self {
            search_cfg,
            ui_cfg,
            tiebreaks,
            threads,
            preview_deps,
        }
    }
}

pub(super) struct InitialInput {
    pub(super) snapshot: CorpusSnapshot,
    pub(super) header_lines: Vec<Vec<u8>>,
    pub(super) rx: Option<mpsc::Receiver<WalkedBatch>>,
    pub(super) cancel: Arc<AtomicBool>,
}

impl InitialInput {
    pub(super) fn streaming(rx: mpsc::Receiver<WalkedBatch>, cancel: Arc<AtomicBool>) -> Self {
        Self {
            snapshot: CorpusSnapshot::empty(0, false),
            header_lines: Vec::new(),
            rx: Some(rx),
            cancel,
        }
    }
}

#[derive(Clone, Copy)]
pub(super) struct FrameGeometry {
    pub(super) effective_rows: u16,
    pub(super) origin_row: u16,
    pub(super) list_rows: usize,
    pub(super) preview_rows: usize,
}

pub(super) struct FrameScratch {
    pub(super) frame_buf: Vec<u8>,
    pub(super) trace_scratch: MatcherScratch,
    pub(super) visible_rows: Vec<VisibleMatch>,
}

impl FrameScratch {
    pub(super) fn new() -> Self {
        Self {
            frame_buf: Vec::with_capacity(16 * 1024),
            trace_scratch: MatcherScratch::with_capacity(256),
            visible_rows: Vec::with_capacity(64),
        }
    }
}

pub(super) struct SessionState {
    pub(super) corpus_epoch: u64,
    pub(super) desired_version: SearchVersion,
    pub(super) applied_version: SearchVersion,
    pub(super) snapshot: Arc<CorpusSnapshot>,
    pub(super) header_lines: Vec<Vec<u8>>,
    pub(super) cancel: Arc<AtomicBool>,
    pub(super) engine: SessionEngine,
    pub(super) lookahead: VecDeque<TermEvent>,
    pub(super) prompt: String,
    pub(super) query: String,
    pub(super) cursor_byte: usize,
    pub(super) current_plan: QueryPlan,
    pub(super) active_matches: ActiveMatches,
    pub(super) cursor_pos: usize,
    pub(super) scroll_offset: usize,
    /// Canonical 0-based `seq: u32` of selected items (independent of `--tac`).
    pub(super) selected_set: BTreeSet<u32>,
    /// Canonical 0-based `seq: u32` in user selection order.
    pub(super) selected_order: Vec<u32>,
    pub(super) preview_hidden: bool,
    pub(super) preview_gen: u64,
    pub(super) last_preview_key: Option<PreviewKey>,
    pub(super) preview_lines: Vec<Vec<u8>>,
    pub(super) preview_scroll: usize,
    pub(super) preview_user_scrolled: bool,
    pub(super) preview_running: bool,
    pub(super) active_preview_cmd: Option<ExpandedCommand>,
    pub(super) active_reload_cmd: Option<ExpandedCommand>,
    pub(super) term_size: TermSize,
    pub(super) last_adaptive_rows: u16,
    /// Canonical 0-based `seq: u32` of the last focused item.
    pub(super) last_focus_index: Option<u32>,
    pub(super) dirty: bool,
    pub(super) need_result_events: bool,
    pub(super) load_event_fired: bool,
    pub(super) auto_exit_armed: bool,
    pub(super) raw_mode_left: bool,
}

impl SessionState {
    pub(super) fn new(
        input: InitialInput,
        search: SearchCore,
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
        let auto_exit_armed =
            (ui_cfg.select_1 || ui_cfg.exit_0) && find_binding(ui_cfg, &BindEvent::Start).is_none();
        let epoch = input.snapshot.corpus_epoch;
        let initial_ver = SearchVersion {
            corpus_epoch: epoch,
            request_gen: 1,
        };

        Self {
            corpus_epoch: epoch,
            desired_version: initial_ver,
            applied_version: initial_ver,
            snapshot: Arc::new(input.snapshot),
            header_lines: input.header_lines,
            cancel: input.cancel,
            engine: SessionEngine::new_sync(search, input.rx),
            lookahead: VecDeque::new(),
            prompt: ui_cfg.prompt.clone(),
            cursor_byte: initial_query.len(),
            query: initial_query,
            current_plan: initial_plan,
            active_matches: ActiveMatches::empty(),
            cursor_pos: 0,
            scroll_offset: 0,
            selected_set: BTreeSet::new(),
            selected_order: Vec::new(),
            preview_hidden,
            preview_gen: 0,
            last_preview_key: None,
            preview_lines: Vec::new(),
            preview_scroll: initial_preview_scroll,
            preview_user_scrolled: false,
            preview_running: false,
            active_preview_cmd: None,
            active_reload_cmd: None,
            term_size,
            last_adaptive_rows: 0,
            last_focus_index: None,
            dirty: true,
            need_result_events: true,
            load_event_fired: false,
            auto_exit_armed,
            raw_mode_left: false,
        }
    }

    #[inline]
    pub(super) fn stream_done(&self) -> bool {
        self.snapshot.stream_done
    }

    #[inline]
    pub(super) fn is_settled(&self) -> bool {
        self.applied_version == self.desired_version
    }

    #[inline]
    pub(super) fn is_async(&self) -> bool {
        self.engine.is_async()
    }

    #[inline]
    pub(super) fn has_accepted_items(&self, ui_cfg: &InteractiveConfig) -> bool {
        !self.active_matches.is_empty() || (ui_cfg.multi && !self.selected_order.is_empty())
    }

    /// Promotes a `Sync` session engine to `Async` (spawning `MatcherCoordinator` and
    /// `Ingestor` over the shared `WakeHandle`) while preserving any pre-drained corpus.
    #[cfg(unix)]
    pub(super) fn promote_to_async(&mut self, wake: WakeHandle, max_headers: usize) {
        self.engine.promote_to_async(
            Arc::clone(&self.snapshot),
            self.header_lines.clone(),
            Arc::clone(&self.cancel),
            self.desired_version,
            self.current_plan.clone(),
            max_headers,
            wake,
        );
    }

    pub(super) fn reset_for_reload(
        &mut self,
        new_cancel: Arc<AtomicBool>,
        new_rx: mpsc::Receiver<WalkedBatch>,
        expanded: ExpandedCommand,
    ) {
        self.corpus_epoch = self.corpus_epoch.wrapping_add(1);
        let new_ver = SearchVersion {
            corpus_epoch: self.corpus_epoch,
            request_gen: 1,
        };
        self.desired_version = new_ver;
        self.applied_version = new_ver;
        self.cancel = Arc::clone(&new_cancel);
        self.snapshot = Arc::new(CorpusSnapshot::empty(self.corpus_epoch, false));
        self.header_lines.clear();
        self.active_matches = ActiveMatches::empty();
        self.cursor_pos = 0;
        self.scroll_offset = 0;
        self.selected_set.clear();
        self.selected_order.clear();
        self.last_preview_key = None;
        self.preview_user_scrolled = false;
        self.last_focus_index = None;
        self.active_reload_cmd = Some(expanded);
        self.dirty = true;
        self.need_result_events = false;
        self.load_event_fired = false;

        match &mut self.engine {
            SessionEngine::Sync {
                search,
                search_cancel,
                rx,
            } => {
                let _ = search_cancel.cancel();
                search.clear_cache();
                *rx = Some(new_rx);
            }
            #[cfg(unix)]
            SessionEngine::Async(eng) => {
                eng.reload(new_ver, new_rx, new_cancel, self.current_plan.clone());
            }
            #[cfg(unix)]
            SessionEngine::Transitioning => {}
        }
    }
}

pub(super) fn resolve_screen_mode(term_rows: u16, ui_cfg: &InteractiveConfig) -> ScreenMode {
    match ui_cfg.height.resolve_max_rows(term_rows, ui_cfg.min_height) {
        None => ScreenMode::Alternate,
        Some(max_rows) => {
            let chrome_min =
                ((ui_cfg.border.has_top() as u16) + (ui_cfg.border.has_bottom() as u16) + 2)
                    .min(max_rows)
                    .max(1);
            let min_rows = if ui_cfg.height.is_adaptive() {
                chrome_min
            } else {
                ui_cfg.min_height.min(max_rows)
            };
            ScreenMode::Inline {
                height: ui_cfg.height,
                min_height: ui_cfg.min_height,
                min_rows,
            }
        }
    }
}

pub(super) fn try_auto_exit(
    state: &SessionState,
    ctx: &SessionCtx<'_>,
) -> Option<InteractiveOutcome> {
    if !state.auto_exit_armed || !state.stream_done() {
        return None;
    }
    if ctx.ui_cfg.exit_0 && state.active_matches.is_empty() {
        return Some(InteractiveOutcome::NoMatch);
    }
    if ctx.ui_cfg.select_1 && state.active_matches.len() == 1 {
        let seq = state.active_matches.seq_at(0, ctx.search_cfg.tac)?;
        let raw = state.snapshot.get_by_seq(seq)?;
        let bytes = format_accepted_item(raw, ctx.search_cfg.ansi);
        return Some(InteractiveOutcome::Selected(vec![bytes]));
    }
    None
}

pub(super) fn update_adaptive_height(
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

    let border_rows = (ui_cfg.border.has_top() as usize) + (ui_cfg.border.has_bottom() as usize);
    let total_headers = ui_cfg.header.len() + state.header_lines.len();
    let list_needed = 2 + total_headers + state.active_matches.len();
    let inner_needed = match ui_cfg.preview.as_ref() {
        Some(spec) if !state.preview_hidden => match spec.window.position {
            PreviewPosition::Up | PreviewPosition::Down => match spec.window.size_fixed {
                Some(n) => list_needed.saturating_add(n as usize),
                None => {
                    let pct = spec.window.size_percent;
                    if pct == 0 {
                        list_needed
                    } else {
                        let clamped = pct.min(99) as usize;
                        list_needed.saturating_mul(100).div_ceil(100 - clamped)
                    }
                }
            },
            PreviewPosition::Left | PreviewPosition::Right => list_needed,
        },
        _ => list_needed,
    };
    let needed = border_rows.saturating_add(inner_needed);
    let chrome_min = (border_rows + 2).min(max_rows as usize).max(1);
    let target = needed.clamp(chrome_min, max_rows as usize).max(1) as u16;
    if target != state.last_adaptive_rows {
        backend.set_adaptive_rows(target)?;
        state.last_adaptive_rows = target;
        state.dirty = true;
    }
    Ok(())
}

pub(super) fn compute_frame_geometry(
    state: &SessionState,
    backend: &dyn TerminalBackend,
    ui_cfg: &InteractiveConfig,
) -> FrameGeometry {
    let effective_rows = backend.effective_rows();
    let origin_row = backend.inline_origin_row();
    let list_rows = compute_list_rows_at(
        state.term_size,
        origin_row,
        effective_rows,
        ui_cfg,
        state.header_lines.len(),
        state.preview_hidden,
    )
    .max(1);
    let preview_rows = compute_preview_rows_at(
        state.term_size,
        origin_row,
        effective_rows,
        ui_cfg,
        state.preview_hidden,
    );
    FrameGeometry {
        effective_rows,
        origin_row,
        list_rows,
        preview_rows,
    }
}
