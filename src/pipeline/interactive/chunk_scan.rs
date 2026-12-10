//! Single-chunk scanning routines for `SearchCore` (raw NEON batching, lazy `ChunkProjection`
//! NEON/CSR matching, dual-capped cooperative cancellation, and split-part merging).

use std::ops::Range;
use std::sync::Arc;

use crate::domain::{QueryPlan, SearchConfig, TermMatch, TiebreakCriterion};
use crate::ingest::{ChunkProjection, ItemChunk, NthIndex};
use crate::matcher::simd::{is_all_ascii, trimmed_char_len_ascii_hint};
use crate::ports::{LineBatch, PlanEvaluator};
use crate::text::ansi::strip_ansi_into;
use crate::text::fields::{
    apply_with_nth_into, eval_plan_on_nth, eval_plan_on_precomputed_ranges, rune_offset,
};
use crate::text::pathname_base_start_runes;

use super::super::pool::{CancelEpoch, WorkerScratch, MICRO_BATCH_MAX_LINES, MICRO_BATCH_MAX_WORK};
use super::super::scan::{adjust_ends_for_tiebreak, needs_match_span};
use super::matches::{ChunkMatches, ChunkPayload, FullChunkMatch, SlimMatch};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum PayloadMode {
    Indices,
    Slim,
    Full,
}

#[derive(Clone, Copy)]
pub(super) struct ScanPolicy {
    pub(super) mode: PayloadMode,
    pub(super) needs_length: bool,
    pub(super) needs_pathname: bool,
    pub(super) trim_begin: bool,
    pub(super) needs_span: bool,
    pub(super) work_mul: usize,
}

impl ScanPolicy {
    pub(super) fn for_plan(
        plan: &QueryPlan,
        search_cfg: &SearchConfig,
        tiebreaks: &[TiebreakCriterion],
    ) -> Self {
        let needs_span = needs_match_span(tiebreaks);
        let mode = if !search_cfg.sort || plan.is_pure_negation() {
            PayloadMode::Indices
        } else if needs_span {
            PayloadMode::Full
        } else {
            PayloadMode::Slim
        };
        let needs_length = tiebreaks
            .iter()
            .any(|t| matches!(t, TiebreakCriterion::Length | TiebreakCriterion::End));
        let needs_pathname = tiebreaks.contains(&TiebreakCriterion::Pathname);
        let trim_begin = tiebreaks
            .iter()
            .any(|t| matches!(t, TiebreakCriterion::Begin | TiebreakCriterion::End));
        let pos_pat_len: usize = plan
            .clauses
            .iter()
            .flat_map(|c| c.terms.iter())
            .filter(|t| !t.inverse)
            .map(|t| t.raw_pattern.len())
            .sum();
        let work_mul = (pos_pat_len / 4).max(1);
        Self {
            mode,
            needs_length,
            needs_pathname,
            trim_begin,
            needs_span,
            work_mul,
        }
    }
}

pub(super) enum ScanTaskInput {
    Range(Range<usize>),
    Narrow(Arc<ChunkMatches>),
}

enum MatchBuilder {
    Indices(Vec<u16>),
    Slim {
        items: Vec<SlimMatch>,
        max_score: i32,
        min_score: i32,
        all_end_zero: bool,
    },
    Full {
        items: Vec<FullChunkMatch>,
        max_score: i32,
        min_score: i32,
        all_end_zero: bool,
    },
}

impl MatchBuilder {
    fn new(mode: PayloadMode) -> Self {
        match mode {
            PayloadMode::Indices => Self::Indices(Vec::new()),
            PayloadMode::Slim => Self::Slim {
                items: Vec::new(),
                max_score: i32::MIN,
                min_score: i32::MAX,
                all_end_zero: true,
            },
            PayloadMode::Full => Self::Full {
                items: Vec::new(),
                max_score: i32::MIN,
                min_score: i32::MAX,
                all_end_zero: true,
            },
        }
    }

    #[inline]
    #[allow(clippy::too_many_arguments)]
    fn push(
        &mut self,
        local_idx: u16,
        tm: TermMatch,
        sort_len: u32,
        pathname_base_start: u32,
        adj_min_end: u32,
        adj_end: u32,
    ) {
        match self {
            Self::Indices(v) => v.push(local_idx),
            Self::Slim {
                items,
                max_score,
                min_score,
                all_end_zero,
            } => {
                *max_score = (*max_score).max(tm.score);
                *min_score = (*min_score).min(tm.score);
                let has_pos = u8::from(tm.end > 0);
                *all_end_zero &= has_pos == 0;
                items.push(SlimMatch {
                    score: tm.score,
                    sort_len,
                    local_idx,
                    has_positive_span: has_pos,
                    _pad: 0,
                });
            }
            Self::Full {
                items,
                max_score,
                min_score,
                all_end_zero,
            } => {
                *max_score = (*max_score).max(tm.score);
                *min_score = (*min_score).min(tm.score);
                *all_end_zero &= adj_end == 0;
                items.push(FullChunkMatch {
                    score: tm.score,
                    match_begin: tm.begin,
                    match_min_end: adj_min_end,
                    match_end: adj_end,
                    sort_len,
                    pathname_base_start,
                    local_idx,
                    _pad: 0,
                });
            }
        }
    }

    fn finish(self) -> ChunkMatches {
        match self {
            Self::Indices(v) => {
                if v.is_empty() {
                    ChunkMatches::empty()
                } else {
                    ChunkMatches {
                        payload: ChunkPayload::Indices(v.into()),
                        max_score: 0,
                        min_score: 0,
                        all_match_end_zero: true,
                    }
                }
            }
            Self::Slim {
                items,
                max_score,
                min_score,
                all_end_zero,
            } => {
                if items.is_empty() {
                    ChunkMatches::empty()
                } else {
                    ChunkMatches {
                        payload: ChunkPayload::Slim(items.into()),
                        max_score,
                        min_score,
                        all_match_end_zero: all_end_zero,
                    }
                }
            }
            Self::Full {
                items,
                max_score,
                min_score,
                all_end_zero,
            } => {
                if items.is_empty() {
                    ChunkMatches::empty()
                } else {
                    ChunkMatches {
                        payload: ChunkPayload::Full(items.into()),
                        max_score,
                        min_score,
                        all_match_end_zero: all_end_zero,
                    }
                }
            }
        }
    }
}

/// Fills one dual-capped micro-batch (`lines <= 512 && acc_work <= 32_768`, always `>= 1` line)
/// into `scratch.lines_buf` and `scratch.local_idx_buf`, advancing `*pos`.
#[inline]
fn fill_micro_batch(
    pos: &mut usize,
    end: usize,
    indices: Option<&[u16]>,
    work_mul: usize,
    scratch: &mut WorkerScratch,
    describe: impl Fn(usize) -> (u32, u32, bool),
) {
    scratch.lines_buf.clear();
    scratch.local_idx_buf.clear();
    let mut acc_work = 0usize;

    while *pos < end {
        let local_idx = match indices {
            Some(idx_slice) => idx_slice[*pos],
            None => *pos as u16,
        };
        let (off, len, ascii) = describe(local_idx as usize);
        scratch.lines_buf.push((off, len, ascii));
        scratch.local_idx_buf.push(local_idx);
        *pos += 1;
        acc_work = acc_work.saturating_add((len as usize).saturating_mul(work_mul));
        if scratch.lines_buf.len() >= MICRO_BATCH_MAX_LINES || acc_work >= MICRO_BATCH_MAX_WORK {
            break;
        }
    }
}

/// Evaluates one chunk item directly without scanning the whole chunk (used by `DeselectAll`).
#[allow(clippy::too_many_arguments)]
pub(super) fn eval_single_chunk_item(
    chunk: &ItemChunk,
    local_idx: usize,
    plan: &QueryPlan,
    search_cfg: &SearchConfig,
    tiebreaks: &[TiebreakCriterion],
    has_transforms: bool,
    evaluator: &dyn PlanEvaluator,
    scratch: &mut WorkerScratch,
) -> bool {
    if !has_transforms {
        return evaluator
            .eval_plan_hint(
                plan,
                chunk.get(local_idx),
                search_cfg.scheme,
                chunk.is_ascii(local_idx),
                false,
                &mut scratch.matcher,
            )
            .is_some();
    }
    if let Some(proj) = chunk.get_or_init_projection(search_cfg, tiebreaks) {
        let view_line = proj.view_line(chunk, local_idx);
        let view_ascii = proj.view_is_ascii(chunk, local_idx);
        return match &proj.nth {
            None => evaluator
                .eval_plan_hint(
                    plan,
                    view_line,
                    search_cfg.scheme,
                    view_ascii,
                    false,
                    &mut scratch.matcher,
                )
                .is_some(),
            Some(NthIndex::Single { ranges }) => {
                let (lo, hi) = ranges[local_idx];
                evaluator
                    .eval_plan_hint(
                        plan,
                        &view_line[lo as usize..hi as usize],
                        search_cfg.scheme,
                        view_ascii,
                        false,
                        &mut scratch.matcher,
                    )
                    .is_some()
            }
            Some(nth @ NthIndex::Multi { .. }) => eval_plan_on_precomputed_ranges(
                plan,
                view_line,
                nth.multi_ranges(local_idx),
                search_cfg.scheme,
                evaluator,
                &mut scratch.matcher,
                &mut scratch.ranges,
            )
            .is_some(),
        };
    }

    let raw = chunk.get(local_idx);
    let clean = if search_cfg.ansi {
        strip_ansi_into(raw, &mut scratch.ansi_scratch)
    } else {
        raw
    };
    let view = if !search_cfg.field_transform.with_nth.is_empty() {
        apply_with_nth_into(
            clean,
            &search_cfg.field_transform,
            &mut scratch.tokens,
            &mut scratch.display_scratch,
        )
    } else {
        clean
    };
    eval_plan_on_nth(
        plan,
        view,
        &search_cfg.field_transform,
        search_cfg.scheme,
        evaluator,
        &mut scratch.matcher,
        &mut scratch.tokens,
        &mut scratch.ranges,
    )
    .is_some()
}

/// Evaluates one chunk task (`Range` or `Narrow`), returning `None` iff `cancel` trips.
#[allow(clippy::too_many_arguments)]
pub(super) fn scan_chunk_task(
    chunk: &ItemChunk,
    input: &ScanTaskInput,
    plan: &QueryPlan,
    policy: ScanPolicy,
    search_cfg: &SearchConfig,
    tiebreaks: &[TiebreakCriterion],
    evaluator: &dyn PlanEvaluator,
    cancel: &CancelEpoch,
    expected_epoch: u64,
    scratch: &mut WorkerScratch,
) -> Option<ChunkMatches> {
    let mut narrow_buf: Vec<u16> = Vec::new();
    let indices: Option<&[u16]> = match input {
        ScanTaskInput::Range(_) => None,
        ScanTaskInput::Narrow(sup) => {
            sup.payload.push_local_indices(&mut narrow_buf);
            Some(&narrow_buf)
        }
    };
    let range = match input {
        ScanTaskInput::Range(r) => r.clone(),
        ScanTaskInput::Narrow(_) => 0..narrow_buf.len(),
    };

    if !search_cfg.has_line_transforms() {
        return scan_chunk_raw(
            chunk,
            range,
            indices,
            plan,
            policy,
            search_cfg,
            evaluator,
            cancel,
            expected_epoch,
            scratch,
        );
    }

    if let Some(proj) = chunk.get_or_init_projection(search_cfg, tiebreaks) {
        return scan_chunk_projected(
            chunk,
            proj,
            range,
            indices,
            plan,
            policy,
            search_cfg,
            evaluator,
            cancel,
            expected_epoch,
            scratch,
        );
    }

    scan_chunk_scalar_fallback(
        chunk,
        range,
        indices,
        plan,
        policy,
        search_cfg,
        evaluator,
        cancel,
        expected_epoch,
        scratch,
    )
}

#[allow(clippy::too_many_arguments)]
fn scan_chunk_raw(
    chunk: &ItemChunk,
    range: Range<usize>,
    indices: Option<&[u16]>,
    plan: &QueryPlan,
    policy: ScanPolicy,
    search_cfg: &SearchConfig,
    evaluator: &dyn PlanEvaluator,
    cancel: &CancelEpoch,
    expected_epoch: u64,
    scratch: &mut WorkerScratch,
) -> Option<ChunkMatches> {
    let slab = chunk.raw_bytes();
    let mut builder = MatchBuilder::new(policy.mode);
    let mut pos = range.start;

    while pos < range.end {
        if cancel.is_cancelled(expected_epoch) {
            return None;
        }
        fill_micro_batch(
            &mut pos,
            range.end,
            indices,
            policy.work_mul,
            scratch,
            |idx| {
                let (off, len) = chunk.record_range(idx);
                (off, len, chunk.is_ascii(idx))
            },
        );

        evaluator.eval_lines_batch(
            plan,
            LineBatch {
                slab,
                lines: &scratch.lines_buf,
            },
            search_cfg.scheme,
            policy.needs_span,
            &mut scratch.matcher,
            &mut scratch.batch_out,
        );

        for &(b_idx, tm) in &scratch.batch_out {
            let local_idx = scratch.local_idx_buf[b_idx];
            let (off, len, ascii) = scratch.lines_buf[b_idx];
            let line = &slab[off as usize..off as usize + len as usize];
            let sort_len = if policy.needs_length && policy.mode != PayloadMode::Indices {
                trimmed_char_len_ascii_hint(line, ascii)
            } else {
                0
            };
            let pathname_base = if policy.needs_pathname && policy.mode == PayloadMode::Full {
                pathname_base_start_runes(line, ascii)
            } else {
                0
            };
            let (adj_min_end, adj_end) = if policy.mode == PayloadMode::Full {
                adjust_ends_for_tiebreak(line, ascii, tm.min_end, tm.end, policy.trim_begin)
            } else {
                (tm.min_end, tm.end)
            };
            builder.push(local_idx, tm, sort_len, pathname_base, adj_min_end, adj_end);
        }
    }

    Some(builder.finish())
}

#[allow(clippy::too_many_arguments)]
fn scan_chunk_projected(
    chunk: &ItemChunk,
    proj: &ChunkProjection,
    range: Range<usize>,
    indices: Option<&[u16]>,
    plan: &QueryPlan,
    policy: ScanPolicy,
    search_cfg: &SearchConfig,
    evaluator: &dyn PlanEvaluator,
    cancel: &CancelEpoch,
    expected_epoch: u64,
    scratch: &mut WorkerScratch,
) -> Option<ChunkMatches> {
    let mut builder = MatchBuilder::new(policy.mode);
    let mut pos = range.start;

    if let Some(nth @ NthIndex::Multi { .. }) = &proj.nth {
        while pos < range.end {
            if cancel.is_cancelled(expected_epoch) {
                return None;
            }
            let mut batch_lines = 0usize;
            let mut acc_work = 0usize;
            while pos < range.end {
                let local_idx = match indices {
                    Some(idx_slice) => idx_slice[pos],
                    None => pos as u16,
                };
                let idx = local_idx as usize;
                let view_line = proj.view_line(chunk, idx);
                if let Some(tm) = eval_plan_on_precomputed_ranges(
                    plan,
                    view_line,
                    nth.multi_ranges(idx),
                    search_cfg.scheme,
                    evaluator,
                    &mut scratch.matcher,
                    &mut scratch.ranges,
                ) {
                    push_projected_match(&mut builder, proj, idx, local_idx, tm, policy);
                }
                pos += 1;
                batch_lines += 1;
                acc_work = acc_work.saturating_add(view_line.len().saturating_mul(policy.work_mul));
                if batch_lines >= MICRO_BATCH_MAX_LINES || acc_work >= MICRO_BATCH_MAX_WORK {
                    break;
                }
            }
        }
        return Some(builder.finish());
    }

    let slab = proj.view_bytes(chunk);
    let single_nth = match &proj.nth {
        Some(NthIndex::Single { ranges }) => Some(ranges.as_ref()),
        _ => None,
    };

    while pos < range.end {
        if cancel.is_cancelled(expected_epoch) {
            return None;
        }
        fill_micro_batch(
            &mut pos,
            range.end,
            indices,
            policy.work_mul,
            scratch,
            |idx| {
                let (v_off, v_len) = proj.view_record_range(chunk, idx);
                let view_ascii = proj.view_is_ascii(chunk, idx);
                match single_nth {
                    Some(ranges) => {
                        let (rel_lo, rel_hi) = ranges[idx];
                        (v_off + rel_lo, rel_hi - rel_lo, view_ascii)
                    }
                    None => (v_off, v_len, view_ascii),
                }
            },
        );

        evaluator.eval_lines_batch(
            plan,
            LineBatch {
                slab,
                lines: &scratch.lines_buf,
            },
            search_cfg.scheme,
            policy.needs_span,
            &mut scratch.matcher,
            &mut scratch.batch_out,
        );

        for &(b_idx, mut tm) in &scratch.batch_out {
            let local_idx = scratch.local_idx_buf[b_idx];
            let idx = local_idx as usize;
            if let Some(ranges) = single_nth {
                let rel_lo = ranges[idx].0;
                if policy.needs_span && rel_lo != 0 && tm.begin < tm.end {
                    let r_off = if proj.view_is_ascii(chunk, idx) {
                        rel_lo
                    } else {
                        rune_offset(proj.view_line(chunk, idx), rel_lo as usize) as u32
                    };
                    tm.begin = tm.begin.saturating_add(r_off);
                    tm.end = tm.end.saturating_add(r_off);
                    tm.min_end = tm.min_end.saturating_add(r_off);
                }
            }
            push_projected_match(&mut builder, proj, idx, local_idx, tm, policy);
        }
    }

    Some(builder.finish())
}

#[inline]
fn push_projected_match(
    builder: &mut MatchBuilder,
    proj: &ChunkProjection,
    idx: usize,
    local_idx: u16,
    tm: TermMatch,
    policy: ScanPolicy,
) {
    let sort_len = if policy.needs_length && policy.mode != PayloadMode::Indices {
        proj.sort_len_at(idx)
    } else {
        0
    };
    let pathname_base = if policy.needs_pathname && policy.mode == PayloadMode::Full {
        proj.pathname_base_start_at(idx)
    } else {
        0
    };
    let (adj_min_end, adj_end) = if policy.mode == PayloadMode::Full && policy.trim_begin {
        let lead = proj.leading_ws_at(idx);
        (tm.min_end.saturating_sub(lead), tm.end.saturating_sub(lead))
    } else {
        (tm.min_end, tm.end)
    };
    builder.push(local_idx, tm, sort_len, pathname_base, adj_min_end, adj_end);
}

#[allow(clippy::too_many_arguments)]
fn scan_chunk_scalar_fallback(
    chunk: &ItemChunk,
    range: Range<usize>,
    indices: Option<&[u16]>,
    plan: &QueryPlan,
    policy: ScanPolicy,
    search_cfg: &SearchConfig,
    evaluator: &dyn PlanEvaluator,
    cancel: &CancelEpoch,
    expected_epoch: u64,
    scratch: &mut WorkerScratch,
) -> Option<ChunkMatches> {
    let mut builder = MatchBuilder::new(policy.mode);
    let mut pos = range.start;
    while pos < range.end {
        if cancel.is_cancelled(expected_epoch) {
            return None;
        }
        let mut batch_lines = 0usize;
        let mut acc_work = 0usize;
        while pos < range.end {
            let local_idx = match indices {
                Some(idx_slice) => idx_slice[pos],
                None => pos as u16,
            };
            let raw = chunk.get(local_idx as usize);
            let clean = if search_cfg.ansi {
                strip_ansi_into(raw, &mut scratch.ansi_scratch)
            } else {
                raw
            };
            let view = if !search_cfg.field_transform.with_nth.is_empty() {
                apply_with_nth_into(
                    clean,
                    &search_cfg.field_transform,
                    &mut scratch.tokens,
                    &mut scratch.display_scratch,
                )
            } else {
                clean
            };
            if let Some(tm) = eval_plan_on_nth(
                plan,
                view,
                &search_cfg.field_transform,
                search_cfg.scheme,
                evaluator,
                &mut scratch.matcher,
                &mut scratch.tokens,
                &mut scratch.ranges,
            ) {
                let view_ascii = is_all_ascii(view);
                let sort_len = if policy.needs_length && policy.mode != PayloadMode::Indices {
                    trimmed_char_len_ascii_hint(view, view_ascii)
                } else {
                    0
                };
                let pathname_base = if policy.needs_pathname && policy.mode == PayloadMode::Full {
                    pathname_base_start_runes(view, view_ascii)
                } else {
                    0
                };
                let (adj_min_end, adj_end) = if policy.mode == PayloadMode::Full {
                    adjust_ends_for_tiebreak(
                        view,
                        view_ascii,
                        tm.min_end,
                        tm.end,
                        policy.trim_begin,
                    )
                } else {
                    (tm.min_end, tm.end)
                };
                builder.push(local_idx, tm, sort_len, pathname_base, adj_min_end, adj_end);
            }
            pos += 1;
            batch_lines += 1;
            acc_work = acc_work.saturating_add(raw.len().saturating_mul(policy.work_mul));
            if batch_lines >= MICRO_BATCH_MAX_LINES || acc_work >= MICRO_BATCH_MAX_WORK {
                break;
            }
        }
    }
    Some(builder.finish())
}

fn merge_scored_parts<T: Copy>(
    parts: Vec<ChunkMatches>,
    total: usize,
    extract: impl Fn(&ChunkPayload) -> Option<&[T]>,
    wrap: impl FnOnce(Arc<[T]>) -> ChunkPayload,
) -> ChunkMatches {
    let mut out = Vec::with_capacity(total);
    let mut max_score = i32::MIN;
    let mut min_score = i32::MAX;
    let mut all_end_zero = true;
    for part in parts {
        if part.is_empty() {
            continue;
        }
        max_score = max_score.max(part.max_score);
        min_score = min_score.min(part.min_score);
        all_end_zero &= part.all_match_end_zero;
        if let Some(slice) = extract(&part.payload) {
            out.extend_from_slice(slice);
        }
    }
    ChunkMatches {
        payload: wrap(out.into()),
        max_score,
        min_score,
        all_match_end_zero: all_end_zero,
    }
}

/// Concatenates completed intra-chunk sub-tasks in ascending `part_idx` order.
pub(super) fn merge_chunk_parts(parts: Vec<ChunkMatches>, mode: PayloadMode) -> ChunkMatches {
    let total: usize = parts.iter().map(ChunkMatches::len).sum();
    if total == 0 {
        return ChunkMatches::empty();
    }
    match mode {
        PayloadMode::Indices => {
            let mut out = Vec::with_capacity(total);
            for part in parts {
                if let ChunkPayload::Indices(v) = part.payload {
                    out.extend_from_slice(&v);
                }
            }
            ChunkMatches {
                payload: ChunkPayload::Indices(out.into()),
                max_score: 0,
                min_score: 0,
                all_match_end_zero: true,
            }
        }
        PayloadMode::Slim => merge_scored_parts(
            parts,
            total,
            |p| match p {
                ChunkPayload::Slim(v) => Some(v),
                _ => None,
            },
            ChunkPayload::Slim,
        ),
        PayloadMode::Full => merge_scored_parts(
            parts,
            total,
            |p| match p {
                ChunkPayload::Full(v) => Some(v),
                _ => None,
            },
            ChunkPayload::Full,
        ),
    }
}
