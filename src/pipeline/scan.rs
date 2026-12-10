use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Mutex;

use crate::domain::{ItemSpan, QueryPlan, ScoreScheme, ScoredItem, TermMatch};
use crate::ingest::partition_delimited_ranges;
use crate::matcher::query::{byte_rarity_weight, is_ultra_rare_byte};
use crate::matcher::simd::{
    find_byte, find_byte_or_non_ascii, find_delim_and_ascii_16, is_all_ascii, rfind_byte,
    trimmed_char_len_ascii_hint,
};
use crate::matcher::smith_waterman::compute_pathname_len;
use crate::ports::{CorpusStore, MatcherScratch, PlanEvaluator};

use super::filter::adjust_span_for_tiebreak;

/// Dynamic work-stealing chunk size; keeps scheduling fine enough to avoid
/// tail stragglers on heterogeneous P/E cores.
const TARGET_WORK_CHUNK_BYTES: usize = 1024 * 1024;

/// Number of lines batched per `PlanEvaluator::eval_lines_batch` call.
pub(super) const LINE_MICRO_BATCH: usize = 1024;

/// Per-block item limit for `SegmentedCollector`.
const SEG_BLOCK_CAP: usize = 8192;

/// Fixed-size block collector that allocates nothing on zero-match scans and
/// avoids repeatedly growing and copying a single large vector.
pub(super) struct SegmentedCollector<T> {
    blocks: Vec<Vec<T>>,
    cur: Vec<T>,
}

impl<T> SegmentedCollector<T> {
    #[inline]
    pub(super) fn new() -> Self {
        Self {
            blocks: Vec::new(),
            cur: Vec::new(),
        }
    }

    #[inline]
    pub(super) fn push(&mut self, item: T) {
        if self.cur.len() == SEG_BLOCK_CAP {
            let full = std::mem::replace(&mut self.cur, Vec::with_capacity(SEG_BLOCK_CAP));
            self.blocks.push(full);
        }
        self.cur.push(item);
    }

    pub(super) fn into_blocks(mut self) -> Vec<Vec<T>> {
        if !self.cur.is_empty() {
            self.blocks.push(self.cur);
        }
        self.blocks
    }

    pub(super) fn into_flat_vec(self) -> Vec<T> {
        if self.blocks.is_empty() {
            return self.cur;
        }
        let total: usize = self.blocks.iter().map(|b| b.len()).sum::<usize>() + self.cur.len();
        let mut out = Vec::with_capacity(total);
        for b in self.blocks {
            out.extend(b);
        }
        out.extend(self.cur);
        out
    }
}

#[derive(Debug, Clone, Copy)]
pub(super) struct RareJumpAnchor {
    needle: u8,
    case_sensitive: bool,
    check_non_ascii: bool,
}

/// Picks an ultra-rare required byte from a single-term positive ASCII clause so
/// scanning can jump across non-matching regions without splitting every line.
pub(super) fn pick_rare_jump_anchor(plan: &QueryPlan, delim: u8) -> Option<RareJumpAnchor> {
    let mut best: Option<(u8, RareJumpAnchor)> = None;
    let check_non_ascii = !plan.literal;

    for clause in &plan.clauses {
        if clause.terms.len() != 1 {
            continue;
        }
        let t = &clause.terms[0];
        if t.inverse || !t.is_ascii || t.raw_pattern.len() < 2 {
            continue;
        }
        let pat = if t.case_sensitive {
            &t.raw_pattern
        } else {
            &t.lower_pattern
        };
        for &b in pat {
            if b == delim || b.is_ascii_whitespace() {
                continue;
            }
            if is_ultra_rare_byte(b, t.case_sensitive) {
                let w = byte_rarity_weight(b, t.case_sensitive);
                let cand = RareJumpAnchor {
                    needle: b,
                    case_sensitive: t.case_sensitive,
                    check_non_ascii,
                };
                if match best {
                    None => true,
                    Some((bw, _)) => w < bw,
                } {
                    best = Some((w, cand));
                }
            }
        }
    }

    best.map(|(_, a)| a)
}

#[allow(clippy::too_many_arguments)]
#[inline]
pub(super) fn make_scored_item(
    line: &[u8],
    is_ascii: bool,
    tm: TermMatch,
    needs_pathname: bool,
    trim_begin: bool,
    item_index: u32,
    slab_id: u32,
    offset: u32,
) -> ScoredItem {
    let pathname_len = if needs_pathname {
        compute_pathname_len(line)
    } else {
        0
    };
    let (adj_begin, adj_end) = adjust_span_for_tiebreak(line, tm.begin, tm.end, trim_begin);
    ScoredItem {
        score: tm.score,
        match_begin: adj_begin,
        match_end: adj_end,
        item_len: line.len() as u32,
        sort_len: trimmed_char_len_ascii_hint(line, is_ascii),
        pathname_len,
        item_index,
        slab_id,
        offset,
    }
}

/// Scans `[start..end)` of `slab`, emitting each matched line to `push_item`.
/// Uses rare-byte jumping when a sound anchor exists, otherwise fuses delimiter
/// and ASCII scanning with batched evaluation.
#[allow(clippy::too_many_arguments)]
#[inline]
pub(super) fn scan_slab_range<T, FPush>(
    slab: &[u8],
    start: usize,
    end: usize,
    delim: u8,
    rare_anchor: Option<RareJumpAnchor>,
    plan: &QueryPlan,
    scheme: ScoreScheme,
    needs_span: bool,
    evaluator: &dyn PlanEvaluator,
    scratch: &mut MatcherScratch,
    lines_buf: &mut Vec<(u32, u32, bool)>,
    batch_out: &mut Vec<(usize, TermMatch)>,
    collector: &mut SegmentedCollector<T>,
    mut push_item: FPush,
) where
    FPush: FnMut(u32, &[u8], bool, TermMatch, &mut SegmentedCollector<T>),
{
    if let Some(anchor) = rare_anchor {
        let mut pos = start;
        while pos < end {
            let Some(rel) = find_byte_or_non_ascii(
                &slab[pos..end],
                anchor.needle,
                anchor.case_sensitive,
                anchor.check_non_ascii,
            ) else {
                break;
            };
            let hit = pos + rel;
            let line_start = match rfind_byte(&slab[pos..hit], delim) {
                Some(r) => pos + r + 1,
                None => pos,
            };
            let line_end = match find_byte(&slab[hit..end], delim) {
                Some(r) => hit + r,
                None => end,
            };
            let line = &slab[line_start..line_end];
            let line_ascii = is_all_ascii(line);
            if let Some(tm) =
                evaluator.eval_plan_hint(plan, line, scheme, line_ascii, needs_span, scratch)
            {
                push_item(line_start as u32, line, line_ascii, tm, collector);
            }
            pos = if line_end < end { line_end + 1 } else { end };
        }
        return;
    }

    let mut pos = start;
    while pos < end {
        lines_buf.clear();
        while pos < end && lines_buf.len() < LINE_MICRO_BATCH {
            let (rel_opt, is_ascii) = find_delim_and_ascii_16(&slab[pos..end], delim);
            let line_end = match rel_opt {
                Some(rel) => pos + rel,
                None => end,
            };
            lines_buf.push((pos as u32, (line_end - pos) as u32, is_ascii));
            pos = if line_end < end { line_end + 1 } else { end };
        }
        batch_out.clear();
        evaluator.eval_lines_batch(plan, slab, lines_buf, scheme, needs_span, scratch, batch_out);
        for &(lidx, tm) in batch_out.iter() {
            let (off, len, is_ascii) = lines_buf[lidx];
            let st = off as usize;
            let line = &slab[st..st + len as usize];
            push_item(off, line, is_ascii, tm, collector);
        }
    }
}

/// Dispatches `scan_range` either inline (small slabs or single-threaded) or via
/// dynamic work-stealing across ~1 MiB delimiter-aligned ranges, returning
/// non-empty chunk block lists in strict input chunk order.
pub(super) fn scan_slab_parallel<T, FScan>(
    slab: &[u8],
    delim: u8,
    threads: usize,
    scan_range: FScan,
) -> Vec<Vec<Vec<T>>>
where
    T: Send,
    FScan: Fn(
            usize,
            usize,
            &mut MatcherScratch,
            &mut Vec<(u32, u32, bool)>,
            &mut Vec<(usize, TermMatch)>,
            &mut SegmentedCollector<T>,
        ) + Sync,
{
    let effective_threads = if slab.len() < 32 * 1024 || threads <= 1 {
        1
    } else {
        threads
    };

    if effective_threads == 1 {
        let mut scratch = MatcherScratch::with_capacity(256);
        let mut lines_buf = Vec::with_capacity(LINE_MICRO_BATCH);
        let mut batch_out = Vec::with_capacity(LINE_MICRO_BATCH);
        let mut collector = SegmentedCollector::<T>::new();
        scan_range(
            0,
            slab.len(),
            &mut scratch,
            &mut lines_buf,
            &mut batch_out,
            &mut collector,
        );
        let blocks = collector.into_blocks();
        return if blocks.is_empty() {
            Vec::new()
        } else {
            vec![blocks]
        };
    }

    let num_chunks = (slab.len() / TARGET_WORK_CHUNK_BYTES).max(effective_threads);
    let ranges = partition_delimited_ranges(slab, delim, num_chunks);
    let num_ranges = ranges.len();
    let workers = effective_threads.min(num_ranges).max(1);
    let next_chunk = AtomicUsize::new(0);
    let slots: Vec<Mutex<Vec<Vec<T>>>> = (0..num_ranges).map(|_| Mutex::new(Vec::new())).collect();

    std::thread::scope(|s| {
        for _ in 0..workers {
            let scan_ref = &scan_range;
            let ranges_ref = &ranges;
            let next_ref = &next_chunk;
            let slots_ref = &slots;
            s.spawn(move || {
                let mut scratch = MatcherScratch::with_capacity(256);
                let mut lines_buf = Vec::with_capacity(LINE_MICRO_BATCH);
                let mut batch_out = Vec::with_capacity(LINE_MICRO_BATCH);
                loop {
                    let cid = next_ref.fetch_add(1, Ordering::Relaxed);
                    if cid >= num_ranges {
                        break;
                    }
                    let (start, end) = ranges_ref[cid];
                    let mut collector = SegmentedCollector::<T>::new();
                    scan_ref(
                        start,
                        end,
                        &mut scratch,
                        &mut lines_buf,
                        &mut batch_out,
                        &mut collector,
                    );
                    let blocks = collector.into_blocks();
                    if !blocks.is_empty() {
                        *slots_ref[cid].lock().unwrap() = blocks;
                    }
                }
            });
        }
    });

    slots
        .into_iter()
        .map(|slot| slot.into_inner().unwrap())
        .filter(|blocks| !blocks.is_empty())
        .collect()
}

#[allow(clippy::too_many_arguments)]
#[inline]
fn score_span_slice(
    corpus: &dyn CorpusStore,
    spans: &[ItemSpan],
    plan: &QueryPlan,
    scheme: ScoreScheme,
    needs_pathname: bool,
    trim_begin: bool,
    needs_span: bool,
    evaluator: &dyn PlanEvaluator,
    out: &mut Vec<ScoredItem>,
) {
    let mut scratch = MatcherScratch::with_capacity(256);
    for &span in spans {
        let bytes = corpus.get_bytes(span);
        let line_ascii = is_all_ascii(bytes);
        if let Some(tm) =
            evaluator.eval_plan_hint(plan, bytes, scheme, line_ascii, needs_span, &mut scratch)
        {
            out.push(make_scored_item(
                bytes,
                line_ascii,
                tm,
                needs_pathname,
                trim_begin,
                span.index,
                span.slab_id,
                span.offset,
            ));
        }
    }
}

#[allow(clippy::too_many_arguments)]
pub(super) fn score_spans_parallel_chunks(
    corpus: &dyn CorpusStore,
    spans: &[ItemSpan],
    plan: &QueryPlan,
    scheme: ScoreScheme,
    needs_pathname: bool,
    trim_begin: bool,
    needs_span: bool,
    evaluator: &dyn PlanEvaluator,
    max_threads: usize,
) -> Vec<Vec<ScoredItem>> {
    if spans.is_empty() {
        return Vec::new();
    }

    let threads = if spans.len() <= 4096 || max_threads <= 1 {
        1
    } else {
        max_threads.min(spans.len().div_ceil(2048))
    };

    if threads == 1 {
        let mut out = Vec::with_capacity(spans.len().min(4096));
        score_span_slice(
            corpus,
            spans,
            plan,
            scheme,
            needs_pathname,
            trim_begin,
            needs_span,
            evaluator,
            &mut out,
        );
        return if out.is_empty() { Vec::new() } else { vec![out] };
    }

    let chunk_size = spans.len().div_ceil(threads);
    let parts: Vec<Vec<ScoredItem>> = std::thread::scope(|s| {
        let mut handles = Vec::with_capacity(threads);
        for chunk in spans.chunks(chunk_size) {
            handles.push(s.spawn(move || {
                let mut local = Vec::new();
                score_span_slice(
                    corpus,
                    chunk,
                    plan,
                    scheme,
                    needs_pathname,
                    trim_begin,
                    needs_span,
                    evaluator,
                    &mut local,
                );
                local
            }));
        }
        handles
            .into_iter()
            .map(|h| h.join().expect("span scorer worker panicked"))
            .collect()
    });

    parts.into_iter().filter(|v| !v.is_empty()).collect()
}

pub(super) fn score_spans_parallel(
    corpus: &dyn CorpusStore,
    spans: &[ItemSpan],
    plan: &QueryPlan,
    scheme: ScoreScheme,
    needs_pathname: bool,
    evaluator: &dyn PlanEvaluator,
    max_threads: usize,
) -> Vec<ScoredItem> {
    let chunks = score_spans_parallel_chunks(
        corpus,
        spans,
        plan,
        scheme,
        needs_pathname,
        false,
        true,
        evaluator,
        max_threads,
    );
    let total: usize = chunks.iter().map(|v| v.len()).sum();
    let mut merged = Vec::with_capacity(total);
    for c in chunks {
        merged.extend(c);
    }
    merged
}
