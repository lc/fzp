//! Compact single-slab scored representations (`Scored16` / `Scored24`) and fused parallel
//! radix rankers for `--filter` execution.
//!
//! Invariants:
//! - `score == 0` preserves input order (`offset` for `Scored16`, `item_index` for `Scored24`),
//!   so multi-key radix fast paths are strictly gated on `min_score > 0`.
//! - Score span `(max_score as i64) - (min_score as i64) <= MAX_BUCKET_SPAN (65_536)` is checked
//!   before any histogram allocation.
//! - `span == 0` skips score bucketing: zero-sort when `max_score == 0`, or direct parallel
//!   O(N) radix sort when `min_score > 0`.

use std::cmp::Ordering;

pub use crate::domain::{Scored16, Scored24};
use crate::ranker::meta::{
    build_dense_score_map, combine_partition_metas, resolve_threads, sort_buckets_lpt,
    try_counting_sort_1d, try_counting_sort_2pass_path, CoreMeta,
};
use crate::ranker::scatter::{
    scatter_slices_to_vec, scatter_source_by_key, SourceChunks, DIRECT_SORT_THRESHOLD,
    MAX_2D_BUCKETS, MAX_BUCKET_SPAN, MAX_LENGTH_BUCKETS,
};

/// Exact total ordering for `Scored16`, preserving input (`offset`) order when `score == 0`.
#[inline]
pub fn compare_scored16(a: &Scored16, b: &Scored16) -> Ordering {
    match b.score.cmp(&a.score) {
        Ordering::Equal => {
            if a.score == 0 {
                a.offset.cmp(&b.offset)
            } else {
                a.sort_len
                    .cmp(&b.sort_len)
                    .then_with(|| a.offset.cmp(&b.offset))
            }
        }
        ord => ord,
    }
}

/// Exact total ordering for `Scored24` (`--tiebreak=pathname,length`), preserving input
/// (`item_index`) order when `score == 0`.
#[inline]
pub fn compare_scored24_path(a: &Scored24, b: &Scored24) -> Ordering {
    match b.score.cmp(&a.score) {
        Ordering::Equal => {
            if a.score == 0 {
                a.item_index.cmp(&b.item_index)
            } else {
                a.pathname_key
                    .cmp(&b.pathname_key)
                    .then_with(|| a.sort_len.cmp(&b.sort_len))
                    .then_with(|| a.item_index.cmp(&b.item_index))
            }
        }
        ord => ord,
    }
}

fn fold_meta16(meta: &mut CoreMeta, slice: &[Scored16]) {
    meta.fold_slice(
        slice,
        |it| it.score,
        |it| it.sort_len,
        |it| it.offset,
        |_| {},
    );
}

fn combine_meta16(metas: &[CoreMeta]) -> CoreMeta {
    combine_partition_metas(
        metas,
        CoreMeta::empty(),
        |m| m.count > 0,
        |out, m| {
            out.merge_from(m);
        },
    )
}

fn sort_bucket_scored16(
    bucket: &mut [Scored16],
    is_offset_sorted: bool,
    scratch: &mut Vec<Scored16>,
) {
    if bucket.len() <= 1 {
        return;
    }
    if bucket[0].score == 0 {
        if !is_offset_sorted {
            bucket.sort_unstable_by_key(|x| x.offset);
        }
        return;
    }
    if is_offset_sorted
        && bucket.len() > 256
        && try_counting_sort_1d(bucket, scratch, |it| it.sort_len as usize)
    {
        return;
    }
    bucket.sort_unstable_by(|a, b| {
        a.sort_len
            .cmp(&b.sort_len)
            .then_with(|| a.offset.cmp(&b.offset))
    });
}

/// Fused parallel ranker over compact 16-byte single-slab `Scored16` chunks
/// (exact `--tiebreak=length` semantics).
pub fn rank_chunks_scored16(mut chunks: Vec<Vec<Scored16>>, sort: bool) -> Vec<Scored16> {
    chunks.retain(|c| !c.is_empty());
    let total: usize = chunks.iter().map(|c| c.len()).sum();
    if total == 0 {
        return Vec::new();
    }

    let threads = resolve_threads(total);
    let work = SourceChunks::from_non_empty_chunks(chunks, threads);

    if !sort {
        let mut out = work.into_flat(total);
        if !out.windows(2).all(|w| w[0].offset <= w[1].offset) {
            out.sort_unstable_by_key(|x| x.offset);
        }
        return out;
    }

    if total <= DIRECT_SORT_THRESHOLD {
        let mut out = work.into_flat(total);
        out.sort_unstable_by(compare_scored16);
        return out;
    }

    let meta = work.fold_partitions(total, threads, CoreMeta::empty, fold_meta16, combine_meta16);
    let span = (meta.max_score as i64) - (meta.min_score as i64);

    if span > MAX_BUCKET_SPAN {
        let mut out = work.into_flat(total);
        out.sort_unstable_by(compare_scored16);
        return out;
    }

    if span == 0 && meta.max_score == 0 {
        let mut out = work.into_flat(total);
        if !meta.is_sorted {
            out.sort_unstable_by_key(|x| x.offset);
        }
        return out;
    }

    let fits_u32 = total <= u32::MAX as usize;
    let len_stride = (meta.max_sort_len as usize) + 1;

    // Single positive score (`span == 0`, `min_score > 0`): parallel counting sort on `sort_len`.
    if span == 0 {
        if meta.min_score > 0
            && meta.is_sorted
            && fits_u32
            && (meta.max_sort_len as usize) < MAX_LENGTH_BUCKETS
        {
            return scatter_source_by_key(work, total, threads, len_stride, |it| {
                it.sort_len as usize
            })
            .0;
        }
        let mut out = work.into_flat(total);
        let mut scratch = Vec::new();
        sort_bucket_scored16(&mut out, meta.is_sorted, &mut scratch);
        return out;
    }

    let num_scores = (span as usize) + 1;
    let max_i64 = meta.max_score as i64;
    let score_hists = work.score_histograms(total, threads, num_scores, max_i64, |it| it.score);
    let (dense_map, counts, non_empty, _) = build_dense_score_map(&score_hists, num_scores);

    // Fused 1-pass 2D `(dense_score, sort_len)` direct scatter; gated on `min_score > 0` so
    // `score == 0` items preserve input order instead of sorting by length.
    if meta.is_sorted
        && meta.min_score > 0
        && fits_u32
        && (meta.max_sort_len as usize) < MAX_LENGTH_BUCKETS
        && non_empty.saturating_mul(len_stride) <= MAX_2D_BUCKETS
    {
        let total_2d = non_empty * len_stride;
        let dm = &dense_map;
        return scatter_source_by_key(work, total, threads, total_2d, |it| {
            let ds = dm[(max_i64 - it.score as i64) as usize] as usize;
            ds * len_stride + it.sort_len as usize
        })
        .0;
    }

    // General fallback: parallel score-bucket scatter followed by LPT-scheduled bucket sort.
    let mut ranked = work.scatter_with_hists(total, threads, &score_hists, |it| {
        (max_i64 - it.score as i64) as usize
    });
    let is_off_sorted = meta.is_sorted;
    sort_buckets_lpt(
        &mut ranked,
        &counts,
        threads,
        Vec::<Scored16>::new,
        |bucket, sc| {
            sort_bucket_scored16(bucket, is_off_sorted, sc);
        },
    );
    ranked
}

#[derive(Clone, Copy)]
struct Meta24 {
    core: CoreMeta,
    max_non_dir_pk: u32,
}

impl Meta24 {
    fn empty() -> Self {
        Self {
            core: CoreMeta::empty(),
            max_non_dir_pk: 0,
        }
    }

    fn fold_slice(&mut self, slice: &[Scored24]) {
        let mut max_pk = self.max_non_dir_pk;
        self.core.fold_slice(
            slice,
            |it| it.score,
            |it| it.sort_len,
            |it| it.item_index,
            |item| {
                if item.pathname_key != u32::MAX && item.pathname_key > max_pk {
                    max_pk = item.pathname_key;
                }
            },
        );
        self.max_non_dir_pk = max_pk;
    }

    fn combine(metas: &[Self]) -> Self {
        combine_partition_metas(
            metas,
            Self::empty(),
            |m| m.core.count > 0,
            |out, m| {
                out.core.merge_from(&m.core);
                out.max_non_dir_pk = out.max_non_dir_pk.max(m.max_non_dir_pk);
            },
        )
    }
}

#[inline(always)]
fn pathname_bucket_24(pk: u32, dir_b: usize) -> usize {
    if pk == u32::MAX {
        dir_b
    } else {
        pk as usize
    }
}

fn sort_bucket_scored24_path(
    bucket: &mut [Scored24],
    is_index_sorted: bool,
    scratch: &mut Vec<Scored24>,
) {
    if bucket.len() <= 1 {
        return;
    }
    if bucket[0].score == 0 {
        if !is_index_sorted {
            bucket.sort_unstable_by_key(|x| x.item_index);
        }
        return;
    }
    if is_index_sorted
        && bucket.len() > 256
        && try_counting_sort_2pass_path(bucket, scratch, |it| it.sort_len, |it| it.pathname_key)
    {
        return;
    }
    bucket.sort_unstable_by(|a, b| {
        a.pathname_key
            .cmp(&b.pathname_key)
            .then_with(|| a.sort_len.cmp(&b.sort_len))
            .then_with(|| a.item_index.cmp(&b.item_index))
    });
}

/// Fused parallel ranker over compact 24-byte single-slab `Scored24` chunks
/// (exact `--tiebreak=pathname,length` semantics).
pub fn rank_chunks_scored24_path(mut chunks: Vec<Vec<Scored24>>, sort: bool) -> Vec<Scored24> {
    chunks.retain(|c| !c.is_empty());
    let total: usize = chunks.iter().map(|c| c.len()).sum();
    if total == 0 {
        return Vec::new();
    }

    let threads = resolve_threads(total);
    let work = SourceChunks::from_non_empty_chunks(chunks, threads);

    if !sort {
        let mut out = work.into_flat(total);
        if !out.windows(2).all(|w| w[0].item_index <= w[1].item_index) {
            out.sort_unstable_by_key(|x| x.item_index);
        }
        return out;
    }

    if total <= DIRECT_SORT_THRESHOLD {
        let mut out = work.into_flat(total);
        out.sort_unstable_by(compare_scored24_path);
        return out;
    }

    let meta = work.fold_partitions(
        total,
        threads,
        Meta24::empty,
        Meta24::fold_slice,
        Meta24::combine,
    );
    let span = (meta.core.max_score as i64) - (meta.core.min_score as i64);

    if span > MAX_BUCKET_SPAN {
        let mut out = work.into_flat(total);
        out.sort_unstable_by(compare_scored24_path);
        return out;
    }

    if span == 0 && meta.core.max_score == 0 {
        let mut out = work.into_flat(total);
        if !meta.core.is_sorted {
            out.sort_unstable_by_key(|x| x.item_index);
        }
        return out;
    }

    let fits_u32 = total <= u32::MAX as usize;
    let len_stride = (meta.core.max_sort_len as usize) + 1;
    let dir_b = (meta.max_non_dir_pk as usize) + 1;
    let nb_pk = dir_b + 1;

    // Single positive score (`span == 0`, `min_score > 0`): 2-pass global parallel radix.
    if span == 0 {
        if meta.core.min_score > 0
            && meta.core.is_sorted
            && fits_u32
            && (meta.core.max_sort_len as usize) < MAX_LENGTH_BUCKETS
            && (meta.max_non_dir_pk as usize) < MAX_LENGTH_BUCKETS
        {
            let (buf1, _) =
                scatter_source_by_key(work, total, threads, len_stride, |it| it.sort_len as usize);
            let csz = total.div_ceil(threads).max(1);
            let slices: Vec<&[Scored24]> = buf1.chunks(csz).collect();
            let (ranked, _) = scatter_slices_to_vec(&slices, total, nb_pk, |it| {
                pathname_bucket_24(it.pathname_key, dir_b)
            });
            drop(buf1);
            return ranked;
        }
        let mut out = work.into_flat(total);
        let mut scratch = Vec::new();
        sort_bucket_scored24_path(&mut out, meta.core.is_sorted, &mut scratch);
        return out;
    }

    let num_scores = (span as usize) + 1;
    let max_i64 = meta.core.max_score as i64;
    let score_hists = work.score_histograms(total, threads, num_scores, max_i64, |it| it.score);
    let (dense_map, counts, non_empty, max_bucket) =
        build_dense_score_map(&score_hists, num_scores);

    // Skewed positive scores: 2-pass global parallel radix (`sort_len`, then
    // `(dense_score, pathname_bucket)`); gated on `min_score > 0`.
    if meta.core.is_sorted
        && meta.core.min_score > 0
        && fits_u32
        && max_bucket.saturating_mul(4) >= total
        && (meta.core.max_sort_len as usize) < MAX_LENGTH_BUCKETS
        && (meta.max_non_dir_pk as usize) < MAX_LENGTH_BUCKETS
        && non_empty.saturating_mul(nb_pk) <= MAX_2D_BUCKETS
    {
        let (buf1, _) =
            scatter_source_by_key(work, total, threads, len_stride, |it| it.sort_len as usize);
        let csz = total.div_ceil(threads).max(1);
        let slices: Vec<&[Scored24]> = buf1.chunks(csz).collect();
        let total_2d = non_empty * nb_pk;
        let dm = &dense_map;
        let (ranked, _) = scatter_slices_to_vec(&slices, total, total_2d, |it| {
            let ds = dm[(max_i64 - it.score as i64) as usize] as usize;
            ds * nb_pk + pathname_bucket_24(it.pathname_key, dir_b)
        });
        drop(buf1);
        return ranked;
    }

    // Balanced / general fallback: parallel score-bucket scatter + LPT 2-pass LSB counting sort.
    let mut ranked = work.scatter_with_hists(total, threads, &score_hists, |it| {
        (max_i64 - it.score as i64) as usize
    });
    let is_idx_sorted = meta.core.is_sorted;
    sort_buckets_lpt(
        &mut ranked,
        &counts,
        threads,
        Vec::<Scored24>::new,
        |bucket, sc| {
            sort_bucket_scored24_path(bucket, is_idx_sorted, sc);
        },
    );
    ranked
}

#[cfg(test)]
#[path = "compact_tests.rs"]
mod tests;
