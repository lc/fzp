//! Terminal rectangle layout calculation and box-border drawing for TUI frames.

use crate::domain::{
    BorderStyle, InteractiveConfig, PreviewPosition, PreviewWindowSpec, TermSize,
};
use crate::text::ansi::str_display_width;

use super::move_to;

/// 1-based terminal rectangle `(x, y, w, h)`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) struct Rect {
    pub(super) x: usize,
    pub(super) y: usize,
    pub(super) w: usize,
    pub(super) h: usize,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) struct FrameLayout {
    pub(super) outer: Rect,
    pub(super) draw_outer_border: bool,
    pub(super) list: Rect,
    pub(super) preview_box: Option<Rect>,
    pub(super) preview_content: Option<Rect>,
    pub(super) draw_preview_border: bool,
}

impl FrameLayout {
    fn list_only(outer: Rect, list: Rect, draw_outer_border: bool) -> Self {
        Self {
            outer,
            draw_outer_border,
            list,
            preview_box: None,
            preview_content: None,
            draw_preview_border: false,
        }
    }
}

fn inset_border(rect: Rect, style: BorderStyle) -> (Rect, bool) {
    if style == BorderStyle::None {
        return (rect, false);
    }
    let top = usize::from(style.has_top());
    let bottom = usize::from(style.has_bottom());
    let left = usize::from(style.has_left());
    let right = usize::from(style.has_right());
    // Omit borders when the terminal is too small to preserve at least a 1x1 interior.
    if rect.w > left + right && rect.h > top + bottom {
        (
            Rect {
                x: rect.x + left,
                y: rect.y + top,
                w: rect.w - left - right,
                h: rect.h - top - bottom,
            },
            true,
        )
    } else {
        (rect, false)
    }
}

pub(super) fn compute_layout(
    size: TermSize,
    origin_row: u16,
    effective_rows: u16,
    border: BorderStyle,
    preview_spec: Option<&PreviewWindowSpec>,
    preview_hidden: bool,
) -> FrameLayout {
    let origin_y = origin_row.max(1) as usize;
    let term_w = size.cols as usize;
    let term_h = size.rows as usize;
    let max_h = term_h.saturating_sub(origin_y.saturating_sub(1));
    let frame_h = (effective_rows as usize).min(term_h).min(max_h);
    let outer = Rect {
        x: 1,
        y: origin_y,
        w: term_w,
        h: frame_h,
    };

    if outer.w == 0 || outer.h == 0 {
        let empty = Rect {
            x: 1,
            y: origin_y,
            w: 0,
            h: 0,
        };
        return FrameLayout::list_only(empty, empty, false);
    }

    let (inner, draw_outer_border) = inset_border(outer, border);

    let active_spec = if preview_hidden { None } else { preview_spec };
    let Some(spec) = active_spec else {
        return FrameLayout::list_only(outer, inner, draw_outer_border);
    };

    let explicit_zero = spec.size_fixed == Some(0)
        || (spec.size_fixed.is_none() && spec.size_percent == 0);
    if explicit_zero {
        return FrameLayout::list_only(outer, inner, draw_outer_border);
    }

    let (list_rect, pv_box) = match spec.position {
        PreviewPosition::Right | PreviewPosition::Left => {
            if inner.w < 2 {
                (inner, None)
            } else {
                let desired = match spec.size_fixed {
                    Some(n) => n as usize,
                    None => (inner.w * (spec.size_percent.min(99) as usize)) / 100,
                };
                let pv_w = desired.clamp(1, inner.w - 1);
                let list_w = inner.w - pv_w;
                match spec.position {
                    PreviewPosition::Right => (
                        Rect {
                            x: inner.x,
                            y: inner.y,
                            w: list_w,
                            h: inner.h,
                        },
                        Some(Rect {
                            x: inner.x + list_w,
                            y: inner.y,
                            w: pv_w,
                            h: inner.h,
                        }),
                    ),
                    PreviewPosition::Left => (
                        Rect {
                            x: inner.x + pv_w,
                            y: inner.y,
                            w: list_w,
                            h: inner.h,
                        },
                        Some(Rect {
                            x: inner.x,
                            y: inner.y,
                            w: pv_w,
                            h: inner.h,
                        }),
                    ),
                    _ => unreachable!(),
                }
            }
        }
        PreviewPosition::Up | PreviewPosition::Down => {
            if inner.h < 2 {
                (inner, None)
            } else {
                let desired = match spec.size_fixed {
                    Some(n) => n as usize,
                    None => (inner.h * (spec.size_percent.min(99) as usize)) / 100,
                };
                let pv_h = desired.clamp(1, inner.h - 1);
                let list_h = inner.h - pv_h;
                match spec.position {
                    PreviewPosition::Up => (
                        Rect {
                            x: inner.x,
                            y: inner.y + pv_h,
                            w: inner.w,
                            h: list_h,
                        },
                        Some(Rect {
                            x: inner.x,
                            y: inner.y,
                            w: inner.w,
                            h: pv_h,
                        }),
                    ),
                    PreviewPosition::Down => (
                        Rect {
                            x: inner.x,
                            y: inner.y,
                            w: inner.w,
                            h: list_h,
                        },
                        Some(Rect {
                            x: inner.x,
                            y: inner.y + list_h,
                            w: inner.w,
                            h: pv_h,
                        }),
                    ),
                    _ => unreachable!(),
                }
            }
        }
    };

    let (preview_content, draw_preview_border) = match pv_box {
        Some(pb) => {
            let (content, draw_b) = inset_border(pb, spec.border);
            (Some(content), draw_b)
        }
        None => (None, false),
    };

    FrameLayout {
        outer,
        draw_outer_border,
        list: list_rect,
        preview_box: pv_box,
        preview_content,
        draw_preview_border,
    }
}

/// Computes the number of visible candidate list rows at a specific 1-based `origin_row`,
/// using the same geometry clamp and zero-dimension guards as `render_frame`.
pub fn compute_list_rows_at(
    size: TermSize,
    origin_row: u16,
    effective_rows: u16,
    ui_cfg: &InteractiveConfig,
    num_header_lines: usize,
    preview_hidden: bool,
) -> usize {
    let preview_spec = ui_cfg.preview.as_ref().map(|p| &p.window);
    let layout = compute_layout(
        size,
        origin_row,
        effective_rows,
        ui_cfg.border,
        preview_spec,
        preview_hidden,
    );
    if layout.outer.w == 0 || layout.outer.h == 0 || layout.list.w == 0 || layout.list.h == 0 {
        return 0;
    }
    let avail = layout.list.h.saturating_sub(2);
    let header_rows = ui_cfg
        .header
        .len()
        .saturating_add(num_header_lines)
        .min(avail);
    avail - header_rows
}

/// Computes the number of visible candidate list rows given terminal geometry, borders,
/// headers (`--header` + `--header-lines`), and preview pane split.
pub fn compute_list_rows(
    size: TermSize,
    effective_rows: u16,
    ui_cfg: &InteractiveConfig,
    num_header_lines: usize,
    preview_hidden: bool,
) -> usize {
    compute_list_rows_at(
        size,
        1,
        effective_rows,
        ui_cfg,
        num_header_lines,
        preview_hidden,
    )
}

/// Computes the number of visible content rows inside the preview pane at a specific 1-based
/// `origin_row` (`0` when hidden, zero-width, or too small to split).
pub fn compute_preview_rows_at(
    size: TermSize,
    origin_row: u16,
    effective_rows: u16,
    ui_cfg: &InteractiveConfig,
    preview_hidden: bool,
) -> usize {
    let preview_spec = ui_cfg.preview.as_ref().map(|p| &p.window);
    let layout = compute_layout(
        size,
        origin_row,
        effective_rows,
        ui_cfg.border,
        preview_spec,
        preview_hidden,
    );
    if layout.outer.w == 0 || layout.outer.h == 0 {
        return 0;
    }
    layout
        .preview_content
        .filter(|r| r.w > 0 && r.h > 0)
        .map(|r| r.h)
        .unwrap_or(0)
}

/// Computes the number of visible content rows inside the preview pane (`0` when hidden
/// or when the terminal is too small to split).
pub fn compute_preview_rows(
    size: TermSize,
    effective_rows: u16,
    ui_cfg: &InteractiveConfig,
    preview_hidden: bool,
) -> usize {
    compute_preview_rows_at(size, 1, effective_rows, ui_cfg, preview_hidden)
}

fn draw_horizontal_edge(
    buf: &mut Vec<u8>,
    rect: Rect,
    row: usize,
    style: BorderStyle,
    is_top: bool,
    label: Option<&str>,
) {
    let has_left = style.has_left();
    let has_right = style.has_right();
    let (tl, tr, bl, br, h, _) = style.glyphs();
    let (left_glyph, right_glyph) = if is_top { (tl, tr) } else { (bl, br) };

    move_to(buf, row, rect.x);
    if rect.w == 1 {
        let glyph = if has_left {
            left_glyph
        } else if has_right {
            right_glyph
        } else {
            h
        };
        buf.extend_from_slice(glyph.as_bytes());
        return;
    }

    let left_used = usize::from(has_left);
    let right_used = usize::from(has_right);
    if has_left {
        buf.extend_from_slice(left_glyph.as_bytes());
    }
    let mid_w = rect.w.saturating_sub(left_used + right_used);
    let label = label.filter(|l| !l.is_empty() && str_display_width(l) <= mid_w);
    if let Some(lbl) = label {
        let lbl_cols = str_display_width(lbl);
        let right_pad = usize::from(mid_w > lbl_cols);
        let left_bars = mid_w - lbl_cols - right_pad;
        for _ in 0..left_bars {
            buf.extend_from_slice(h.as_bytes());
        }
        buf.extend_from_slice(lbl.as_bytes());
        for _ in 0..right_pad {
            buf.extend_from_slice(h.as_bytes());
        }
    } else {
        for _ in 0..mid_w {
            buf.extend_from_slice(h.as_bytes());
        }
    }
    if has_right {
        buf.extend_from_slice(right_glyph.as_bytes());
    }
}

pub(super) fn draw_border_box(
    buf: &mut Vec<u8>,
    rect: Rect,
    style: BorderStyle,
    top_label: Option<&str>,
    no_color: bool,
) {
    if rect.w == 0 || rect.h == 0 || style == BorderStyle::None {
        return;
    }
    let has_top = style.has_top();
    let has_bottom = style.has_bottom();
    let has_left = style.has_left();
    let has_right = style.has_right();
    let (_, _, _, _, _, v) = style.glyphs();

    if !no_color {
        buf.extend_from_slice(b"\x1b[90m");
    }

    if has_top {
        draw_horizontal_edge(buf, rect, rect.y, style, true, top_label);
    }

    let side_start = rect.y + usize::from(has_top);
    let side_end = rect.y + rect.h - usize::from(has_bottom);
    for r in side_start..side_end {
        if has_left {
            move_to(buf, r, rect.x);
            buf.extend_from_slice(v.as_bytes());
        }
        if has_right && (rect.w > 1 || !has_left) {
            move_to(buf, r, rect.x + rect.w - 1);
            buf.extend_from_slice(v.as_bytes());
        }
    }

    if has_bottom && (rect.h > 1 || !has_top) {
        draw_horizontal_edge(buf, rect, rect.y + rect.h - 1, style, false, None);
    }

    if !no_color {
        buf.extend_from_slice(b"\x1b[0m");
    }
}
