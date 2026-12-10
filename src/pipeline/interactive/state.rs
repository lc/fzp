//! Interactive session state, configuration context, adaptive inline height calculation,
//! and one-shot `-1`/`-0` auto-exit checks.

use std::collections::BTreeSet;
use std::io;
use std::sync::atomic::AtomicBool;
use std::sync::{mpsc, Arc};

use crate::domain::{
    BindEvent, InteractiveConfig, ItemSpan, PreviewPosition, QueryPlan, ScoredItem, SearchConfig,
    TiebreakCriterion, WalkedBatch,
};
use crate::ingest::CorpusArena;
use crate::ports::{CorpusStore, MatcherScratch, ScreenMode, TermSize, TerminalBackend};
use crate::text::placeholder::ExpandedCommand;

use super::super::render::{compute_list_rows_at, compute_preview_rows_at};
use super::actions::find_binding;
use super::preview_sync::{preview_template_deps, PreviewDeps, PreviewKey};
use super::query::format_accepted_item;
use super::InteractiveOutcome;

pub(super) struct SessionCtx<'a> {
    pub(super) search_cfg: &'a SearchConfig,
    pub(super) ui_cfg: &'a InteractiveConfig,
    pub(super) tiebreaks: Vec<TiebreakCriterion>,
    pub(super) needs_pathname: bool,
    pub(super) trim_begin: bool,
    pub(super) threads: usize,
    pub(super) preview_deps: PreviewDeps,
}

impl<'a> SessionCtx<'a> {
    pub(super) fn new(search_cfg: &'a SearchConfig, ui_cfg: &'a InteractiveConfig) -> Self {
        let tiebreaks = search_cfg.effective_tiebreaks(ui_cfg.explicit_tiebreak);
        let needs_pathname = tiebreaks.contains(&TiebreakCriterion::Pathname);
        let trim_begin = tiebreaks.contains(&TiebreakCriterion::Begin)
            || tiebreaks.contains(&TiebreakCriterion::End);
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
            needs_pathname,
            trim_begin,
            threads,
            preview_deps,
        }
    }
}

pub(super) struct InitialInput {
    pub(super) arena: CorpusArena,
    pub(super) all_spans: Vec<ItemSpan>,
    pub(super) header_lines: Vec<Vec<u8>>,
    pub(super) rx: Option<mpsc::Receiver<WalkedBatch>>,
    pub(super) stream_done: bool,
    pub(super) cancel: Arc<AtomicBool>,
}

impl InitialInput {
    pub(super) fn streaming(
        rx: mpsc::Receiver<WalkedBatch>,
        cancel: Arc<AtomicBool>,
    ) -> Self {
        Self {
            arena: CorpusArena::empty(),
            all_spans: Vec::new(),
            header_lines: Vec::new(),
            rx: Some(rx),
            stream_done: false,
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
}

impl FrameScratch {
    pub(super) fn new() -> Self {
        Self {
            frame_buf: Vec::with_capacity(16 * 1024),
            trace_scratch: MatcherScratch::with_capacity(256),
        }
    }
}

pub(super) struct SessionState {
    pub(super) arena: CorpusArena,
    pub(super) all_spans: Vec<ItemSpan>,
    pub(super) header_lines: Vec<Vec<u8>>,
    pub(super) next_seq: u32,
    pub(super) rx: Option<mpsc::Receiver<WalkedBatch>>,
    pub(super) stream_done: bool,
    pub(super) cancel: Arc<AtomicBool>,
    pub(super) prompt: String,
    pub(super) query: String,
    pub(super) cursor_byte: usize,
    pub(super) current_plan: QueryPlan,
    pub(super) matches: Vec<ScoredItem>,
    pub(super) ranked_prefix: usize,
    pub(super) cursor_pos: usize,
    pub(super) scroll_offset: usize,
    pub(super) selected_set: BTreeSet<u32>,
    pub(super) selected_order: Vec<u32>,
    pub(super) indexed_up_to: usize,
    pub(super) prev_plan: Option<QueryPlan>,
    pub(super) prev_match_spans: Vec<ItemSpan>,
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
    pub(super) last_focus_index: Option<u32>,
    pub(super) dirty: bool,
    pub(super) need_result_events: bool,
    pub(super) auto_exit_armed: bool,
    pub(super) raw_mode_left: bool,
}

impl SessionState {
    pub(super) fn new(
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
        let auto_exit_armed =
            (ui_cfg.select_1 || ui_cfg.exit_0) && find_binding(ui_cfg, &BindEvent::Start).is_none();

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
            preview_user_scrolled: false,
            preview_running: false,
            active_preview_cmd: None,
            active_reload_cmd: None,
            term_size,
            last_adaptive_rows: 0,
            last_focus_index: None,
            dirty: true,
            need_result_events: true,
            auto_exit_armed,
            raw_mode_left: false,
        }
    }

    #[inline]
    pub(super) fn has_accepted_items(&self, ui_cfg: &InteractiveConfig) -> bool {
        !self.matches.is_empty() || (ui_cfg.multi && !self.selected_order.is_empty())
    }

    pub(super) fn reset_for_reload(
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
        self.preview_user_scrolled = false;
        self.last_focus_index = None;
        self.active_reload_cmd = Some(expanded);
        self.dirty = true;
        self.need_result_events = false;
    }
}

pub(super) fn resolve_screen_mode(term_rows: u16, ui_cfg: &InteractiveConfig) -> ScreenMode {
    match ui_cfg.height.resolve_max_rows(term_rows, ui_cfg.min_height) {
        None => ScreenMode::Alternate,
        Some(max_rows) => {
            let chrome_min = ((ui_cfg.border.has_top() as u16)
                + (ui_cfg.border.has_bottom() as u16)
                + 2)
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
    if !state.auto_exit_armed || !state.stream_done {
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

    let border_rows =
        (ui_cfg.border.has_top() as usize) + (ui_cfg.border.has_bottom() as usize);
    let total_headers = ui_cfg.header.len() + state.header_lines.len();
    let list_needed = 2 + total_headers + state.matches.len();
    let inner_needed = match ui_cfg.preview.as_ref() {
        Some(spec) if !state.preview_hidden => match spec.window.position {
            PreviewPosition::Up | PreviewPosition::Down => match spec.window.size_fixed {
                // `size_fixed` specifies the total preview box height (including any inset border).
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
