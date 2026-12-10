use std::io;

use crate::domain::SearchConfig;
use crate::matcher::simd::{find_byte, rfind_byte};
use crate::ports::{CorpusStore, ResultSink};
use crate::text::ansi::strip_ansi_into;

use super::FilterStats;

/// Advances past up to `*remaining` delimited lines in `slab`, returning the byte offset
/// of the first unskipped line (or `slab.len()` if the entire slab was consumed).
#[inline]
pub(super) fn skip_lines_in_slab(slab: &[u8], delim: u8, remaining: &mut usize) -> usize {
    let mut pos = 0usize;
    while *remaining > 0 && pos < slab.len() {
        let end = match find_byte(&slab[pos..], delim) {
            Some(rel) => pos + rel,
            None => slab.len(),
        };
        *remaining -= 1;
        pos = if end < slab.len() {
            end + 1
        } else {
            slab.len()
        };
    }
    pos
}

/// Emits an empty-query corpus directly to `sink`, handling `--header-lines`, `--tac`,
/// `--ansi`, and delimiter translation without building score records.
pub(super) fn passthrough_corpus(
    corpus: &dyn CorpusStore,
    config: &SearchConfig,
    sink: &mut dyn ResultSink,
) -> io::Result<FilterStats> {
    if corpus.total_bytes() == 0 {
        if config.print_query {
            sink.flush()?;
        }
        return Ok(FilterStats { matched_count: 0 });
    }

    let delim = config.delimiter;
    let out_delim = config.output_delimiter;

    // Skip --header-lines before passthrough emission or --tac reversal.
    let mut remaining_skip = config.header_lines;
    let mut slab_starts = Vec::with_capacity(corpus.slab_count());
    for slab_id in 0..corpus.slab_count() {
        let slab = corpus.slab_bytes(slab_id);
        let start = if remaining_skip > 0 {
            skip_lines_in_slab(slab, delim, &mut remaining_skip)
        } else {
            0
        };
        slab_starts.push(start);
    }

    if !config.tac {
        if !config.ansi && delim == out_delim {
            let mut last_byte: Option<u8> = None;
            let mut matched = 0usize;
            for (slab_id, &start) in slab_starts.iter().enumerate() {
                let slab = corpus.slab_bytes(slab_id);
                if start >= slab.len() {
                    continue;
                }
                let slice = &slab[start..];
                sink.write_raw(slice)?;
                matched = 1;
                last_byte = slice.last().copied();
            }
            if let Some(b) = last_byte {
                if b != out_delim {
                    sink.write_raw(&[out_delim])?;
                }
            }
            if matched > 0 || config.print_query {
                sink.flush()?;
            }
            return Ok(FilterStats {
                matched_count: matched,
            });
        }

        let mut ansi_scratch = Vec::new();
        let mut count = 0usize;
        for (slab_id, &start) in slab_starts.iter().enumerate() {
            let slab = corpus.slab_bytes(slab_id);
            let mut pos = start;
            while pos < slab.len() {
                let end = match find_byte(&slab[pos..], delim) {
                    Some(rel) => pos + rel,
                    None => slab.len(),
                };
                let raw = &slab[pos..end];
                let out_line = if config.ansi {
                    strip_ansi_into(raw, &mut ansi_scratch)
                } else {
                    raw
                };
                sink.write_item(out_line, out_delim)?;
                count += 1;
                pos = if end < slab.len() {
                    end + 1
                } else {
                    slab.len()
                };
            }
        }
        if count > 0 || config.print_query {
            sink.flush()?;
        }
        return Ok(FilterStats {
            matched_count: count,
        });
    }

    // Zero-copy backward line scan from the last slab to the first for --tac.
    let mut ansi_scratch = Vec::new();
    let mut count = 0usize;
    for slab_id in (0..corpus.slab_count()).rev() {
        let slab = corpus.slab_bytes(slab_id);
        let start = slab_starts[slab_id];
        if start >= slab.len() {
            continue;
        }
        let slice = &slab[start..];
        let mut end = if slice[slice.len() - 1] == delim {
            slice.len() - 1
        } else {
            slice.len()
        };
        loop {
            let line_start = match rfind_byte(&slice[..end], delim) {
                Some(rel) => rel + 1,
                None => 0,
            };
            let raw = &slice[line_start..end];
            let out_line = if config.ansi {
                strip_ansi_into(raw, &mut ansi_scratch)
            } else {
                raw
            };
            sink.write_item(out_line, out_delim)?;
            count += 1;
            if line_start == 0 {
                break;
            }
            end = line_start - 1;
        }
    }
    if count > 0 || config.print_query {
        sink.flush()?;
    }
    Ok(FilterStats {
        matched_count: count,
    })
}
