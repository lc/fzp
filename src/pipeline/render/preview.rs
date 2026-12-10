//! Preview pane rendering with soft line wrapping, SGR state carry-over, and scroll indicator.

use crate::text::ansi::{
    next_utf8_unit, scan_escape_seq, strip_ansi_into, update_active_sgr,
    write_ansi_highlighted_line,
};

use super::layout::Rect;
use super::{count_visible_chars, move_to, push_spaces, PreviewView};

struct WrappedChunk<'a> {
    sgr: &'a [u8],
    bytes: &'a [u8],
    cols: usize,
}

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
    strip_scratch: &mut Vec<u8>,
) {
    if rect.w == 0 || rect.h == 0 {
        return;
    }

    if !pv.spec.wrap {
        for r in 0..rect.h {
            move_to(buf, rect.y + r, rect.x);
            if let Some(line) = pv.lines.get(pv.scroll.saturating_add(r)) {
                write_ansi_highlighted_line(buf, line, &[], rect.w, no_color, false);
                let stripped = strip_ansi_into(line, strip_scratch);
                let written = count_visible_chars(stripped, rect.w);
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
    let mut chunk_sgr: Vec<u8> = Vec::new();
    let mut carried_sgr: Vec<u8> = Vec::new();

    while row < rect.h && line_idx < pv.lines.len() {
        let line = pv.lines[line_idx].as_slice();
        chunk_sgr.clear();
        carried_sgr.clear();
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
                    update_active_sgr(&mut carried_sgr, seq);
                }
                continue;
            }

            if chunk_cols == rect.w {
                emit_wrapped_chunk(
                    buf,
                    rect,
                    row,
                    WrappedChunk {
                        sgr: &chunk_sgr,
                        bytes: &line[chunk_start..pos],
                        cols: chunk_cols,
                    },
                    no_color,
                );
                row += 1;
                emitted_any = true;
                chunk_sgr.clear();
                chunk_sgr.extend_from_slice(&carried_sgr);
                chunk_start = pos;
                chunk_cols = 0;
                if row >= rect.h {
                    break;
                }
            }

            let (step, _) = next_utf8_unit(&line[pos..]);
            pos += step;
            chunk_cols += 1;
        }

        if row < rect.h && (!emitted_any || chunk_start < line.len()) {
            emit_wrapped_chunk(
                buf,
                rect,
                row,
                WrappedChunk {
                    sgr: &chunk_sgr,
                    bytes: &line[chunk_start..pos],
                    cols: chunk_cols,
                },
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
    chunk: WrappedChunk<'_>,
    no_color: bool,
) {
    move_to(buf, rect.y + row, rect.x);
    if !no_color && !chunk.sgr.is_empty() {
        buf.extend_from_slice(chunk.sgr);
    }
    write_ansi_highlighted_line(buf, chunk.bytes, &[], rect.w, no_color, false);
    if !no_color {
        buf.extend_from_slice(b"\x1b[0m");
    }
    push_spaces(buf, rect.w.saturating_sub(chunk.cols));
}
