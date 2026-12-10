//! Parallel slab and span scanning helpers for both the identity fast path
//! and `--ansi` / `--nth` / `--with-nth` transformed evaluation.

use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Mutex;

use crate::domain::{
    ItemSpan, QueryPlan, ScoreScheme, ScoredItem, SearchConfig, TermMatch, TiebreakCriterion,
};
use crate::ingest::partition_delimited_ranges;
use crate::matcher::query::{byte_rarity_weight, is_ultra_rare_byte};
use crate::matcher::simd::{
    find_byte, find_byte_or_non_ascii, find_delim_and_ascii_16, is_all_ascii, rfind_byte,
    trimmed_char_len_ascii_hint,
};
use crate::ports::{CorpusStore, LineBatch, MatcherScratch, PlanEvaluator};
use crate::text::ansi::strip_ansi_into;
use crate::text::ansi_fields::apply_with_nth_ansi_into;
use crate::text::fields::{apply_with_nth_into, eval_plan_on_nth, TokenSpan};
use crate::text::{is_fzf_ascii_whitespace, pathname_base_start_runes};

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
        let total: usize = self.blocks.iter().map(Vec::len).sum::<usize>() + self.cur.len();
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

#[derive(Clone, Copy)]
pub(super) struct EvalCtx<'a> {
    pub plan: &'a QueryPlan,
    pub scheme: ScoreScheme,
    pub needs_pathname: bool,
    pub trim_begin: bool,
    pub needs_span: bool,
    pub evaluator: &'a dyn PlanEvaluator,
}

#[derive(Clone, Copy)]
pub(super) struct SlabScanSpec<'a> {
    pub delim: u8,
    pub rare_anchor: Option<RareJumpAnchor>,
    pub plan: &'a QueryPlan,
    pub scheme: ScoreScheme,
    pub needs_span: bool,
    pub evaluator: &'a dyn PlanEvaluator,
}

#[derive(Clone, Copy)]
pub(super) struct ItemLoc {
    pub item_index: u32,
    pub slab_id: u32,
    pub offset: u32,
}

pub(super) struct FastScanScratch {
    scratch: MatcherScratch,
    lines_buf: Vec<(u32, u32, bool)>,
    batch_out: Vec<(usize, TermMatch)>,
}

impl FastScanScratch {
    pub(super) fn new() -> Self {
        Self {
            scratch: MatcherScratch::with_capacity(256),
            lines_buf: Vec::with_capacity(LINE_MICRO_BATCH),
            batch_out: Vec::with_capacity(LINE_MICRO_BATCH),
        }
    }
}

struct TransformScratch {
    scratch: MatcherScratch,
    ansi_scratch: Vec<u8>,
    display_scratch: Vec<u8>,
    tokens: Vec<TokenSpan>,
    ranges: Vec<(usize, usize)>,
}

impl TransformScratch {
    fn new() -> Self {
        Self {
            scratch: MatcherScratch::with_capacity(256),
            ansi_scratch: Vec::with_capacity(256),
            display_scratch: Vec::with_capacity(256),
            tokens: Vec::with_capacity(32),
            ranges: Vec::with_capacity(16),
        }
    }
}

/// Picks an ultra-rare required byte from a single-term positive ASCII clause so
/// scanning can jump across non-matching regions without splitting every line.
pub(super) fn pick_rare_jump_anchor(plan: &QueryPlan, delim: u8) -> Option<RareJumpAnchor> {
    let mut best: Option<(u8, RareJumpAnchor)> = None;

    for clause in &plan.clauses {
        if clause.terms.len() != 1 {
            continue;
        }
        let t = &clause.terms[0];
        if t.inverse || !t.is_ascii || t.raw_pattern.len() < 2 {
            continue;
        }
        // Under case-insensitive matching (including `--literal`), Unicode characters such as
        // U+212A (Kelvin sign) fold to ASCII letters, so non-ASCII lines must not be skipped.
        let check_non_ascii = !plan.literal || !t.case_sensitive;
        let pat = if t.case_sensitive {
            &t.raw_pattern
        } else {
            &t.lower_pattern
        };
        for &b in pat {
            if b == delim || is_fzf_ascii_whitespace(b) {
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

/// Counts leading trimmed whitespace runes consistently with `str::trim()` and
/// `is_fzf_ascii_whitespace` (including `0x0B` vertical tab and Unicode whitespace).
#[inline]
fn leading_ws_runes(line: &[u8], is_ascii: bool) -> u32 {
    if line.is_empty() {
        return 0;
    }
    if is_ascii {
        if line[0] > b' ' {
            return 0;
        }
        let mut lead = 0usize;
        while lead < line.len() && is_fzf_ascii_whitespace(line[lead]) {
            lead += 1;
        }
        return lead.min(u32::MAX as usize) as u32;
    }
    if line[0] < 0x80 && !is_fzf_ascii_whitespace(line[0]) {
        return 0;
    }
    let prefix = match std::str::from_utf8(line) {
        Ok(s) => s,
        Err(err) => {
            // Invalid UTF-8 decodes to U+FFFD (non-whitespace), so leading whitespace ends at `valid_up_to`.
            let valid = err.valid_up_to();
            std::str::from_utf8(&line[..valid]).unwrap_or("")
        }
    };
    let count = prefix.chars().take_while(|c| c.is_whitespace()).count();
    count.min(u32::MAX as usize) as u32
}

/// Subtracts leading trimmed whitespace runes from `min_end` and `end` when `Begin` or `End`
/// tiebreak is active, matching `fzf`'s `whitePrefixLen` adjustment while keeping `match_begin`
/// and `pathname_base_start` in untrimmed rune coordinates for `--tiebreak=pathname`.
#[inline]
pub(super) fn adjust_ends_for_tiebreak(
    line: &[u8],
    is_ascii: bool,
    min_end: u32,
    end: u32,
    trim_ws: bool,
) -> (u32, u32) {
    if !trim_ws {
        return (min_end, end);
    }
    let lead = leading_ws_runes(line, is_ascii);
    if lead == 0 {
        return (min_end, end);
    }
    (min_end.saturating_sub(lead), end.saturating_sub(lead))
}

#[inline]
pub(super) fn needs_match_span(tiebreaks: &[TiebreakCriterion]) -> bool {
    tiebreaks.iter().any(|t| {
        matches!(
            t,
            TiebreakCriterion::Begin | TiebreakCriterion::End | TiebreakCriterion::Pathname
        )
    })
}

#[inline]
pub(super) fn make_scored_item(
    line: &[u8],
    is_ascii: bool,
    tm: TermMatch,
    needs_pathname: bool,
    trim_begin: bool,
    loc: ItemLoc,
) -> ScoredItem {
    let pathname_base_start = if needs_pathname {
        pathname_base_start_runes(line, is_ascii)
    } else {
        0
    };
    let (adj_min_end, adj_end) =
        adjust_ends_for_tiebreak(line, is_ascii, tm.min_end, tm.end, trim_begin);
    ScoredItem {
        score: tm.score,
        match_begin: tm.begin,
        match_min_end: adj_min_end,
        match_end: adj_end,
        item_len: line.len() as u32,
        sort_len: trimmed_char_len_ascii_hint(line, is_ascii),
        pathname_base_start,
        item_index: loc.item_index,
        slab_id: loc.slab_id,
        offset: loc.offset,
    }
}

/// Scans `[start..end)` of `slab`, emitting each matched line to `push_item`.
/// Uses rare-byte jumping when a sound anchor exists, otherwise fuses delimiter
/// and ASCII scanning with batched evaluation.
#[inline]
pub(super) fn scan_slab_range<T, FPush>(
    slab: &[u8],
    start: usize,
    end: usize,
    spec: &SlabScanSpec<'_>,
    bufs: &mut FastScanScratch,
    collector: &mut SegmentedCollector<T>,
    mut push_item: FPush,
) where
    FPush: FnMut(u32, &[u8], bool, TermMatch, &mut SegmentedCollector<T>),
{
    if let Some(anchor) = spec.rare_anchor {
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
            let line_start = match rfind_byte(&slab[pos..hit], spec.delim) {
                Some(r) => pos + r + 1,
                None => pos,
            };
            let line_end = match find_byte(&slab[hit..end], spec.delim) {
                Some(r) => hit + r,
                None => end,
            };
            let line = &slab[line_start..line_end];
            let line_ascii = is_all_ascii(line);
            if let Some(tm) = spec.evaluator.eval_plan_hint(
                spec.plan,
                line,
                spec.scheme,
                line_ascii,
                spec.needs_span,
                &mut bufs.scratch,
            ) {
                push_item(line_start as u32, line, line_ascii, tm, collector);
            }
            pos = if line_end < end { line_end + 1 } else { end };
        }
        return;
    }

    let mut pos = start;
    while pos < end {
        bufs.lines_buf.clear();
        while pos < end && bufs.lines_buf.len() < LINE_MICRO_BATCH {
            let (rel_opt, is_ascii) = find_delim_and_ascii_16(&slab[pos..end], spec.delim);
            let line_end = match rel_opt {
                Some(rel) => pos + rel,
                None => end,
            };
            bufs.lines_buf
                .push((pos as u32, (line_end - pos) as u32, is_ascii));
            pos = if line_end < end { line_end + 1 } else { end };
        }
        bufs.batch_out.clear();
        spec.evaluator.eval_lines_batch(
            spec.plan,
            LineBatch {
                slab,
                lines: &bufs.lines_buf,
            },
            spec.scheme,
            spec.needs_span,
            &mut bufs.scratch,
            &mut bufs.batch_out,
        );
        for &(lidx, tm) in &bufs.batch_out {
            let (off, len, is_ascii) = bufs.lines_buf[lidx];
            let st = off as usize;
            let line = &slab[st..st + len as usize];
            push_item(off, line, is_ascii, tm, collector);
        }
    }
}

/// Runs `scan_chunk` inline on small slabs or via work-stealing across ~1 MiB
/// delimiter-aligned ranges, preserving input chunk order in the output.
fn run_work_stealing_ranges<T, S, FWorker, FChunk>(
    slab: &[u8],
    delim: u8,
    threads: usize,
    init_worker: FWorker,
    scan_chunk: FChunk,
) -> Vec<Vec<Vec<T>>>
where
    T: Send,
    FWorker: Fn() -> S + Sync,
    FChunk: Fn(usize, usize, &mut S) -> Vec<Vec<T>> + Sync,
{
    let effective_threads = if slab.len() < 32 * 1024 || threads <= 1 {
        1
    } else {
        threads
    };

    if effective_threads == 1 {
        let mut worker = init_worker();
        let blocks = scan_chunk(0, slab.len(), &mut worker);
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
            let init_ref = &init_worker;
            let scan_ref = &scan_chunk;
            let ranges_ref = &ranges;
            let next_ref = &next_chunk;
            let slots_ref = &slots;
            s.spawn(move || {
                let mut worker = init_ref();
                loop {
                    let cid = next_ref.fetch_add(1, Ordering::Relaxed);
                    if cid >= num_ranges {
                        break;
                    }
                    let (start, end) = ranges_ref[cid];
                    let blocks = scan_ref(start, end, &mut worker);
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

/// Dispatches `scan_range` across `slab` using dynamic work-stealing, returning
/// non-empty chunk block lists in input chunk order.
pub(super) fn scan_slab_parallel<T, FScan>(
    slab: &[u8],
    delim: u8,
    threads: usize,
    scan_range: FScan,
) -> Vec<Vec<Vec<T>>>
where
    T: Send,
    FScan: Fn(usize, usize, &mut FastScanScratch, &mut SegmentedCollector<T>) + Sync,
{
    run_work_stealing_ranges(
        slab,
        delim,
        threads,
        FastScanScratch::new,
        |start, end, state| {
            let mut collector = SegmentedCollector::<T>::new();
            scan_range(start, end, state, &mut collector);
            collector.into_blocks()
        },
    )
}

#[inline]
fn score_span_slice(
    corpus: &dyn CorpusStore,
    spans: &[ItemSpan],
    ctx: &EvalCtx<'_>,
    out: &mut Vec<ScoredItem>,
) {
    let mut scratch = MatcherScratch::with_capacity(256);
    for &span in spans {
        let bytes = corpus.get_bytes(span);
        let line_ascii = is_all_ascii(bytes);
        if let Some(tm) = ctx.evaluator.eval_plan_hint(
            ctx.plan,
            bytes,
            ctx.scheme,
            line_ascii,
            ctx.needs_span,
            &mut scratch,
        ) {
            out.push(make_scored_item(
                bytes,
                line_ascii,
                tm,
                ctx.needs_pathname,
                ctx.trim_begin,
                ItemLoc {
                    item_index: span.index,
                    slab_id: span.slab_id,
                    offset: span.offset,
                },
            ));
        }
    }
}

fn score_spans_parallel_with<FSlice>(
    spans: &[ItemSpan],
    max_threads: usize,
    score_slice: FSlice,
) -> Vec<Vec<ScoredItem>>
where
    FSlice: Fn(&[ItemSpan], &mut Vec<ScoredItem>) + Sync,
{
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
        score_slice(spans, &mut out);
        return if out.is_empty() {
            Vec::new()
        } else {
            vec![out]
        };
    }

    let chunk_size = spans.len().div_ceil(threads);
    let parts: Vec<Vec<ScoredItem>> = std::thread::scope(|s| {
        let score_ref = &score_slice;
        let mut handles = Vec::with_capacity(threads);
        for chunk in spans.chunks(chunk_size) {
            handles.push(s.spawn(move || {
                let mut local = Vec::new();
                score_ref(chunk, &mut local);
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

fn flatten_chunks(chunks: Vec<Vec<ScoredItem>>) -> Vec<ScoredItem> {
    let total: usize = chunks.iter().map(Vec::len).sum();
    let mut merged = Vec::with_capacity(total);
    for chunk in chunks {
        merged.extend(chunk);
    }
    merged
}

pub(super) fn score_spans_parallel_chunks(
    corpus: &dyn CorpusStore,
    spans: &[ItemSpan],
    ctx: &EvalCtx<'_>,
    max_threads: usize,
) -> Vec<Vec<ScoredItem>> {
    score_spans_parallel_with(spans, max_threads, |slice, out| {
        score_span_slice(corpus, slice, ctx, out);
    })
}

pub(super) fn score_spans_parallel(
    corpus: &dyn CorpusStore,
    spans: &[ItemSpan],
    ctx: &EvalCtx<'_>,
    max_threads: usize,
) -> Vec<ScoredItem> {
    flatten_chunks(score_spans_parallel_chunks(corpus, spans, ctx, max_threads))
}

/// Evaluates a raw line under `--ansi`, `--nth`, or `--with-nth` transforms,
/// reusing caller-owned scratch buffers.
#[inline]
fn eval_line_transformed(
    raw: &[u8],
    ctx: &EvalCtx<'_>,
    config: &SearchConfig,
    scratch: &mut TransformScratch,
    loc: ItemLoc,
) -> Option<ScoredItem> {
    let view: &[u8] = if config.ansi && !config.field_transform.with_nth.is_empty() {
        apply_with_nth_ansi_into(
            raw,
            &config.field_transform.delimiter,
            &config.field_transform.with_nth,
            &mut scratch.ansi_scratch,
            &mut scratch.display_scratch,
        );
        scratch.display_scratch.as_slice()
    } else {
        let clean = if config.ansi {
            strip_ansi_into(raw, &mut scratch.ansi_scratch)
        } else {
            raw
        };
        if !config.field_transform.with_nth.is_empty() {
            apply_with_nth_into(
                clean,
                &config.field_transform,
                &mut scratch.tokens,
                &mut scratch.display_scratch,
            )
        } else {
            clean
        }
    };
    let tm = eval_plan_on_nth(
        ctx.plan,
        view,
        &config.field_transform,
        ctx.scheme,
        ctx.evaluator,
        &mut scratch.scratch,
        &mut scratch.tokens,
        &mut scratch.ranges,
    )?;

    // `--tiebreak=length`, `pathname`, `begin`, and `end` are computed in rune units of
    // the displayed (`--with-nth`, ANSI-stripped) view, matching `fzf`.
    let view_ascii = is_all_ascii(view);
    let sort_len = trimmed_char_len_ascii_hint(view, view_ascii);
    let pathname_base_start = if ctx.needs_pathname {
        pathname_base_start_runes(view, view_ascii)
    } else {
        0
    };
    let (adj_min_end, adj_end) =
        adjust_ends_for_tiebreak(view, view_ascii, tm.min_end, tm.end, ctx.trim_begin);
    Some(ScoredItem {
        score: tm.score,
        match_begin: tm.begin,
        match_min_end: adj_min_end,
        match_end: adj_end,
        item_len: raw.len() as u32,
        sort_len,
        pathname_base_start,
        item_index: loc.item_index,
        slab_id: loc.slab_id,
        offset: loc.offset,
    })
}

/// Work-stealing parallel scan for slabs when `--ansi`, `--nth`, or `--with-nth`
/// transforms are enabled.
pub(super) fn scan_slab_parallel_transformed(
    slab: &[u8],
    base_offset: u32,
    slab_id: u32,
    ctx: &EvalCtx<'_>,
    config: &SearchConfig,
    threads: usize,
) -> Vec<Vec<Vec<ScoredItem>>> {
    let delim = config.delimiter;
    run_work_stealing_ranges(
        slab,
        delim,
        threads,
        TransformScratch::new,
        |start, end, scratch| {
            let mut collector = SegmentedCollector::<ScoredItem>::new();
            let mut local_rank: u32 = 0;
            let mut pos = start;
            while pos < end {
                let line_end = match find_byte(&slab[pos..end], delim) {
                    Some(rel) => pos + rel,
                    None => end,
                };
                let raw = &slab[pos..line_end];
                let loc = ItemLoc {
                    item_index: local_rank,
                    slab_id,
                    offset: base_offset.saturating_add(pos as u32),
                };
                if let Some(item) = eval_line_transformed(raw, ctx, config, scratch, loc) {
                    collector.push(item);
                    local_rank = local_rank.saturating_add(1);
                }
                pos = if line_end < end { line_end + 1 } else { end };
            }
            collector.into_blocks()
        },
    )
}

fn score_span_slice_transformed(
    corpus: &dyn CorpusStore,
    spans: &[ItemSpan],
    ctx: &EvalCtx<'_>,
    config: &SearchConfig,
    out: &mut Vec<ScoredItem>,
) {
    let mut scratch = TransformScratch::new();
    for &span in spans {
        let raw = corpus.get_bytes(span);
        let loc = ItemLoc {
            item_index: span.index,
            slab_id: span.slab_id,
            offset: span.offset,
        };
        if let Some(item) = eval_line_transformed(raw, ctx, config, &mut scratch, loc) {
            out.push(item);
        }
    }
}

pub(super) fn score_spans_parallel_chunks_transformed(
    corpus: &dyn CorpusStore,
    spans: &[ItemSpan],
    ctx: &EvalCtx<'_>,
    config: &SearchConfig,
    max_threads: usize,
) -> Vec<Vec<ScoredItem>> {
    score_spans_parallel_with(spans, max_threads, |slice, out| {
        score_span_slice_transformed(corpus, slice, ctx, config, out);
    })
}

pub(super) fn score_spans_parallel_transformed(
    corpus: &dyn CorpusStore,
    spans: &[ItemSpan],
    ctx: &EvalCtx<'_>,
    config: &SearchConfig,
    max_threads: usize,
) -> Vec<ScoredItem> {
    flatten_chunks(score_spans_parallel_chunks_transformed(
        corpus,
        spans,
        ctx,
        config,
        max_threads,
    ))
}
