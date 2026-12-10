//! `--bind` event dispatch, default key handling, causal `SyncNeed` barriers, selection,
//! and subprocess action helpers for interactive sessions.

use std::io;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;

use crate::domain::{BindAction, BindEvent, InteractiveConfig, LayoutMode};
use crate::ports::{KeyCode, TerminalBackend};
use crate::text::placeholder::template_dependencies;

use super::super::render::{compute_list_rows, compute_preview_rows};
use super::cache::CACHED_TOPK_MAX_ITEMS;
use super::engine::SessionEngine;
use super::query::{
    collect_accepted_items, ensure_ranked_at, expand_for_state, handle_query_edit_key,
    recompute_matches, satisfy_sync_need, SyncNeed,
};
use super::{FrameGeometry, InteractiveController, InteractiveOutcome, SessionCtx, SessionState};

/// Maximum chained reactive event dispatches per tick to prevent runaway `--bind` cycles.
const MAX_REACTIVE_DEPTH: usize = 8;

/// Returns the last matching `--bind` action chain for `event` (last rule wins, matching `fzf`).
pub(super) fn find_binding<'a>(
    ui_cfg: &'a InteractiveConfig,
    event: &BindEvent,
) -> Option<&'a [BindAction]> {
    ui_cfg
        .bindings
        .iter()
        .rev()
        .find(|b| &b.event == event)
        .map(|b| b.actions.as_slice())
}

/// Computes the exact causal freshness barrier required before executing `action`.
fn sync_need_for_action(
    action: &BindAction,
    state: &SessionState,
    ctx: &SessionCtx<'_>,
    list_rows: usize,
) -> SyncNeed {
    match action {
        BindAction::Abort
        | BindAction::Cancel
        | BindAction::ClearQuery
        | BindAction::ClearSelection
        | BindAction::ChangePrompt(_)
        | BindAction::TogglePreview
        | BindAction::PreviewUp(_)
        | BindAction::PreviewDown(_)
        | BindAction::PreviewPageUp
        | BindAction::PreviewPageDown
        | BindAction::PreviewHalfPageUp
        | BindAction::PreviewHalfPageDown
        | BindAction::PreviewTop
        | BindAction::PreviewBottom => SyncNeed::None,
        BindAction::Accept | BindAction::AcceptNonEmpty => {
            if ctx.ui_cfg.multi && !state.selected_order.is_empty() {
                SyncNeed::None
            } else {
                SyncNeed::FreshTop(state.cursor_pos.saturating_add(1))
            }
        }
        BindAction::Up
        | BindAction::Down
        | BindAction::PageUp
        | BindAction::PageDown
        | BindAction::HalfPageUp
        | BindAction::HalfPageDown
        | BindAction::Top => SyncNeed::FreshTop(state.cursor_pos.saturating_add(list_rows).max(1)),
        BindAction::Bottom | BindAction::SelectAll | BindAction::ToggleAll => SyncNeed::FreshFull,
        BindAction::Toggle | BindAction::ToggleDown | BindAction::ToggleUp => {
            SyncNeed::FreshTop(state.cursor_pos.saturating_add(1))
        }
        BindAction::DeselectAll => SyncNeed::FreshTop(1),
        BindAction::Execute(tpl)
        | BindAction::ExecuteSilent(tpl)
        | BindAction::Become(tpl)
        | BindAction::Reload(tpl) => {
            let deps = template_dependencies(tpl);
            let needs_current =
                deps.uses_current || (deps.uses_selected && state.selected_order.is_empty());
            if needs_current {
                SyncNeed::FreshTop(state.cursor_pos.saturating_add(1))
            } else {
                SyncNeed::None
            }
        }
    }
}

impl InteractiveController {
    pub(super) fn dispatch_event(
        &mut self,
        event: &BindEvent,
        state: &mut SessionState,
        backend: &mut dyn TerminalBackend,
        ctx: &SessionCtx<'_>,
        depth: usize,
    ) -> io::Result<Option<InteractiveOutcome>> {
        let Some(actions) = find_binding(ctx.ui_cfg, event).map(<[BindAction]>::to_vec) else {
            return Ok(None);
        };
        self.execute_action_chain(&actions, state, backend, ctx, depth)
    }

    pub(super) fn fire_reactive_events(
        &mut self,
        state: &mut SessionState,
        backend: &mut dyn TerminalBackend,
        ctx: &SessionCtx<'_>,
    ) -> io::Result<Option<InteractiveOutcome>> {
        if !state.is_settled() {
            return Ok(None);
        }
        if state.need_result_events {
            let waiting_for_initial_data = !state.stream_done()
                && state.snapshot.total_items() == 0
                && state.query == ctx.ui_cfg.initial_query;
            state.need_result_events = false;

            if !waiting_for_initial_data {
                if let Some(out) =
                    self.dispatch_event(&BindEvent::Result, state, backend, ctx, 1)?
                {
                    return Ok(Some(out));
                }
                if state.stream_done() && state.is_settled() {
                    let count_event = match state.active_matches.len() {
                        0 => Some(BindEvent::Zero),
                        1 => Some(BindEvent::One),
                        _ => None,
                    };
                    if let Some(ev) = count_event {
                        if let Some(out) = self.dispatch_event(&ev, state, backend, ctx, 1)? {
                            return Ok(Some(out));
                        }
                    }
                }
            }
        }

        if !state.is_settled() {
            return Ok(None);
        }
        let total = state.active_matches.len();
        if state.cursor_pos >= total {
            state.cursor_pos = total.saturating_sub(1);
        }
        if total > 0 {
            ensure_ranked_at(state, state.cursor_pos);
        }

        let cur_focus = state
            .active_matches
            .seq_at(state.cursor_pos, ctx.search_cfg.tac);
        if cur_focus != state.last_focus_index {
            state.last_focus_index = cur_focus;
            if cur_focus.is_some() {
                if let Some(out) = self.dispatch_event(&BindEvent::Focus, state, backend, ctx, 1)? {
                    return Ok(Some(out));
                }
            }
        }

        Ok(None)
    }

    pub(super) fn handle_default_key(
        &mut self,
        key: KeyCode,
        state: &mut SessionState,
        backend: &mut dyn TerminalBackend,
        ctx: &SessionCtx<'_>,
        geom: FrameGeometry,
    ) -> io::Result<Option<InteractiveOutcome>> {
        match key {
            KeyCode::Esc | KeyCode::CtrlC | KeyCode::CtrlG | KeyCode::CtrlQ => {
                return Ok(Some(InteractiveOutcome::Aborted));
            }
            KeyCode::CtrlD => {
                if state.query.is_empty() {
                    return Ok(Some(InteractiveOutcome::Aborted));
                }
                if handle_query_edit_key(KeyCode::Delete, state) {
                    return self.on_query_changed(state, backend, ctx, 0);
                }
            }
            KeyCode::Enter => {
                if !ctx.ui_cfg.multi || state.selected_order.is_empty() {
                    satisfy_sync_need(
                        state,
                        SyncNeed::FreshTop(state.cursor_pos.saturating_add(1)),
                    )?;
                }
                if !state.has_accepted_items(ctx.ui_cfg) {
                    return Ok(Some(InteractiveOutcome::NoMatch));
                }
                let items = collect_accepted_items(state, ctx);
                return Ok(Some(InteractiveOutcome::Selected(items)));
            }
            KeyCode::Up | KeyCode::CtrlK | KeyCode::CtrlP => {
                satisfy_sync_need(
                    state,
                    SyncNeed::FreshTop(state.cursor_pos.saturating_add(geom.list_rows).max(1)),
                )?;
                move_cursor(state, ctx.ui_cfg.layout, 1, CursorDir::Up);
            }
            KeyCode::Down | KeyCode::CtrlJ | KeyCode::CtrlN => {
                satisfy_sync_need(
                    state,
                    SyncNeed::FreshTop(state.cursor_pos.saturating_add(geom.list_rows).max(1)),
                )?;
                move_cursor(state, ctx.ui_cfg.layout, 1, CursorDir::Down);
            }
            KeyCode::PageUp => {
                satisfy_sync_need(
                    state,
                    SyncNeed::FreshTop(state.cursor_pos.saturating_add(geom.list_rows).max(1)),
                )?;
                move_cursor(state, ctx.ui_cfg.layout, geom.list_rows, CursorDir::Up);
            }
            KeyCode::PageDown => {
                satisfy_sync_need(
                    state,
                    SyncNeed::FreshTop(state.cursor_pos.saturating_add(geom.list_rows).max(1)),
                )?;
                move_cursor(state, ctx.ui_cfg.layout, geom.list_rows, CursorDir::Down);
            }
            KeyCode::ShiftUp => {
                self.apply_preview_action(&BindAction::PreviewUp(1), state, ctx, geom.preview_rows);
            }
            KeyCode::ShiftDown => {
                self.apply_preview_action(
                    &BindAction::PreviewDown(1),
                    state,
                    ctx,
                    geom.preview_rows,
                );
            }
            KeyCode::Tab => {
                satisfy_sync_need(
                    state,
                    SyncNeed::FreshTop(state.cursor_pos.saturating_add(1)),
                )?;
                if ctx.ui_cfg.multi && !state.active_matches.is_empty() {
                    toggle_current(state, ctx);
                    move_cursor(state, ctx.ui_cfg.layout, 1, CursorDir::Down);
                }
            }
            KeyCode::BackTab => {
                satisfy_sync_need(
                    state,
                    SyncNeed::FreshTop(state.cursor_pos.saturating_add(1)),
                )?;
                if ctx.ui_cfg.multi && !state.active_matches.is_empty() {
                    toggle_current(state, ctx);
                    move_cursor(state, ctx.ui_cfg.layout, 1, CursorDir::Up);
                }
            }
            other => {
                if handle_query_edit_key(other, state) {
                    return self.on_query_changed(state, backend, ctx, 0);
                }
            }
        }

        Ok(None)
    }

    pub(super) fn on_query_changed(
        &mut self,
        state: &mut SessionState,
        backend: &mut dyn TerminalBackend,
        ctx: &SessionCtx<'_>,
        depth: usize,
    ) -> io::Result<Option<InteractiveOutcome>> {
        state.current_plan = self.compiler.compile(&state.query, ctx.search_cfg);
        state.desired_version.request_gen = state.desired_version.request_gen.wrapping_add(1);
        recompute_matches(state, CACHED_TOPK_MAX_ITEMS);
        state.cursor_pos = 0;
        state.scroll_offset = 0;
        state.dirty = true;
        state.need_result_events = true;

        if depth < MAX_REACTIVE_DEPTH {
            return self.dispatch_event(&BindEvent::Change, state, backend, ctx, depth + 1);
        }
        Ok(None)
    }

    pub(super) fn execute_action_chain(
        &mut self,
        actions: &[BindAction],
        state: &mut SessionState,
        backend: &mut dyn TerminalBackend,
        ctx: &SessionCtx<'_>,
        depth: usize,
    ) -> io::Result<Option<InteractiveOutcome>> {
        if depth > MAX_REACTIVE_DEPTH {
            return Ok(None);
        }

        for action in actions {
            let effective_rows = backend.effective_rows();
            let list_rows = compute_list_rows(
                state.term_size,
                effective_rows,
                ctx.ui_cfg,
                state.header_lines.len(),
                state.preview_hidden,
            )
            .max(1);
            let preview_rows = compute_preview_rows(
                state.term_size,
                effective_rows,
                ctx.ui_cfg,
                state.preview_hidden,
            );

            satisfy_sync_need(state, sync_need_for_action(action, state, ctx, list_rows))?;

            match action {
                BindAction::Abort => return Ok(Some(InteractiveOutcome::Aborted)),
                BindAction::Cancel => {
                    if state.query.is_empty() {
                        return Ok(Some(InteractiveOutcome::Aborted));
                    }
                    state.query.clear();
                    state.cursor_byte = 0;
                    if let Some(out) = self.on_query_changed(state, backend, ctx, depth + 1)? {
                        return Ok(Some(out));
                    }
                }
                BindAction::Accept => {
                    if !state.has_accepted_items(ctx.ui_cfg) {
                        return Ok(Some(InteractiveOutcome::NoMatch));
                    }
                    let items = collect_accepted_items(state, ctx);
                    return Ok(Some(InteractiveOutcome::Selected(items)));
                }
                BindAction::AcceptNonEmpty => {
                    if state.has_accepted_items(ctx.ui_cfg) {
                        let items = collect_accepted_items(state, ctx);
                        return Ok(Some(InteractiveOutcome::Selected(items)));
                    }
                }
                BindAction::Up => move_cursor(state, ctx.ui_cfg.layout, 1, CursorDir::Up),
                BindAction::Down => move_cursor(state, ctx.ui_cfg.layout, 1, CursorDir::Down),
                BindAction::PageUp => {
                    move_cursor(state, ctx.ui_cfg.layout, list_rows, CursorDir::Up)
                }
                BindAction::PageDown => {
                    move_cursor(state, ctx.ui_cfg.layout, list_rows, CursorDir::Down);
                }
                BindAction::HalfPageUp => {
                    move_cursor(
                        state,
                        ctx.ui_cfg.layout,
                        (list_rows / 2).max(1),
                        CursorDir::Up,
                    );
                }
                BindAction::HalfPageDown => {
                    move_cursor(
                        state,
                        ctx.ui_cfg.layout,
                        (list_rows / 2).max(1),
                        CursorDir::Down,
                    );
                }
                BindAction::Top => {
                    state.cursor_pos = 0;
                    state.dirty = true;
                }
                BindAction::Bottom => {
                    state.cursor_pos = state.active_matches.len().saturating_sub(1);
                    state.dirty = true;
                }
                BindAction::Toggle => {
                    if ctx.ui_cfg.multi && !state.active_matches.is_empty() {
                        toggle_current(state, ctx);
                    }
                }
                BindAction::ToggleDown => {
                    if ctx.ui_cfg.multi && !state.active_matches.is_empty() {
                        toggle_current(state, ctx);
                        move_cursor(state, ctx.ui_cfg.layout, 1, CursorDir::Down);
                    }
                }
                BindAction::ToggleUp => {
                    if ctx.ui_cfg.multi && !state.active_matches.is_empty() {
                        toggle_current(state, ctx);
                        move_cursor(state, ctx.ui_cfg.layout, 1, CursorDir::Up);
                    }
                }
                BindAction::SelectAll => {
                    if ctx.ui_cfg.multi {
                        select_all_matches(state, ctx);
                    }
                }
                BindAction::DeselectAll => {
                    if ctx.ui_cfg.multi {
                        deselect_all_matches(state);
                    }
                }
                BindAction::ToggleAll => {
                    if ctx.ui_cfg.multi {
                        toggle_all_matches(state, ctx);
                    }
                }
                BindAction::ClearSelection => clear_selection(state),
                BindAction::ClearQuery => {
                    if !state.query.is_empty() {
                        state.query.clear();
                        state.cursor_byte = 0;
                        if let Some(out) = self.on_query_changed(state, backend, ctx, depth + 1)? {
                            return Ok(Some(out));
                        }
                    }
                }
                BindAction::ChangePrompt(new_prompt) => {
                    state.prompt = new_prompt.clone();
                    state.dirty = true;
                }
                BindAction::TogglePreview
                | BindAction::PreviewUp(_)
                | BindAction::PreviewDown(_)
                | BindAction::PreviewPageUp
                | BindAction::PreviewPageDown
                | BindAction::PreviewHalfPageUp
                | BindAction::PreviewHalfPageDown
                | BindAction::PreviewTop
                | BindAction::PreviewBottom => {
                    self.apply_preview_action(action, state, ctx, preview_rows);
                }
                BindAction::Execute(tpl) => {
                    self.run_execute_foreground(tpl, state, backend, ctx)?;
                }
                BindAction::ExecuteSilent(tpl) => {
                    self.run_execute_silent(tpl, state, ctx);
                }
                BindAction::Become(tpl) => {
                    if let Some(out) = self.run_become(tpl, state, backend, ctx)? {
                        return Ok(Some(out));
                    }
                }
                BindAction::Reload(tpl) => {
                    self.run_reload(tpl, state, ctx);
                }
            }
        }

        Ok(None)
    }

    fn run_execute_foreground(
        &self,
        tpl: &str,
        state: &mut SessionState,
        backend: &mut dyn TerminalBackend,
        ctx: &SessionCtx<'_>,
    ) -> io::Result<()> {
        let Some(ref exec) = self.action_executor else {
            return Ok(());
        };
        let expanded = expand_for_state(tpl, state, ctx);
        backend.suspend_for_command()?;
        let _ = exec.execute_foreground(&expanded.command);
        backend.resume_after_command()?;
        state.term_size = backend.size();
        state.last_adaptive_rows = 0;
        state.dirty = true;
        Ok(())
    }

    fn run_execute_silent(&self, tpl: &str, state: &mut SessionState, ctx: &SessionCtx<'_>) {
        let Some(ref exec) = self.action_executor else {
            return;
        };
        let expanded = expand_for_state(tpl, state, ctx);
        let _ = exec.execute_silent(&expanded.command);
        state.dirty = true;
    }

    fn run_become(
        &mut self,
        tpl: &str,
        state: &mut SessionState,
        backend: &mut dyn TerminalBackend,
        ctx: &SessionCtx<'_>,
    ) -> io::Result<Option<InteractiveOutcome>> {
        let Some(exec) = self.action_executor.as_ref().map(Arc::clone) else {
            return Ok(None);
        };
        let expanded = expand_for_state(tpl, state, ctx);
        state.cancel.store(true, Ordering::Relaxed);
        state.engine.cancel_now();
        if let Some(ref mut runner) = self.preview_runner {
            runner.set_on_update(None);
            runner.cancel();
        }
        exec.cancel_reloads();
        state.active_preview_cmd = None;
        state.active_reload_cmd = None;
        #[cfg(unix)]
        {
            let _ = backend.attach_waker(None);
        }
        let _ = backend.leave_raw_mode();
        state.raw_mode_left = true;
        state.engine.shutdown_and_join();
        exec.exec_become(&expanded.command)?;
        Ok(Some(InteractiveOutcome::Aborted))
    }

    fn run_reload(&self, tpl: &str, state: &mut SessionState, ctx: &SessionCtx<'_>) {
        let Some(ref exec) = self.action_executor else {
            return;
        };
        let expanded = expand_for_state(tpl, state, ctx);
        let new_cancel = Arc::new(AtomicBool::new(false));
        if let Ok(new_rx) = exec.spawn_reload(
            &expanded.command,
            ctx.search_cfg.delimiter,
            Arc::clone(&new_cancel),
        ) {
            state.cancel.store(true, Ordering::Relaxed);
            state.reset_for_reload(new_cancel, new_rx, expanded);
        }
    }
}

#[derive(Clone, Copy)]
enum CursorDir {
    Up,
    Down,
}

fn move_cursor(state: &mut SessionState, layout: LayoutMode, step: usize, dir: CursorDir) {
    let total = state.active_matches.len();
    if total == 0 {
        return;
    }
    let toward_zero = matches!(
        (layout, dir),
        (LayoutMode::Reverse, CursorDir::Up) | (LayoutMode::Default, CursorDir::Down)
    );
    state.cursor_pos = if toward_zero {
        state.cursor_pos.saturating_sub(step)
    } else {
        state.cursor_pos.saturating_add(step).min(total - 1)
    };
    state.dirty = true;
}

fn toggle_current(state: &mut SessionState, ctx: &SessionCtx<'_>) {
    ensure_ranked_at(state, state.cursor_pos);
    if let Some(seq) = state
        .active_matches
        .seq_at(state.cursor_pos, ctx.search_cfg.tac)
    {
        if state.selected_set.remove(&seq) {
            state.selected_order.retain(|&x| x != seq);
        } else {
            state.selected_set.insert(seq);
            state.selected_order.push(seq);
        }
        state.dirty = true;
    }
}

fn select_all_matches(state: &mut SessionState, ctx: &SessionCtx<'_>) {
    let total = state.active_matches.len();
    if total > 0 {
        ensure_ranked_at(state, total - 1);
    }
    let tac = ctx.search_cfg.tac;
    for rank in 0..total {
        if let Some(seq) = state.active_matches.seq_at(rank, tac) {
            if state.selected_set.insert(seq) {
                state.selected_order.push(seq);
            }
        }
    }
    state.dirty = true;
}

/// Direct O(|selected| log 4096) deselect without sorting or full-corpus match materialization.
fn deselect_all_matches(state: &mut SessionState) {
    let matching = match &mut state.engine {
        SessionEngine::Sync { search, .. } => {
            search.filter_matching_seqs(&state.snapshot, &state.current_plan, &state.selected_set)
        }
        #[cfg(unix)]
        SessionEngine::Async(eng) => {
            eng.filter_matching_seqs(&state.current_plan, &state.selected_set)
        }
        #[cfg(unix)]
        SessionEngine::Transitioning => Vec::new(),
    };
    if !matching.is_empty() {
        for seq in matching {
            state.selected_set.remove(&seq);
        }
        state
            .selected_order
            .retain(|seq| state.selected_set.contains(seq));
    }
    state.dirty = true;
}

fn toggle_all_matches(state: &mut SessionState, ctx: &SessionCtx<'_>) {
    let total = state.active_matches.len();
    if total > 0 {
        ensure_ranked_at(state, total - 1);
    }
    let tac = ctx.search_cfg.tac;
    for rank in 0..total {
        if let Some(seq) = state.active_matches.seq_at(rank, tac) {
            if !state.selected_set.remove(&seq) {
                state.selected_set.insert(seq);
                state.selected_order.push(seq);
            }
        }
    }
    state
        .selected_order
        .retain(|seq| state.selected_set.contains(seq));
    state.dirty = true;
}

fn clear_selection(state: &mut SessionState) {
    state.selected_set.clear();
    state.selected_order.clear();
    state.dirty = true;
}
