//! Multi-pane TUI frame renderer supporting alternate/inline frames, outer and preview borders,
//! pinned headers, ANSI color preservation, and `--nth`/`--with-nth` match highlighting.

mod layout;
mod preview;
#[cfg(test)]
mod tests;

use std::collections::BTreeSet;
use std::io::Write;

use crate::domain::{
    InteractiveConfig, ItemSpan, LayoutMode, PreviewWindowSpec, QueryPlan, SearchConfig, TermSize,
};
use crate::ports::{CorpusStore, MatcherScratch, PlanEvaluator};
use crate::text::ansi::{
    next_utf8_unit, rendered_char_width, strip_ansi_into, write_ansi_highlighted_line,
};
use crate::text::ansi_fields::apply_with_nth_ansi_into;
use crate::text::fields::{apply_with_nth_into, trace_plan_on_nth, TokenSpan};

use layout::{compute_layout, draw_border_box, Rect};
use preview::{render_preview_pane, scroll_indicator};

pub use layout::{
    compute_list_rows, compute_list_rows_at, compute_preview_rows, compute_preview_rows_at,
};

/// Read-only snapshot of the preview pane state passed to `render_frame`.
pub struct PreviewView<'a> {
    pub lines: &'a [Vec<u8>],
    pub scroll: usize,
    pub running: bool,
    pub hidden: bool,
    pub spec: &'a PreviewWindowSpec,
}

/// One visible match row supplied to `render_frame`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct VisibleMatch {
    /// Selection key checked against `RenderView::selected`.
    pub item_id: u32,
    /// Span locating raw item bytes inside `RenderView::corpus`.
    pub span: ItemSpan,
}

/// Viewport-only window of visible matches for `render_frame`, decoupling rendering from
/// full-corpus `ScoredItem` materialization.
#[derive(Clone, Copy)]
pub struct MatchWindow<'a> {
    pub total_matches: usize,
    pub offset: usize,
    pub rows: &'a [VisibleMatch],
}

impl MatchWindow<'_> {
    #[inline]
    pub fn total_matches(&self) -> usize {
        self.total_matches
    }

    #[inline]
    pub fn get(&self, rank: usize) -> Option<VisibleMatch> {
        rank.checked_sub(self.offset)
            .and_then(|i| self.rows.get(i).copied())
    }
}

/// Read-only view of all interactive TUI state needed to render a single frame.
pub struct RenderView<'a> {
    pub size: TermSize,
    pub origin_row: u16,
    pub effective_rows: u16,
    pub ui_cfg: &'a InteractiveConfig,
    pub search_cfg: &'a SearchConfig,
    pub prompt: &'a str,
    pub query: &'a str,
    pub cursor_byte: usize,
    pub plan: &'a QueryPlan,
    pub corpus: &'a dyn CorpusStore,
    pub header_lines: &'a [Vec<u8>],
    pub matches: MatchWindow<'a>,
    pub total_items: usize,
    pub stream_done: bool,
    pub cursor_pos: usize,
    pub scroll_offset: usize,
    pub selected: &'a BTreeSet<u32>,
    pub preview: Option<PreviewView<'a>>,
}

#[inline]
fn move_to(buf: &mut Vec<u8>, row: usize, col: usize) {
    let _ = write!(buf, "\x1b[{};{}H", row, col);
}

#[inline]
fn push_spaces(buf: &mut Vec<u8>, count: usize) {
    if count > 0 {
        let old = buf.len();
        buf.resize(old + count, b' ');
    }
}

#[inline]
fn pad_row_tail(buf: &mut Vec<u8>, pad_cols: usize, no_color: bool, is_cur: bool) {
    if !no_color {
        if is_cur {
            if pad_cols > 0 {
                buf.extend_from_slice(b"\x1b[0m\x1b[48;5;236m");
                push_spaces(buf, pad_cols);
            }
            buf.extend_from_slice(b"\x1b[0m");
        } else {
            buf.extend_from_slice(b"\x1b[0m");
            push_spaces(buf, pad_cols);
        }
    } else {
        push_spaces(buf, pad_cols);
    }
}

/// Writes `text` clipped to at most `max_cols` terminal display cells (replacing control chars
/// with spaces) and returns the number of display columns written.
#[inline]
fn write_clipped_str(buf: &mut Vec<u8>, text: &str, max_cols: usize) -> usize {
    write_highlighted_line(buf, text.as_bytes(), &[], max_cols, true, false)
}

/// Renders a single frame into `buf` with explicit `\x1b[row;colH` positioning relative to
/// `view.origin_row`, keeping inline regions and side-by-side panes strictly non-overlapping.
pub fn render_frame(
    buf: &mut Vec<u8>,
    view: &RenderView<'_>,
    evaluator: &dyn PlanEvaluator,
    scratch: &mut MatcherScratch,
) {
    buf.clear();

    let preview_hidden = view.preview.as_ref().map(|p| p.hidden).unwrap_or(true);
    let preview_spec = view.preview.as_ref().map(|p| p.spec);
    let layout = compute_layout(
        view.size,
        view.origin_row,
        view.effective_rows,
        view.ui_cfg.border,
        preview_spec,
        preview_hidden,
    );

    if layout.outer.w == 0 || layout.outer.h == 0 {
        return;
    }

    let no_color = view.ui_cfg.no_color;

    // Hide cursor while drawing; re-shown after final prompt cursor placement.
    buf.extend_from_slice(b"\x1b[?25l");

    if layout.draw_outer_border {
        draw_border_box(buf, layout.outer, view.ui_cfg.border, None, no_color);
    }

    if let (Some(pv), Some(pv_box), Some(pv_content)) = (
        view.preview.as_ref().filter(|p| !p.hidden),
        layout.preview_box,
        layout.preview_content,
    ) {
        if layout.draw_preview_border {
            let label = scroll_indicator(pv);
            draw_border_box(buf, pv_box, pv.spec.border, label.as_deref(), no_color);
        }
        render_preview_pane(buf, pv_content, pv, no_color);
    }

    let list = layout.list;
    if list.w == 0 || list.h == 0 {
        buf.extend_from_slice(b"\x1b[?25h");
        return;
    }

    let spinner = if view.stream_done {
        ""
    } else {
        " [walking...]"
    };
    let total_matches = view.matches.total_matches();
    let info_line = if view.ui_cfg.multi && !view.selected.is_empty() {
        format!(
            "  {}/{} ({}){}",
            total_matches,
            view.total_items,
            view.selected.len(),
            spinner
        )
    } else {
        format!("  {}/{}{}", total_matches, view.total_items, spinner)
    };

    let avail = list.h.saturating_sub(2);
    let total_headers = view
        .ui_cfg
        .header
        .len()
        .saturating_add(view.header_lines.len());
    let header_rows = total_headers.min(avail);
    let list_rows = avail - header_rows;

    let (prompt_row, info_row, header_start_row, list_start_row) = match view.ui_cfg.layout {
        LayoutMode::Reverse => (
            list.y,
            if list.h >= 2 { Some(list.y + 1) } else { None },
            list.y + 2,
            list.y + 2 + header_rows,
        ),
        LayoutMode::Default => {
            if list.h == 1 {
                (list.y, None, list.y, list.y)
            } else {
                (
                    list.y + list.h - 1,
                    Some(list.y + list.h - 2),
                    list.y + list_rows,
                    list.y,
                )
            }
        }
    };

    let cursor_screen_col = render_prompt_row(buf, list, prompt_row, view);

    if let Some(ir) = info_row {
        move_to(buf, ir, list.x);
        if !no_color {
            buf.extend_from_slice(b"\x1b[33m");
        }
        let written = write_clipped_str(buf, &info_line, list.w);
        if !no_color {
            buf.extend_from_slice(b"\x1b[0m");
        }
        push_spaces(buf, list.w.saturating_sub(written));
    }

    for i in 0..header_rows {
        let hbytes: &[u8] = if i < view.ui_cfg.header.len() {
            view.ui_cfg.header[i].as_bytes()
        } else {
            view.header_lines[i - view.ui_cfg.header.len()].as_slice()
        };
        render_header_row(buf, list, header_start_row + i, hbytes, view);
    }

    let mut strip_scratch: Vec<u8> = Vec::new();
    let mut with_nth_scratch: Vec<u8> = Vec::new();
    let mut token_scratch: Vec<TokenSpan> = Vec::new();
    let mut range_scratch: Vec<(usize, usize)> = Vec::new();

    let ansi = view.search_cfg.ansi;
    let has_with_nth = !view.search_cfg.field_transform.with_nth.is_empty();
    let is_identity = view.search_cfg.field_transform.is_identity();

    for r in 0..list_rows {
        let row_y = list_start_row + r;
        let mi = match view.ui_cfg.layout {
            LayoutMode::Reverse => view.scroll_offset.saturating_add(r),
            LayoutMode::Default => view.scroll_offset.saturating_add(list_rows - 1 - r),
        };
        move_to(buf, row_y, list.x);
        let Some(item) = view.matches.get(mi) else {
            push_spaces(buf, list.w);
            continue;
        };

        let is_cur = mi == view.cursor_pos;
        let is_sel = view.selected.contains(&item.item_id);
        let max_text_cols = write_row_gutter(buf, list.w, is_cur, is_sel, no_color);
        if max_text_cols == 0 {
            if !no_color {
                buf.extend_from_slice(b"\x1b[0m");
            }
            continue;
        }

        let raw = view.corpus.get_bytes(item.span);
        if !ansi {
            let display = if has_with_nth {
                apply_with_nth_into(
                    raw,
                    &view.search_cfg.field_transform,
                    &mut token_scratch,
                    &mut with_nth_scratch,
                )
            } else {
                raw
            };
            let trace = if !view.plan.is_empty() {
                if is_identity {
                    evaluator.eval_plan_trace(view.plan, display, view.search_cfg.scheme, scratch)
                } else {
                    trace_plan_on_nth(
                        view.plan,
                        display,
                        &view.search_cfg.field_transform,
                        view.search_cfg.scheme,
                        evaluator,
                        scratch,
                        &mut token_scratch,
                        &mut range_scratch,
                    )
                }
            } else {
                None
            };
            let positions = trace
                .as_ref()
                .map(|t| t.positions.as_slice())
                .unwrap_or(&[]);
            let written =
                write_highlighted_line(buf, display, positions, max_text_cols, no_color, is_cur);
            pad_row_tail(buf, max_text_cols.saturating_sub(written), no_color, is_cur);
        } else {
            let (display_raw, stripped): (&[u8], &[u8]) = if has_with_nth {
                apply_with_nth_ansi_into(
                    raw,
                    &view.search_cfg.field_transform.delimiter,
                    &view.search_cfg.field_transform.with_nth,
                    &mut with_nth_scratch,
                    &mut strip_scratch,
                );
                (with_nth_scratch.as_slice(), strip_scratch.as_slice())
            } else {
                let s = strip_ansi_into(raw, &mut strip_scratch);
                (raw, s)
            };
            let trace = if !view.plan.is_empty() {
                trace_plan_on_nth(
                    view.plan,
                    stripped,
                    &view.search_cfg.field_transform,
                    view.search_cfg.scheme,
                    evaluator,
                    scratch,
                    &mut token_scratch,
                    &mut range_scratch,
                )
            } else {
                None
            };
            let positions = trace
                .as_ref()
                .map(|t| t.positions.as_slice())
                .unwrap_or(&[]);
            let written = write_ansi_highlighted_line(
                buf,
                display_raw,
                positions,
                max_text_cols,
                no_color,
                is_cur,
            );
            pad_row_tail(buf, max_text_cols.saturating_sub(written), no_color, is_cur);
        }
    }

    let _ = write!(buf, "\x1b[{};{}H\x1b[?25h", prompt_row, cursor_screen_col);
}

fn render_prompt_row(buf: &mut Vec<u8>, list: Rect, row: usize, view: &RenderView<'_>) -> usize {
    let no_color = view.ui_cfg.no_color;
    let query = view.query;
    move_to(buf, row, list.x);

    let mut safe_cursor = view.cursor_byte.min(query.len());
    while safe_cursor > 0 && !query.is_char_boundary(safe_cursor) {
        safe_cursor -= 1;
    }

    if !no_color {
        buf.extend_from_slice(b"\x1b[1;34m");
    }
    let prompt_written = write_clipped_str(buf, view.prompt, list.w);
    if !no_color {
        buf.extend_from_slice(b"\x1b[0m");
    }

    let rem = list.w.saturating_sub(prompt_written);
    let cursor_cell_col: usize = query[..safe_cursor].chars().map(rendered_char_width).sum();
    if rem == 0 {
        return list.x + list.w.saturating_sub(1);
    }

    let (start_byte, scroll_cells) = if cursor_cell_col >= rem {
        let target = cursor_cell_col.saturating_sub(rem.saturating_sub(1));
        let mut cells = 0usize;
        let mut byte_pos = 0usize;
        for (idx, ch) in query[..safe_cursor].char_indices() {
            let w = rendered_char_width(ch);
            if cells >= target && w > 0 {
                byte_pos = idx;
                break;
            }
            cells += w;
            byte_pos = idx + ch.len_utf8();
        }
        while byte_pos < query.len() {
            let ch = query[byte_pos..].chars().next().unwrap();
            if rendered_char_width(ch) == 0 {
                byte_pos += ch.len_utf8();
            } else {
                break;
            }
        }
        (byte_pos, cells)
    } else {
        (0, 0)
    };

    let query_written = write_clipped_str(buf, &query[start_byte..], rem);
    push_spaces(buf, rem.saturating_sub(query_written));

    let rel_cursor = (prompt_written + cursor_cell_col.saturating_sub(scroll_cells))
        .min(list.w.saturating_sub(1));
    list.x + rel_cursor
}

fn render_header_row(
    buf: &mut Vec<u8>,
    list: Rect,
    row: usize,
    hbytes: &[u8],
    view: &RenderView<'_>,
) {
    let no_color = view.ui_cfg.no_color;
    move_to(buf, row, list.x);
    let (indent, text_w) = if list.w >= 2 {
        buf.extend_from_slice(b"  ");
        (2usize, list.w - 2)
    } else {
        (0usize, list.w)
    };
    if text_w == 0 {
        return;
    }

    if !no_color {
        buf.extend_from_slice(b"\x1b[36m");
    }
    let written = if view.search_cfg.ansi {
        write_ansi_highlighted_line(buf, hbytes, &[], text_w, no_color, false)
    } else {
        write_highlighted_line(buf, hbytes, &[], text_w, true, false)
    };
    if !no_color {
        buf.extend_from_slice(b"\x1b[0m");
    }
    push_spaces(buf, list.w.saturating_sub(indent + written));
}

fn write_row_gutter(
    buf: &mut Vec<u8>,
    list_w: usize,
    is_cur: bool,
    is_sel: bool,
    no_color: bool,
) -> usize {
    if list_w == 0 {
        return 0;
    }
    if list_w == 1 {
        if is_cur && !no_color {
            buf.extend_from_slice(b"\x1b[48;5;236m\x1b[1;31m>");
        } else if is_cur {
            buf.push(b'>');
        } else if is_sel && !no_color {
            buf.extend_from_slice(b"\x1b[1;35m*");
        } else if is_sel {
            buf.push(b'*');
        } else {
            buf.push(b' ');
        }
        return 0;
    }

    match (is_cur, is_sel, no_color) {
        (true, true, false) => {
            buf.extend_from_slice(b"\x1b[48;5;236m\x1b[1;31m>\x1b[1;35m*\x1b[0m\x1b[48;5;236m");
        }
        (true, true, true) => buf.extend_from_slice(b">*"),
        (true, false, false) => {
            buf.extend_from_slice(b"\x1b[48;5;236m\x1b[1;31m> \x1b[0m\x1b[48;5;236m");
        }
        (true, false, true) => buf.extend_from_slice(b"> "),
        (false, true, false) => buf.extend_from_slice(b"\x1b[1;35m* \x1b[0m"),
        (false, true, true) => buf.extend_from_slice(b"* "),
        (false, false, _) => buf.extend_from_slice(b"  "),
    }
    list_w - 2
}

/// Renders raw `bytes` into `buf` using maximal-subpart UTF-8 decoding so byte offsets align
/// 1:1 with matcher `positions`, clipping strictly to `max_cols` terminal display cells.
fn write_highlighted_line(
    buf: &mut Vec<u8>,
    bytes: &[u8],
    positions: &[usize],
    max_cols: usize,
    no_color: bool,
    is_cur: bool,
) -> usize {
    if max_cols == 0 || bytes.is_empty() {
        return 0;
    }

    let mut pos_ptr = 0usize;
    let mut byte_idx = 0usize;
    let mut col = 0usize;
    let mut in_hl = false;

    while byte_idx < bytes.len() {
        let (unit_len, ch_opt) = next_utf8_unit(&bytes[byte_idx..]);
        let w = match ch_opt {
            Some(ch) => rendered_char_width(ch),
            None => 1,
        };
        if w > 0 && col + w > max_cols {
            break;
        }

        while pos_ptr < positions.len() && positions[pos_ptr] < byte_idx {
            pos_ptr += 1;
        }
        let is_match = pos_ptr < positions.len() && positions[pos_ptr] == byte_idx;
        if !no_color {
            if is_match && !in_hl {
                buf.extend_from_slice(b"\x1b[1;32m");
                in_hl = true;
            } else if !is_match && in_hl {
                if is_cur {
                    buf.extend_from_slice(b"\x1b[0m\x1b[48;5;236m");
                } else {
                    buf.extend_from_slice(b"\x1b[0m");
                }
                in_hl = false;
            }
        }

        match ch_opt {
            Some(ch) if ch.is_control() => buf.push(b' '),
            Some(_) => buf.extend_from_slice(&bytes[byte_idx..byte_idx + unit_len]),
            None => buf.extend_from_slice("\u{FFFD}".as_bytes()),
        }

        byte_idx += unit_len;
        col += w;
    }
    col
}
