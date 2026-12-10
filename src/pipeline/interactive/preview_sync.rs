//! Preview pane placeholder dependency analysis, asynchronous synchronization,
//! and monotonic scroll state management.

use crate::domain::BindAction;
use crate::ports::PreviewRequest;
use crate::text::placeholder::{template_dependencies, TemplateDependencies};

use super::query::{ensure_ranked_at, expand_for_state};
use super::{InteractiveController, SessionCtx, SessionState};

/// Dynamic inputs referenced by a `--preview` command template.
pub(super) type PreviewDeps = TemplateDependencies;

/// Deduplication key identifying when the active preview command must be re-run.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct PreviewKey {
    current_item: Option<u32>,
    query: String,
    selected: Vec<u32>,
}

impl PreviewKey {
    fn for_state(current_item: Option<u32>, state: &SessionState, deps: PreviewDeps) -> Self {
        Self {
            current_item,
            query: if deps.uses_query {
                state.query.clone()
            } else {
                String::new()
            },
            selected: if deps.uses_selected {
                state.selected_order.clone()
            } else {
                Vec::new()
            },
        }
    }
}

/// Scans `template` for valid `fzf` placeholders that depend on `{q...}` or `{+...}`.
pub(super) fn preview_template_deps(template: &str) -> PreviewDeps {
    template_dependencies(template)
}

/// Uniform maximum scroll offset keeping the last line anchored at the bottom of the pane.
#[inline]
pub(super) fn preview_max_scroll(line_count: usize, preview_rows: usize) -> usize {
    line_count.saturating_sub(preview_rows.max(1))
}

impl InteractiveController {
    pub(super) fn sync_preview(
        &mut self,
        state: &mut SessionState,
        ctx: &SessionCtx<'_>,
        preview_rows: usize,
    ) {
        let Some(ref spec) = ctx.ui_cfg.preview else {
            return;
        };
        if self.preview_runner.is_none() {
            return;
        }

        if !state.preview_hidden {
            if state.cursor_pos < state.matches.len() {
                ensure_ranked_at(state, state.cursor_pos, self.ranker.as_ref(), ctx);
            }
            let cur_idx = state.matches.get(state.cursor_pos).map(|m| m.item_index);
            let deps = ctx.preview_deps;
            let cur_key = PreviewKey::for_state(cur_idx, state, deps);
            if state.last_preview_key.as_ref() != Some(&cur_key) {
                state.last_preview_key = Some(cur_key);
                let should_run = cur_idx.is_some()
                    || deps.uses_query
                    || (deps.uses_selected && !state.selected_order.is_empty());
                if !should_run {
                    if let Some(ref mut runner) = self.preview_runner {
                        runner.cancel();
                    }
                    state.preview_lines.clear();
                    state.preview_running = false;
                    state.preview_user_scrolled = false;
                    state.active_preview_cmd = None;
                    state.dirty = true;
                } else {
                    let expanded =
                        expand_for_state(&spec.command, state, ctx, self.ranker.as_ref());
                    state.preview_gen = state.preview_gen.wrapping_add(1);
                    state.preview_scroll = spec.window.scroll_offset;
                    state.preview_user_scrolled = false;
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
                if spec.window.follow && !state.preview_user_scrolled {
                    state.preview_scroll =
                        preview_max_scroll(state.preview_lines.len(), preview_rows);
                }
                state.dirty = true;
            }
        }
    }

    pub(super) fn apply_preview_action(
        &mut self,
        action: &BindAction,
        state: &mut SessionState,
        ctx: &SessionCtx<'_>,
        preview_rows: usize,
    ) {
        if matches!(action, BindAction::TogglePreview) {
            if ctx.ui_cfg.preview.is_some() {
                state.preview_hidden = !state.preview_hidden;
                if state.preview_hidden {
                    if let Some(ref mut runner) = self.preview_runner {
                        runner.cancel();
                    }
                    state.preview_running = false;
                } else {
                    state.last_preview_key = None;
                    state.preview_user_scrolled = false;
                }
                state.dirty = true;
            }
            return;
        }

        if ctx.ui_cfg.preview.is_none() || state.preview_hidden {
            return;
        }

        let page = preview_rows.max(1);
        let half_page = (preview_rows / 2).max(1);
        let max_scroll = preview_max_scroll(state.preview_lines.len(), preview_rows);

        match action {
            BindAction::PreviewUp(n) => {
                state.preview_scroll = state.preview_scroll.saturating_sub(*n);
            }
            BindAction::PreviewDown(n) => {
                state.preview_scroll = state.preview_scroll.saturating_add(*n).min(max_scroll);
            }
            BindAction::PreviewPageUp => {
                state.preview_scroll = state.preview_scroll.saturating_sub(page);
            }
            BindAction::PreviewPageDown => {
                state.preview_scroll = state.preview_scroll.saturating_add(page).min(max_scroll);
            }
            BindAction::PreviewHalfPageUp => {
                state.preview_scroll = state.preview_scroll.saturating_sub(half_page);
            }
            BindAction::PreviewHalfPageDown => {
                state.preview_scroll = state
                    .preview_scroll
                    .saturating_add(half_page)
                    .min(max_scroll);
            }
            BindAction::PreviewTop => {
                state.preview_scroll = 0;
            }
            BindAction::PreviewBottom => {
                state.preview_scroll = max_scroll;
            }
            _ => unreachable!("apply_preview_action called only with preview actions"),
        }

        state.preview_user_scrolled = state.preview_scroll < max_scroll;
        state.dirty = true;
    }
}
