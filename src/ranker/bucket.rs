//! Parallel O(N) counting-bucket and radix ranker for full `--filter` result sets.
//!
//! Implements both `BucketRanker::rank_all` (in-place ranking of `&mut [ScoredItem]`) and
//! `BucketRanker::rank_chunks` (fused chunk-to-bucket parallel scatter), preserving exact `fzf`
//! ordering:
//! - Score span `(max_score as i64) - (min_score as i64) <= MAX_BUCKET_SPAN (65_536)` is checked
//!   before allocating any score histogram so wide score ranges fall back to comparison sort.
//! - Multi-key radix and quantized-ratio fast paths require `min_score > 0`, ensuring `score == 0`
//!   items (pure negation `!bar` and mixed OR `foo | !bar`) preserve input order.
//! - `span == 0` skips score bucketing: zero-sort when `score == 0`, `match_end == 0`, and
//!   indices are already ordered, or direct parallel radix/quantized scatter when `min_score > 0`.

use crate::domain::{ScoredItem, TiebreakCriterion};
use crate::ports::ResultRanker;
use crate::ranker::meta::{
    build_dense_score_map, combine_partition_metas, group_non_empty_chunks,
    parallel_copy_from_slice, resolve_threads, sort_buckets_lpt, try_counting_sort_1d,
    try_counting_sort_2pass_path, CoreMeta,
};
use crate::ranker::scatter::{
    fold_groups_parallel, fold_slices_parallel, histogram_groups_usize, histogram_slices_usize,
    merge_groups_flat, scatter_groups_by_key, scatter_groups_with_hists, scatter_slices_into_slice,
    scatter_slices_to_vec, scatter_slices_with_hists_to_vec, DIRECT_SORT_THRESHOLD, MAX_2D_BUCKETS,
    MAX_BUCKET_SPAN, MAX_LENGTH_BUCKETS,
};
use crate::ranker::topk::rank_top_k_histogram;
use crate::ranker::{compare_scored_items, compare_tiebreaks_only, pathname_tiebreak_key};

/// Maximum distinct non-empty scores for quantized `[End]` split (`<= 64 * 65 = 4_160` bins).
const END_QUANT_MAX_SCORES: usize = 64;

/// Quantization resolution for `[End]` tiebreak bucketing (`q` in `0..=64`).
const END_QUANT_BINS: usize = 64;

/// Counting-bucket and fused parallel radix ranker implementing `ResultRanker`.
#[derive(Debug, Default, Clone, Copy)]
pub struct BucketRanker;

#[derive(Clone, Copy, PartialEq, Eq)]
enum TiebreakKind {
    Length,
    PathnameLength,
    Begin,
    End,
    IndexOnly,
    General,
}

#[inline]
fn classify_tiebreaks(tiebreaks: &[TiebreakCriterion]) -> TiebreakKind {
    match tiebreaks {
        [TiebreakCriterion::Length] | [TiebreakCriterion::Length, TiebreakCriterion::Index] => {
            TiebreakKind::Length
        }
        [TiebreakCriterion::Pathname, TiebreakCriterion::Length]
        | [TiebreakCriterion::Pathname, TiebreakCriterion::Length, TiebreakCriterion::Index] => {
            TiebreakKind::PathnameLength
        }
        [TiebreakCriterion::Begin] | [TiebreakCriterion::Begin, TiebreakCriterion::Index] => {
            TiebreakKind::Begin
        }
        [TiebreakCriterion::End] | [TiebreakCriterion::End, TiebreakCriterion::Index] => {
            TiebreakKind::End
        }
        [] | [TiebreakCriterion::Index] => TiebreakKind::IndexOnly,
        _ => TiebreakKind::General,
    }
}

#[derive(Clone, Copy)]
struct ChunkMeta {
    core: CoreMeta,
    max_non_dir_pk: u32,
    max_begin: u32,
    all_end_in_bounds: bool,
    all_match_end_zero: bool,
}

impl ChunkMeta {
    #[inline]
    fn empty() -> Self {
        Self {
            core: CoreMeta::empty(),
            max_non_dir_pk: 0,
            max_begin: 0,
            all_end_in_bounds: true,
            all_match_end_zero: true,
        }
    }

    #[inline]
    fn fold_slice(&mut self, slice: &[ScoredItem], kind: TiebreakKind) {
        let track_pk = kind == TiebreakKind::PathnameLength;
        let mut max_pk = self.max_non_dir_pk;
        let mut max_bg = self.max_begin;
        let mut end_ok = self.all_end_in_bounds;
        let mut end_zero = self.all_match_end_zero;

        self.core.fold_slice(
            slice,
            |it| it.score,
            |it| it.sort_len,
            |it| it.item_index,
            |item| {
                max_bg = max_bg.max(item.match_min_end);
                if track_pk {
                    let pk = pathname_tiebreak_key(item);
                    if pk != u32::MAX && pk > max_pk {
                        max_pk = pk;
                    }
                }
                end_ok &= item.match_end <= item.sort_len;
                end_zero &= item.match_end == 0;
            },
        );

        self.max_non_dir_pk = max_pk;
        self.max_begin = max_bg;
        self.all_end_in_bounds = end_ok;
        self.all_match_end_zero = end_zero;
    }

    #[inline]
    fn combine(metas: &[Self]) -> Self {
        combine_partition_metas(
            metas,
            Self::empty(),
            |m| m.core.count > 0,
            |out, m| {
                out.core.merge_from(&m.core);
                out.max_non_dir_pk = out.max_non_dir_pk.max(m.max_non_dir_pk);
                out.max_begin = out.max_begin.max(m.max_begin);
                out.all_end_in_bounds &= m.all_end_in_bounds;
                out.all_match_end_zero &= m.all_match_end_zero;
            },
        )
    }
}

#[inline(always)]
fn pathname_bucket(item: &ScoredItem, dir_b: usize) -> usize {
    let pk = pathname_tiebreak_key(item);
    if pk == u32::MAX {
        dir_b
    } else {
        pk as usize
    }
}

/// Maps an item's `End` tiebreak ratio into a coarse monotonic bin in `0..=END_QUANT_BINS`.
///
/// Requires `item.match_end <= item.sort_len` (enforced by `meta.all_end_in_bounds`).
/// Exact `End` ordering prefers larger `e / (L - e + 1) = r / (1 - r)` where `r = e / (L + 1)`
/// in `[0, 1)`. Since `r / (1 - r)` is strictly increasing in `r` and `floor(Q * r)` is
/// non-decreasing, `q(a) < q(b)` strictly implies `r(a) > r(b)` and therefore `a < b` under the
/// exact cross-multiplied comparator. With `Q = 64` and `u32` inputs, neither `Q * e` nor `L + 1`
/// can overflow `u64`.
#[inline(always)]
fn quantized_end_bin(item: &ScoredItem) -> usize {
    debug_assert!(item.match_end <= item.sort_len);
    END_QUANT_BINS
        - (((END_QUANT_BINS as u64) * (item.match_end as u64)) / (item.sort_len as u64 + 1))
            as usize
}

/// Sorts a single equal-score bucket in-place using O(B) counting/ping-pong radix when proven
/// order-preserving, falling back cleanly to `sort_unstable_by`.
fn sort_equal_score_bucket(
    bucket: &mut [ScoredItem],
    tiebreaks: &[TiebreakCriterion],
    kind: TiebreakKind,
    is_index_sorted: bool,
    scratch: &mut Vec<ScoredItem>,
) {
    let len = bucket.len();
    if len <= 1 {
        return;
    }

    // Score-zero items preserve input order when no positive match span exists.
    if bucket[0].score == 0 {
        if bucket.iter().all(|it| it.match_end == 0) {
            if !is_index_sorted {
                bucket.sort_unstable_by_key(|x| x.item_index);
            }
            return;
        }
        bucket.sort_unstable_by(|a, b| compare_tiebreaks_only(a, b, tiebreaks));
        return;
    }

    if kind == TiebreakKind::IndexOnly {
        if !is_index_sorted {
            bucket.sort_unstable_by_key(|x| x.item_index);
        }
        return;
    }

    if is_index_sorted && len > 256 {
        match kind {
            TiebreakKind::Length
                if try_counting_sort_1d(bucket, scratch, |it| it.sort_len as usize) =>
            {
                return;
            }
            TiebreakKind::Begin
                if try_counting_sort_1d(bucket, scratch, |it| it.match_min_end as usize) =>
            {
                return;
            }
            TiebreakKind::PathnameLength
                if try_counting_sort_2pass_path(
                    bucket,
                    scratch,
                    |it| it.sort_len,
                    pathname_tiebreak_key,
                ) =>
            {
                return;
            }
            _ => {}
        }
    }

    bucket.sort_unstable_by(|a, b| compare_tiebreaks_only(a, b, tiebreaks));
}

struct ScoreTable {
    span: i64,
    max_i64: i64,
    hists: Vec<Vec<usize>>,
    dense_map: Vec<u32>,
    counts: Vec<usize>,
    non_empty: usize,
    max_bucket: usize,
}

impl ScoreTable {
    fn single_score(max_score: i32, total: usize) -> Self {
        Self {
            span: 0,
            max_i64: max_score as i64,
            hists: Vec::new(),
            dense_map: vec![0u32; 1],
            counts: vec![total],
            non_empty: 1,
            max_bucket: total,
        }
    }

    fn from_hists(span: i64, max_score: i32, hists: Vec<Vec<usize>>) -> Self {
        let (dense_map, counts, non_empty, max_bucket) =
            build_dense_score_map(&hists, (span as usize) + 1);
        Self {
            span,
            max_i64: max_score as i64,
            hists,
            dense_map,
            counts,
            non_empty,
            max_bucket,
        }
    }

    #[inline(always)]
    fn key_2d(&self, score: i32, stride: usize, sub: usize) -> usize {
        let ds = self.dense_map[(self.max_i64 - score as i64) as usize] as usize;
        ds * stride + sub
    }
}

enum DispatchPlan {
    Length2D {
        stride: usize,
        num_bins: usize,
    },
    PathnameSkewed2Pass {
        len_stride: usize,
        dir_b: usize,
        nb_pk: usize,
        num_bins: usize,
    },
    Begin2D {
        stride: usize,
        num_bins: usize,
    },
    EndQuantized {
        stride: usize,
        num_bins: usize,
    },
    SingleScoreFallback,
    ScoreBuckets,
}

/// Selects the fastest sound ranking strategy given metadata and score distribution.
fn select_dispatch_plan(
    kind: TiebreakKind,
    meta: &ChunkMeta,
    total: usize,
    scores: &ScoreTable,
) -> DispatchPlan {
    let fits_u32 = total <= u32::MAX as usize;
    let (span, non_empty) = (scores.span, scores.non_empty);
    let bins = |stride: usize| {
        if span == 0 {
            stride
        } else {
            non_empty * stride
        }
    };

    // Multi-key radix and quantized-ratio paths require `min_score > 0` so `score == 0` items
    // (pure negation `!bar` or mixed OR `foo | !bar`) preserve input order.
    if meta.core.min_score > 0 && fits_u32 {
        match kind {
            TiebreakKind::Length
                if meta.core.is_sorted
                    && (meta.core.max_sort_len as usize) < MAX_LENGTH_BUCKETS =>
            {
                let stride = (meta.core.max_sort_len as usize) + 1;
                if non_empty.saturating_mul(stride) <= MAX_2D_BUCKETS {
                    return DispatchPlan::Length2D {
                        stride,
                        num_bins: bins(stride),
                    };
                }
            }
            TiebreakKind::PathnameLength
                if meta.core.is_sorted
                    && scores.max_bucket.saturating_mul(4) >= total
                    && (meta.core.max_sort_len as usize) < MAX_LENGTH_BUCKETS
                    && (meta.max_non_dir_pk as usize) < MAX_LENGTH_BUCKETS =>
            {
                let len_stride = (meta.core.max_sort_len as usize) + 1;
                let dir_b = (meta.max_non_dir_pk as usize) + 1;
                let nb_pk = dir_b + 1;
                if non_empty.saturating_mul(nb_pk) <= MAX_2D_BUCKETS {
                    return DispatchPlan::PathnameSkewed2Pass {
                        len_stride,
                        dir_b,
                        nb_pk,
                        num_bins: bins(nb_pk),
                    };
                }
            }
            TiebreakKind::Begin
                if meta.core.is_sorted && (meta.max_begin as usize) < MAX_LENGTH_BUCKETS =>
            {
                let stride = (meta.max_begin as usize) + 1;
                if non_empty.saturating_mul(stride) <= MAX_2D_BUCKETS {
                    return DispatchPlan::Begin2D {
                        stride,
                        num_bins: bins(stride),
                    };
                }
            }
            // Quantized `End` split requires `match_end <= sort_len` (`all_end_in_bounds`).
            TiebreakKind::End if meta.all_end_in_bounds && non_empty <= END_QUANT_MAX_SCORES => {
                let stride = END_QUANT_BINS + 1;
                return DispatchPlan::EndQuantized {
                    stride,
                    num_bins: bins(stride),
                };
            }
            _ => {}
        }
    }

    if span == 0 {
        DispatchPlan::SingleScoreFallback
    } else {
        DispatchPlan::ScoreBuckets
    }
}

#[inline]
fn sort_zero_score_slice(
    items: &mut [ScoredItem],
    meta: &ChunkMeta,
    tiebreaks: &[TiebreakCriterion],
) {
    if meta.all_match_end_zero {
        if !meta.core.is_sorted {
            items.sort_unstable_by_key(|x| x.item_index);
        }
    } else {
        items.sort_unstable_by(|a, b| compare_tiebreaks_only(a, b, tiebreaks));
    }
}

#[inline]
fn finish_end_quantized(
    items: &mut [ScoredItem],
    counts: &[usize],
    tiebreaks: &[TiebreakCriterion],
    threads: usize,
) {
    sort_buckets_lpt(
        items,
        counts,
        threads,
        || (),
        |b, _| {
            b.sort_unstable_by(|a, b| compare_tiebreaks_only(a, b, tiebreaks));
        },
    );
}

#[inline]
fn finish_score_buckets(
    items: &mut [ScoredItem],
    counts: &[usize],
    tiebreaks: &[TiebreakCriterion],
    kind: TiebreakKind,
    is_index_sorted: bool,
    threads: usize,
) {
    if !(kind == TiebreakKind::IndexOnly && is_index_sorted) {
        sort_buckets_lpt(items, counts, threads, Vec::<ScoredItem>::new, |b, sc| {
            sort_equal_score_bucket(b, tiebreaks, kind, is_index_sorted, sc);
        });
    }
}

#[inline]
fn scatter_groups_2d(
    groups: Vec<Vec<Vec<ScoredItem>>>,
    total: usize,
    scores: &ScoreTable,
    stride: usize,
    num_bins: usize,
    sub_key: impl Fn(&ScoredItem) -> usize + Sync,
) -> (Vec<ScoredItem>, Vec<usize>) {
    if scores.span == 0 {
        scatter_groups_by_key(groups, total, num_bins, sub_key)
    } else {
        scatter_groups_by_key(groups, total, num_bins, |it| {
            scores.key_2d(it.score, stride, sub_key(it))
        })
    }
}

#[inline]
fn scatter_slices_2d(
    slices: &[&[ScoredItem]],
    total: usize,
    scores: &ScoreTable,
    stride: usize,
    num_bins: usize,
    sub_key: impl Fn(&ScoredItem) -> usize + Sync,
) -> (Vec<ScoredItem>, Vec<usize>) {
    if scores.span == 0 {
        scatter_slices_to_vec(slices, total, num_bins, sub_key)
    } else {
        scatter_slices_to_vec(slices, total, num_bins, |it| {
            scores.key_2d(it.score, stride, sub_key(it))
        })
    }
}

#[inline]
fn scatter_in_place_2d(
    items: &mut [ScoredItem],
    csz: usize,
    threads: usize,
    scores: &ScoreTable,
    stride: usize,
    num_bins: usize,
    sub_key: impl Fn(&ScoredItem) -> usize + Sync,
) -> Vec<usize> {
    let n = items.len();
    let (scratch, counts) = {
        let slices: Vec<&[ScoredItem]> = items.chunks(csz).collect();
        scatter_slices_2d(&slices, n, scores, stride, num_bins, sub_key)
    };
    parallel_copy_from_slice(items, &scratch, threads);
    counts
}

/// Fused parallel ranker operating directly on ordered chunk vectors (`rank_chunks`).
fn rank_chunks_descending(
    mut chunks: Vec<Vec<ScoredItem>>,
    tiebreaks: &[TiebreakCriterion],
) -> Vec<ScoredItem> {
    chunks.retain(|c| !c.is_empty());
    let total: usize = chunks.iter().map(|c| c.len()).sum();
    if total == 0 {
        return Vec::new();
    }
    if chunks.len() == 1 {
        let mut single = chunks.into_iter().next().unwrap();
        bucket_sort_descending(&mut single, tiebreaks);
        return single;
    }
    if total <= DIRECT_SORT_THRESHOLD {
        let mut out = Vec::with_capacity(total);
        for c in chunks {
            out.extend_from_slice(&c);
        }
        out.sort_unstable_by(|a, b| compare_scored_items(a, b, tiebreaks));
        return out;
    }

    let kind = classify_tiebreaks(tiebreaks);
    let threads = resolve_threads(total);
    let groups = group_non_empty_chunks(chunks, threads);
    let meta = fold_groups_parallel(
        &groups,
        ChunkMeta::empty,
        |m: &mut ChunkMeta, sl| m.fold_slice(sl, kind),
        ChunkMeta::combine,
    );

    let span = (meta.core.max_score as i64) - (meta.core.min_score as i64);
    if span > MAX_BUCKET_SPAN {
        let mut out = merge_groups_flat(groups, total);
        out.sort_unstable_by(|a, b| compare_scored_items(a, b, tiebreaks));
        return out;
    }

    if span == 0 && meta.core.max_score == 0 {
        let mut out = merge_groups_flat(groups, total);
        sort_zero_score_slice(&mut out, &meta, tiebreaks);
        return out;
    }
    if span == 0 && kind == TiebreakKind::IndexOnly && meta.core.is_sorted {
        return merge_groups_flat(groups, total);
    }

    let scores = if span == 0 {
        ScoreTable::single_score(meta.core.max_score, total)
    } else {
        let max_i64 = meta.core.max_score as i64;
        let hists = histogram_groups_usize(&groups, (span as usize) + 1, |it| {
            (max_i64 - it.score as i64) as usize
        });
        ScoreTable::from_hists(span, meta.core.max_score, hists)
    };

    match select_dispatch_plan(kind, &meta, total, &scores) {
        DispatchPlan::Length2D { stride, num_bins } => {
            scatter_groups_2d(groups, total, &scores, stride, num_bins, |it| {
                it.sort_len as usize
            })
            .0
        }
        DispatchPlan::PathnameSkewed2Pass {
            len_stride,
            dir_b,
            nb_pk,
            num_bins,
        } => {
            let (buf1, _) =
                scatter_groups_by_key(groups, total, len_stride, |it| it.sort_len as usize);
            let slices: Vec<&[ScoredItem]> = buf1.chunks(total.div_ceil(threads)).collect();
            let (ranked, _) = scatter_slices_2d(&slices, total, &scores, nb_pk, num_bins, |it| {
                pathname_bucket(it, dir_b)
            });
            drop(buf1);
            ranked
        }
        DispatchPlan::Begin2D { stride, num_bins } => {
            scatter_groups_2d(groups, total, &scores, stride, num_bins, |it| {
                it.match_min_end as usize
            })
            .0
        }
        DispatchPlan::EndQuantized { stride, num_bins } => {
            let (mut ranked, counts_2d) =
                scatter_groups_2d(groups, total, &scores, stride, num_bins, quantized_end_bin);
            finish_end_quantized(&mut ranked, &counts_2d, tiebreaks, threads);
            ranked
        }
        DispatchPlan::SingleScoreFallback => {
            let mut ranked = merge_groups_flat(groups, total);
            let mut scratch = Vec::new();
            sort_equal_score_bucket(
                &mut ranked,
                tiebreaks,
                kind,
                meta.core.is_sorted,
                &mut scratch,
            );
            ranked
        }
        DispatchPlan::ScoreBuckets => {
            let mut ranked = scatter_groups_with_hists(groups, total, &scores.hists, |it| {
                (scores.max_i64 - it.score as i64) as usize
            });
            finish_score_buckets(
                &mut ranked,
                &scores.counts,
                tiebreaks,
                kind,
                meta.core.is_sorted,
                threads,
            );
            ranked
        }
    }
}

/// Parallel in-place O(N) ranker for `&mut [ScoredItem]` (`rank_all`).
pub(crate) fn bucket_sort_descending(items: &mut [ScoredItem], tiebreaks: &[TiebreakCriterion]) {
    let n = items.len();
    if n <= 1 {
        return;
    }
    if n <= DIRECT_SORT_THRESHOLD {
        items.sort_unstable_by(|a, b| compare_scored_items(a, b, tiebreaks));
        return;
    }

    let kind = classify_tiebreaks(tiebreaks);
    let threads = resolve_threads(n);
    let csz = n.div_ceil(threads);
    let meta = {
        let slices: Vec<&[ScoredItem]> = items.chunks(csz).collect();
        fold_slices_parallel(
            &slices,
            ChunkMeta::empty,
            |m: &mut ChunkMeta, sl| m.fold_slice(sl, kind),
            ChunkMeta::combine,
        )
    };

    let span = (meta.core.max_score as i64) - (meta.core.min_score as i64);
    if span > MAX_BUCKET_SPAN {
        items.sort_unstable_by(|a, b| compare_scored_items(a, b, tiebreaks));
        return;
    }

    if span == 0 && meta.core.max_score == 0 {
        sort_zero_score_slice(items, &meta, tiebreaks);
        return;
    }
    if span == 0 && kind == TiebreakKind::IndexOnly && meta.core.is_sorted {
        return;
    }

    let scores = if span == 0 {
        ScoreTable::single_score(meta.core.max_score, n)
    } else {
        let max_i64 = meta.core.max_score as i64;
        let slices: Vec<&[ScoredItem]> = items.chunks(csz).collect();
        let hists = histogram_slices_usize(&slices, (span as usize) + 1, |it| {
            (max_i64 - it.score as i64) as usize
        });
        ScoreTable::from_hists(span, meta.core.max_score, hists)
    };

    match select_dispatch_plan(kind, &meta, n, &scores) {
        DispatchPlan::Length2D { stride, num_bins } => {
            scatter_in_place_2d(items, csz, threads, &scores, stride, num_bins, |it| {
                it.sort_len as usize
            });
        }
        DispatchPlan::PathnameSkewed2Pass {
            len_stride,
            dir_b,
            nb_pk,
            num_bins,
        } => {
            // Two-pass ping-pong (`items -> buf1 -> items`) avoids a final copy.
            let buf1 = {
                let slices: Vec<&[ScoredItem]> = items.chunks(csz).collect();
                scatter_slices_to_vec(&slices, n, len_stride, |it| it.sort_len as usize).0
            };
            let slices1: Vec<&[ScoredItem]> = buf1.chunks(csz).collect();
            if scores.span == 0 {
                scatter_slices_into_slice(&slices1, items, num_bins, |it| {
                    pathname_bucket(it, dir_b)
                });
            } else {
                scatter_slices_into_slice(&slices1, items, num_bins, |it| {
                    scores.key_2d(it.score, nb_pk, pathname_bucket(it, dir_b))
                });
            }
        }
        DispatchPlan::Begin2D { stride, num_bins } => {
            scatter_in_place_2d(items, csz, threads, &scores, stride, num_bins, |it| {
                it.match_min_end as usize
            });
        }
        DispatchPlan::EndQuantized { stride, num_bins } => {
            let counts = scatter_in_place_2d(
                items,
                csz,
                threads,
                &scores,
                stride,
                num_bins,
                quantized_end_bin,
            );
            finish_end_quantized(items, &counts, tiebreaks, threads);
        }
        DispatchPlan::SingleScoreFallback => {
            let mut scratch = Vec::new();
            sort_equal_score_bucket(items, tiebreaks, kind, meta.core.is_sorted, &mut scratch);
        }
        DispatchPlan::ScoreBuckets => {
            let scratch = {
                let slices: Vec<&[ScoredItem]> = items.chunks(csz).collect();
                scatter_slices_with_hists_to_vec(&slices, n, &scores.hists, |it| {
                    (scores.max_i64 - it.score as i64) as usize
                })
            };
            parallel_copy_from_slice(items, &scratch, threads);
            drop(scratch);
            finish_score_buckets(
                items,
                &scores.counts,
                tiebreaks,
                kind,
                meta.core.is_sorted,
                threads,
            );
        }
    }
}

impl ResultRanker for BucketRanker {
    fn rank_all(&self, items: &mut [ScoredItem], tiebreaks: &[TiebreakCriterion], sort: bool) {
        if items.len() <= 1 {
            return;
        }
        if !sort {
            if !items.windows(2).all(|w| w[0].item_index <= w[1].item_index) {
                items.sort_unstable_by_key(|x| x.item_index);
            }
            return;
        }
        bucket_sort_descending(items, tiebreaks);
    }

    fn rank_chunks(
        &self,
        mut chunks: Vec<Vec<ScoredItem>>,
        tiebreaks: &[TiebreakCriterion],
        sort: bool,
    ) -> Vec<ScoredItem> {
        chunks.retain(|c| !c.is_empty());
        let total: usize = chunks.iter().map(|c| c.len()).sum();
        if total == 0 {
            return Vec::new();
        }
        if !sort {
            let threads = resolve_threads(total);
            let groups = group_non_empty_chunks(chunks, threads);
            let mut out = merge_groups_flat(groups, total);
            if !out.windows(2).all(|w| w[0].item_index <= w[1].item_index) {
                out.sort_unstable_by_key(|x| x.item_index);
            }
            return out;
        }
        rank_chunks_descending(chunks, tiebreaks)
    }

    fn supports_compact_single_slab(&self) -> bool {
        true
    }

    fn rank_chunks_scored16(
        &self,
        chunks: Vec<Vec<crate::domain::Scored16>>,
        sort: bool,
    ) -> Vec<crate::domain::Scored16> {
        crate::ranker::compact::rank_chunks_scored16(chunks, sort)
    }

    fn rank_chunks_scored24_path(
        &self,
        chunks: Vec<Vec<crate::domain::Scored24>>,
        sort: bool,
    ) -> Vec<crate::domain::Scored24> {
        crate::ranker::compact::rank_chunks_scored24_path(chunks, sort)
    }

    fn rank_top_k(
        &self,
        items: &mut [ScoredItem],
        k: usize,
        tiebreaks: &[TiebreakCriterion],
        sort: bool,
    ) -> usize {
        rank_top_k_histogram(items, k, tiebreaks, sort)
    }
}

#[cfg(test)]
#[path = "bucket_tests.rs"]
mod tests;
