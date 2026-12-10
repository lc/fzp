//! `--bind` event dispatch, default key handling, preview synchronization,
//! and selection/subprocess action helpers for interactive sessions.

use std::io;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;

use crate::domain::{BindAction, BindEvent, InteractiveConfig, LayoutMode};
use crate::ports::{KeyCode, PreviewRequest, ResultRanker, TerminalBackend};

use super::super::render::{compute_list_rows, compute_preview_rows};
use super::query::{
    collect_accepted_items, ensure_ranked_at, expand_for_state, handle_query_edit_key,
    recompute_matches,
};
use super::{InteractiveController, InteractiveOutcome, SessionCtx, SessionState};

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
        if state.need_result_events {
            state.need_result_events = false;
            let count = state.matches.len();
            let prev = state.last_match_count;
            state.last_match_count = Some(count);

            if prev != Some(count) {
                if let Some(out) = self.dispatch_event(&BindEvent::Result, state, backend, ctx, 1)? {
                    return Ok(Some(out));
                }
                let count_event = match count {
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

        let cur_focus = state.matches.get(state.cursor_pos).map(|m| m.item_index);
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

    pub(super) fn sync_preview(
        &mut self,
        state: &mut SessionState,
        ctx: &SessionCtx<'_>,
        effective_rows: u16,
    ) {
        let Some(ref spec) = ctx.ui_cfg.preview else {
            return;
        };
        if self.preview_runner.is_none() {
            return;
        }

        if !state.preview_hidden {
            let cur_idx = state.matches.get(state.cursor_pos).map(|m| m.item_index);
            let cur_key = (cur_idx, state.query.clone());
            if state.last_preview_key.as_ref() != Some(&cur_key) {
                state.last_preview_key = Some(cur_key);
                if cur_idx.is_none() {
                    if let Some(ref mut runner) = self.preview_runner {
                        runner.cancel();
                    }
                    state.preview_lines.clear();
                    state.preview_running = false;
                    state.active_preview_cmd = None;
                    state.dirty = true;
                } else {
                    let expanded =
                        expand_for_state(&spec.command, state, ctx, self.ranker.as_ref());
                    state.preview_gen = state.preview_gen.wrapping_add(1);
                    state.preview_scroll = spec.window.scroll_offset;
                    state.preview_running = true;
                    if let Some(ref mut runner) = self.preview_runner {
                        runner.submit(PreviewRequest {
                            generation: state.preview_gen,
                            command: expanded.command.clone(),
                        });
                    }
                    // Retain expanded temp files until the next generation replaces them.
                    state.active_preview_cmd = Some(expanded);
                    state.dirty = true;
                }
            }
        }

        if let Some(ref mut runner) = self.preview_runner {
            while let Some(snap) = runner.poll_update() {
                if snap.generation != state.preview_gen || state.preview_hidden {
                    continue;
                }
                state.preview_lines = snap.lines;
                state.preview_running = snap.running;
                if spec.window.follow {
                    let p_rows = compute_preview_rows(
                        state.term_size,
                        effective_rows,
                        ctx.ui_cfg,
                        state.preview_hidden,
                    );
                    state.preview_scroll = state.preview_lines.len().saturating_sub(p_rows);
                }
                state.dirty = true;
            }
        }
    }

    pub(super) fn handle_default_key(
        &mut self,
        key: KeyCode,
        state: &mut SessionState,
        backend: &mut dyn TerminalBackend,
        ctx: &SessionCtx<'_>,
        list_rows: usize,
    ) -> io::Result<Option<InteractiveOutcome>> {
        match key {
            KeyCode::Esc | KeyCode::CtrlC | KeyCode::CtrlG => {
                return Ok(Some(InteractiveOutcome::Aborted));
            }
            KeyCode::CtrlD => {
                if state.query.is_empty() {
                    return Ok(Some(InteractiveOutcome::Aborted));
                }
            }
            KeyCode::Enter => {
                if state.matches.is_empty() {
                    return Ok(Some(InteractiveOutcome::NoMatch));
                }
                let items = collect_accepted_items(state, ctx, self.ranker.as_ref());
                return Ok(Some(InteractiveOutcome::Selected(items)));
            }
            KeyCode::Up | KeyCode::CtrlK | KeyCode::CtrlP => {
                move_cursor(state, ctx.ui_cfg.layout, 1, CursorDir::Up);
            }
            KeyCode::Down | KeyCode::CtrlJ | KeyCode::CtrlN => {
                move_cursor(state, ctx.ui_cfg.layout, 1, CursorDir::Down);
            }
            KeyCode::PageUp => {
                move_cursor(state, ctx.ui_cfg.layout, list_rows, CursorDir::Up);
            }
            KeyCode::PageDown => {
                move_cursor(state, ctx.ui_cfg.layout, list_rows, CursorDir::Down);
            }
            KeyCode::ShiftUp => {
                if ctx.ui_cfg.preview.is_some() && !state.preview_hidden {
                    state.preview_scroll = state.preview_scroll.saturating_sub(1);
                    state.dirty = true;
                }
            }
            KeyCode::ShiftDown => {
                if ctx.ui_cfg.preview.is_some() && !state.preview_hidden {
                    let max_s = state.preview_lines.len().saturating_sub(1);
                    state.preview_scroll = (state.preview_scroll + 1).min(max_s);
                    state.dirty = true;
                }
            }
            KeyCode::Tab => {
                if ctx.ui_cfg.multi && !state.matches.is_empty() {
                    toggle_current(state, self.ranker.as_ref(), ctx);
                    move_cursor(state, ctx.ui_cfg.layout, 1, CursorDir::Down);
                }
            }
            KeyCode::BackTab => {
                if ctx.ui_cfg.multi && !state.matches.is_empty() {
                    toggle_current(state, self.ranker.as_ref(), ctx);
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

    fn on_query_changed(
        &mut self,
        state: &mut SessionState,
        backend: &mut dyn TerminalBackend,
        ctx: &SessionCtx<'_>,
        depth: usize,
    ) -> io::Result<Option<InteractiveOutcome>> {
        state.prev_match_spans.clear();
        state
            .prev_match_spans
            .extend(state.matches.iter().map(|m| m.span()));
        let next_plan = self.compiler.compile(&state.query, ctx.search_cfg);
        let old_plan = std::mem::replace(&mut state.current_plan, next_plan);
        state.prev_plan = Some(old_plan);

        recompute_matches(
            state,
            self.compiler.as_ref(),
            self.evaluator.as_ref(),
            ctx,
            &mut self.refinement_cache_hits,
        );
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

            match action {
                BindAction::Abort => return Ok(Some(InteractiveOutcome::Aborted)),
                BindAction::Accept => {
                    if state.matches.is_empty() {
                        return Ok(Some(InteractiveOutcome::NoMatch));
                    }
                    let items = collect_accepted_items(state, ctx, self.ranker.as_ref());
                    return Ok(Some(InteractiveOutcome::Selected(items)));
                }
                BindAction::AcceptNonEmpty => {
                    if !state.matches.is_empty() {
                        let items = collect_accepted_items(state, ctx, self.ranker.as_ref());
                        return Ok(Some(InteractiveOutcome::Selected(items)));
                    }
                }
                BindAction::Up => move_cursor(state, ctx.ui_cfg.layout, 1, CursorDir::Up),
                BindAction::Down => move_cursor(state, ctx.ui_cfg.layout, 1, CursorDir::Down),
                BindAction::PageUp => move_cursor(state, ctx.ui_cfg.layout, list_rows, CursorDir::Up),
                BindAction::PageDown => {
                    move_cursor(state, ctx.ui_cfg.layout, list_rows, CursorDir::Down);
                }
                BindAction::HalfPageUp => {
                    move_cursor(state, ctx.ui_cfg.layout, (list_rows / 2).max(1), CursorDir::Up);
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
                    state.cursor_pos = state.matches.len().saturating_sub(1);
                    state.dirty = true;
                }
                BindAction::Toggle => {
                    if ctx.ui_cfg.multi && !state.matches.is_empty() {
                        toggle_current(state, self.ranker.as_ref(), ctx);
                    }
                }
                BindAction::ToggleDown => {
                    if ctx.ui_cfg.multi && !state.matches.is_empty() {
                        toggle_current(state, self.ranker.as_ref(), ctx);
                        move_cursor(state, ctx.ui_cfg.layout, 1, CursorDir::Down);
                    }
                }
                BindAction::ToggleUp => {
                    if ctx.ui_cfg.multi && !state.matches.is_empty() {
                        toggle_current(state, self.ranker.as_ref(), ctx);
                        move_cursor(state, ctx.ui_cfg.layout, 1, CursorDir::Up);
                    }
                }
                BindAction::SelectAll => {
                    if ctx.ui_cfg.multi {
                        select_all_matches(state);
                    }
                }
                BindAction::DeselectAll => {
                    if ctx.ui_cfg.multi {
                        deselect_all_matches(state);
                    }
                }
                BindAction::ToggleAll => {
                    if ctx.ui_cfg.multi {
                        toggle_all_matches(state);
                    }
                }
                BindAction::ClearSelection => clear_selection(state),
                BindAction::ClearQuery => {
                    if !state.query.is_empty() {
                        state.query.clear();
                        state.cursor_byte = 0;
                        if let Some(out) =
                            self.on_query_changed(state, backend, ctx, depth + 1)?
                        {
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

    fn apply_preview_action(
        &mut self,
        action: &BindAction,
        state: &mut SessionState,
        ctx: &SessionCtx<'_>,
        preview_rows: usize,
    ) {
        match action {
            BindAction::TogglePreview => {
                if ctx.ui_cfg.preview.is_some() {
                    state.preview_hidden = !state.preview_hidden;
                    if state.preview_hidden {
                        if let Some(ref mut runner) = self.preview_runner {
                            runner.cancel();
                        }
                        state.preview_running = false;
                    } else {
                        state.last_preview_key = None;
                    }
                    state.dirty = true;
                }
            }
            BindAction::PreviewUp(n) => {
                state.preview_scroll = state.preview_scroll.saturating_sub(*n);
                state.dirty = true;
            }
            BindAction::PreviewDown(n) => {
                let max_s = state.preview_lines.len().saturating_sub(1);
                state.preview_scroll = state.preview_scroll.saturating_add(*n).min(max_s);
                state.dirty = true;
            }
            BindAction::PreviewPageUp => {
                state.preview_scroll = state.preview_scroll.saturating_sub(preview_rows.max(1));
                state.dirty = true;
            }
            BindAction::PreviewPageDown => {
                let step = preview_rows.max(1);
                let max_s = state.preview_lines.len().saturating_sub(preview_rows);
                state.preview_scroll = state.preview_scroll.saturating_add(step).min(max_s);
                state.dirty = true;
            }
            BindAction::PreviewHalfPageUp => {
                let step = (preview_rows / 2).max(1);
                state.preview_scroll = state.preview_scroll.saturating_sub(step);
                state.dirty = true;
            }
            BindAction::PreviewHalfPageDown => {
                let step = (preview_rows / 2).max(1);
                let max_s = state.preview_lines.len().saturating_sub(1);
                state.preview_scroll = state.preview_scroll.saturating_add(step).min(max_s);
                state.dirty = true;
            }
            BindAction::PreviewTop => {
                state.preview_scroll = 0;
                state.dirty = true;
            }
            BindAction::PreviewBottom => {
                state.preview_scroll = state.preview_lines.len().saturating_sub(preview_rows);
                state.dirty = true;
            }
            _ => unreachable!("apply_preview_action called only with preview actions"),
        }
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
        let expanded = expand_for_state(tpl, state, ctx, self.ranker.as_ref());
        backend.suspend_for_command()?;
        let _ = exec.execute_foreground(&expanded.command);
        backend.resume_after_command()?;
        state.term_size = backend.size();
        state.dirty = true;
        Ok(())
    }

    fn run_execute_silent(&self, tpl: &str, state: &mut SessionState, ctx: &SessionCtx<'_>) {
        let Some(ref exec) = self.action_executor else {
            return;
        };
        let expanded = expand_for_state(tpl, state, ctx, self.ranker.as_ref());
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
        let Some(exec) = self.action_executor.as_ref() else {
            return Ok(None);
        };
        let expanded = expand_for_state(tpl, state, ctx, self.ranker.as_ref());
        state.cancel.store(true, Ordering::Relaxed);
        if let Some(ref mut runner) = self.preview_runner {
            runner.cancel();
        }
        let _ = backend.leave_raw_mode();
        exec.exec_become(&expanded.command)?;
        Ok(Some(InteractiveOutcome::Aborted))
    }

    fn run_reload(&self, tpl: &str, state: &mut SessionState, ctx: &SessionCtx<'_>) {
        let Some(ref exec) = self.action_executor else {
            return;
        };
        let expanded = expand_for_state(tpl, state, ctx, self.ranker.as_ref());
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
    if state.matches.is_empty() {
        return;
    }
    let toward_zero = matches!(
        (layout, dir),
        (LayoutMode::Reverse, CursorDir::Up) | (LayoutMode::Default, CursorDir::Down)
    );
    state.cursor_pos = if toward_zero {
        state.cursor_pos.saturating_sub(step)
    } else {
        state
            .cursor_pos
            .saturating_add(step)
            .min(state.matches.len() - 1)
    };
    state.dirty = true;
}

fn toggle_current(state: &mut SessionState, ranker: &dyn ResultRanker, ctx: &SessionCtx<'_>) {
    ensure_ranked_at(state, state.cursor_pos, ranker, ctx);
    if let Some(m) = state.matches.get(state.cursor_pos) {
        let idx = m.item_index;
        if state.selected_set.remove(&idx) {
            state.selected_order.retain(|&x| x != idx);
        } else {
            state.selected_set.insert(idx);
            state.selected_order.push(idx);
        }
        state.last_preview_key = None;
        state.dirty = true;
    }
}

fn select_all_matches(state: &mut SessionState) {
    for m in &state.matches {
        if state.selected_set.insert(m.item_index) {
            state.selected_order.push(m.item_index);
        }
    }
    state.last_preview_key = None;
    state.dirty = true;
}

fn deselect_all_matches(state: &mut SessionState) {
    let mut removed = false;
    for m in &state.matches {
        if state.selected_set.remove(&m.item_index) {
            removed = true;
        }
    }
    if removed {
        state
            .selected_order
            .retain(|idx| state.selected_set.contains(idx));
        state.last_preview_key = None;
    }
    state.dirty = true;
}

fn toggle_all_matches(state: &mut SessionState) {
    for m in &state.matches {
        if !state.selected_set.remove(&m.item_index) {
            state.selected_set.insert(m.item_index);
            state.selected_order.push(m.item_index);
        }
    }
    state
        .selected_order
        .retain(|idx| state.selected_set.contains(idx));
    state.last_preview_key = None;
    state.dirty = true;
}

fn clear_selection(state: &mut SessionState) {
    state.selected_set.clear();
    state.selected_order.clear();
    state.last_preview_key = None;
    state.dirty = true;
}
