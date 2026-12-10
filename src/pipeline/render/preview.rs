//! Preview pane rendering with display-width-aware soft wrapping, parsed SGR state
//! carry-over, and scroll indicator formatting.

use crate::text::ansi::{
    next_utf8_unit, rendered_char_width, scan_escape_seq, write_ansi_highlighted_line, SgrState,
};

use super::layout::Rect;
use super::{move_to, push_spaces, PreviewView};

/// Formats the border scroll indicator (`" cur/total "` or `" ... "` while running).
pub(super) fn scroll_indicator(pv: &PreviewView<'_>) -> Option<String> {
    if !pv.lines.is_empty() {
        let cur = pv.scroll.saturating_add(1).min(pv.lines.len());
        Some(format!(" {}/{} ", cur, pv.lines.len()))
    } else if pv.running {
        Some(" ... ".to_string())
    } else {
        None
    }
}

pub(super) fn render_preview_pane(
    buf: &mut Vec<u8>,
    rect: Rect,
    pv: &PreviewView<'_>,
    no_color: bool,
) {
    if rect.w == 0 || rect.h == 0 {
        return;
    }

    if !pv.spec.wrap {
        for r in 0..rect.h {
            move_to(buf, rect.y + r, rect.x);
            if let Some(line) = pv.lines.get(pv.scroll.saturating_add(r)) {
                let written = write_ansi_highlighted_line(buf, line, &[], rect.w, no_color, false);
                if !no_color {
                    buf.extend_from_slice(b"\x1b[0m");
                }
                push_spaces(buf, rect.w.saturating_sub(written));
            } else {
                push_spaces(buf, rect.w);
            }
        }
        return;
    }

    let mut row = 0usize;
    let mut line_idx = pv.scroll;

    while row < rect.h && line_idx < pv.lines.len() {
        let line = pv.lines[line_idx].as_slice();
        let mut chunk_sgr = SgrState::default();
        let mut carried_sgr = SgrState::default();
        let mut pos = 0usize;
        let mut chunk_start = 0usize;
        let mut chunk_cols = 0usize;
        let mut emitted_any = false;

        while pos < line.len() && row < rect.h {
            if line[pos] == 0x1b {
                let (consumed, is_sgr) = scan_escape_seq(&line[pos..]);
                let seq = &line[pos..pos + consumed];
                pos += consumed;
                if !no_color && is_sgr {
                    carried_sgr.apply_seq(seq);
                }
                continue;
            }

            let (step, ch_opt) = next_utf8_unit(&line[pos..]);
            let w = match ch_opt {
                Some(ch) => rendered_char_width(ch),
                None => 1,
            };

            if w > 0 && chunk_cols + w > rect.w {
                if chunk_cols > 0 {
                    emit_wrapped_chunk(
                        buf,
                        rect,
                        row,
                        chunk_sgr,
                        &line[chunk_start..pos],
                        no_color,
                    );
                    row += 1;
                    emitted_any = true;
                    chunk_sgr = carried_sgr;
                    chunk_start = pos;
                    chunk_cols = 0;
                    if row >= rect.h {
                        break;
                    }
                }
                if w > rect.w {
                    // Single glyph wider than the pane: emit a blank row and advance so wrapping terminates.
                    emit_wrapped_chunk(buf, rect, row, chunk_sgr, &[], no_color);
                    row += 1;
                    emitted_any = true;
                    pos += step;
                    chunk_sgr = carried_sgr;
                    chunk_start = pos;
                    continue;
                }
            }

            pos += step;
            chunk_cols += w;
        }

        if row < rect.h && (!emitted_any || chunk_start < line.len()) {
            emit_wrapped_chunk(
                buf,
                rect,
                row,
                chunk_sgr,
                &line[chunk_start..pos],
                no_color,
            );
            row += 1;
        }

        line_idx += 1;
    }

    while row < rect.h {
        move_to(buf, rect.y + row, rect.x);
        push_spaces(buf, rect.w);
        row += 1;
    }
}

fn emit_wrapped_chunk(
    buf: &mut Vec<u8>,
    rect: Rect,
    row: usize,
    sgr: SgrState,
    bytes: &[u8],
    no_color: bool,
) {
    move_to(buf, rect.y + row, rect.x);
    if !no_color {
        sgr.write_sgr(buf);
    }
    let written = write_ansi_highlighted_line(buf, bytes, &[], rect.w, no_color, false);
    if !no_color {
        buf.extend_from_slice(b"\x1b[0m");
    }
    push_spaces(buf, rect.w.saturating_sub(written));
}
