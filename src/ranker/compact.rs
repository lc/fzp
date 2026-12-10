//! Compact single-slab scored representations (`Scored16` / `Scored24`) and fused parallel
//! radix rankers for high-throughput `--filter` execution.
//!
//! Invariants:
//! - `score == 0` preserves input order (`offset` for `Scored16`, `item_index` for `Scored24`),
//!   so multi-key radix fast paths are strictly gated on `min_score > 0`.
//! - Score span `(max_score as i64) - (min_score as i64) <= MAX_BUCKET_SPAN (65_536)` is checked
//!   before any histogram allocation, and `dense_map: Vec<u32>` prevents `u16` wrap at
//!   `span == 65_536` (`65_537` buckets).
//! - `span == 0` skips score bucketing: zero-sort when `max_score == 0`, or direct parallel
//!   O(N) radix sort when `min_score > 0`.

use std::cmp::Ordering;

pub use crate::domain::{Scored16, Scored24};
use crate::ranker::scatter::{
    build_dense_score_map, counting_scatter_into_slice, counting_scatter_to_vec, resolve_threads,
    scatter_slices_to_vec, scatter_source_by_key, sort_buckets_lpt, SourceChunks,
    DIRECT_SORT_THRESHOLD, MAX_2D_BUCKETS, MAX_BUCKET_SPAN, MAX_LENGTH_BUCKETS,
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

#[derive(Clone, Copy)]
struct Meta16 {
    min_score: i32,
    max_score: i32,
    max_sort_len: u32,
    is_offset_sorted: bool,
    first_offset: u32,
    last_offset: u32,
    count: usize,
}

impl Meta16 {
    fn empty() -> Self {
        Self {
            min_score: i32::MAX,
            max_score: i32::MIN,
            max_sort_len: 0,
            is_offset_sorted: true,
            first_offset: 0,
            last_offset: 0,
            count: 0,
        }
    }

    fn fold_slice(&mut self, slice: &[Scored16]) {
        if slice.is_empty() {
            return;
        }
        let first = slice[0];
        if self.count == 0 {
            self.first_offset = first.offset;
        } else if first.offset < self.last_offset {
            self.is_offset_sorted = false;
        }
        let mut prev_off = first.offset;
        let mut min_s = self.min_score;
        let mut max_s = self.max_score;
        let mut max_sl = self.max_sort_len;
        let mut off_sorted = self.is_offset_sorted;

        for (i, item) in slice.iter().enumerate() {
            if item.score < min_s {
                min_s = item.score;
            }
            if item.score > max_s {
                max_s = item.score;
            }
            if item.sort_len > max_sl {
                max_sl = item.sort_len;
            }
            if i > 0 {
                if item.offset < prev_off {
                    off_sorted = false;
                }
                prev_off = item.offset;
            }
        }

        self.min_score = min_s;
        self.max_score = max_s;
        self.max_sort_len = max_sl;
        self.is_offset_sorted = off_sorted;
        self.last_offset = prev_off;
        self.count += slice.len();
    }

    fn combine(metas: &[Self]) -> Self {
        let mut out = Self::empty();
        for &m in metas {
            if m.count == 0 {
                continue;
            }
            if out.count == 0 {
                out = m;
            } else {
                if m.first_offset < out.last_offset {
                    out.is_offset_sorted = false;
                }
                out.min_score = out.min_score.min(m.min_score);
                out.max_score = out.max_score.max(m.max_score);
                out.max_sort_len = out.max_sort_len.max(m.max_sort_len);
                out.is_offset_sorted &= m.is_offset_sorted;
                out.last_offset = m.last_offset;
                out.count += m.count;
            }
        }
        out
    }
}

fn sort_bucket_scored16(
    bucket: &mut [Scored16],
    is_offset_sorted: bool,
    scratch: &mut Vec<Scored16>,
) {
    let len = bucket.len();
    if len <= 1 {
        return;
    }
    if bucket[0].score == 0 {
        if !is_offset_sorted {
            bucket.sort_unstable_by_key(|x| x.offset);
        }
        return;
    }
    if is_offset_sorted && len > 256 {
        let mut max_sl = 0u32;
        for it in bucket.iter() {
            if it.sort_len > max_sl {
                max_sl = it.sort_len;
            }
        }
        if (max_sl as usize) < MAX_LENGTH_BUCKETS {
            let mut cs = vec![0usize; (max_sl as usize) + 1];
            for it in bucket.iter() {
                cs[it.sort_len as usize] += 1;
            }
            counting_scatter_to_vec(bucket, scratch, &cs, |it| it.sort_len as usize);
            bucket.copy_from_slice(&scratch[..len]);
            return;
        }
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

    let meta = work.fold_partitions(
        total,
        threads,
        Meta16::empty,
        Meta16::fold_slice,
        Meta16::combine,
    );
    let span = (meta.max_score as i64) - (meta.min_score as i64);

    // Check score span before any histogram allocation to avoid sparse multi-megabyte tables.
    if span > MAX_BUCKET_SPAN {
        let mut out = work.into_flat(total);
        out.sort_unstable_by(compare_scored16);
        return out;
    }

    // All-zero scores (e.g. pure negation `!bar`): zero-sort when offsets are already ordered.
    if span == 0 && meta.max_score == 0 {
        let mut out = work.into_flat(total);
        if !meta.is_offset_sorted {
            out.sort_unstable_by_key(|x| x.offset);
        }
        return out;
    }

    let fits_u32 = total <= u32::MAX as usize;
    let len_stride = (meta.max_sort_len as usize) + 1;

    // Single positive score (`span == 0`, `min_score > 0`): parallel counting sort on `sort_len`.
    if span == 0 {
        if meta.min_score > 0
            && meta.is_offset_sorted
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
        sort_bucket_scored16(&mut out, meta.is_offset_sorted, &mut scratch);
        return out;
    }

    let num_scores = (span as usize) + 1;
    let max_i64 = meta.max_score as i64;
    let score_hists = work.score_histograms(total, threads, num_scores, max_i64, |it| it.score);
    let (dense_map, counts, non_empty, _) = build_dense_score_map(&score_hists, num_scores);

    // Fused 1-pass 2D `(dense_score, sort_len)` direct scatter; gated on `min_score > 0` so
    // `score == 0` items preserve input order instead of sorting by length.
    if meta.is_offset_sorted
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
    let is_off_sorted = meta.is_offset_sorted;
    sort_buckets_lpt(&mut ranked, &counts, threads, Vec::<Scored16>::new, |bucket, sc| {
        sort_bucket_scored16(bucket, is_off_sorted, sc);
    });
    ranked
}

#[derive(Clone, Copy)]
struct Meta24 {
    min_score: i32,
    max_score: i32,
    max_sort_len: u32,
    max_non_dir_pk: u32,
    is_index_sorted: bool,
    first_index: u32,
    last_index: u32,
    count: usize,
}

impl Meta24 {
    fn empty() -> Self {
        Self {
            min_score: i32::MAX,
            max_score: i32::MIN,
            max_sort_len: 0,
            max_non_dir_pk: 0,
            is_index_sorted: true,
            first_index: 0,
            last_index: 0,
            count: 0,
        }
    }

    fn fold_slice(&mut self, slice: &[Scored24]) {
        if slice.is_empty() {
            return;
        }
        let first = slice[0];
        if self.count == 0 {
            self.first_index = first.item_index;
        } else if first.item_index < self.last_index {
            self.is_index_sorted = false;
        }
        let mut prev_idx = first.item_index;
        let mut min_s = self.min_score;
        let mut max_s = self.max_score;
        let mut max_sl = self.max_sort_len;
        let mut max_pk = self.max_non_dir_pk;
        let mut idx_sorted = self.is_index_sorted;

        for (i, item) in slice.iter().enumerate() {
            if item.score < min_s {
                min_s = item.score;
            }
            if item.score > max_s {
                max_s = item.score;
            }
            if item.sort_len > max_sl {
                max_sl = item.sort_len;
            }
            if item.pathname_key != u32::MAX && item.pathname_key > max_pk {
                max_pk = item.pathname_key;
            }
            if i > 0 {
                if item.item_index < prev_idx {
                    idx_sorted = false;
                }
                prev_idx = item.item_index;
            }
        }

        self.min_score = min_s;
        self.max_score = max_s;
        self.max_sort_len = max_sl;
        self.max_non_dir_pk = max_pk;
        self.is_index_sorted = idx_sorted;
        self.last_index = prev_idx;
        self.count += slice.len();
    }

    fn combine(metas: &[Self]) -> Self {
        let mut out = Self::empty();
        for &m in metas {
            if m.count == 0 {
                continue;
            }
            if out.count == 0 {
                out = m;
            } else {
                if m.first_index < out.last_index {
                    out.is_index_sorted = false;
                }
                out.min_score = out.min_score.min(m.min_score);
                out.max_score = out.max_score.max(m.max_score);
                out.max_sort_len = out.max_sort_len.max(m.max_sort_len);
                out.max_non_dir_pk = out.max_non_dir_pk.max(m.max_non_dir_pk);
                out.is_index_sorted &= m.is_index_sorted;
                out.last_index = m.last_index;
                out.count += m.count;
            }
        }
        out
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
    let len = bucket.len();
    if len <= 1 {
        return;
    }
    if bucket[0].score == 0 {
        if !is_index_sorted {
            bucket.sort_unstable_by_key(|x| x.item_index);
        }
        return;
    }
    if is_index_sorted && len > 256 {
        let mut max_sl = 0u32;
        let mut max_pk = 0u32;
        for it in bucket.iter() {
            if it.sort_len > max_sl {
                max_sl = it.sort_len;
            }
            if it.pathname_key != u32::MAX && it.pathname_key > max_pk {
                max_pk = it.pathname_key;
            }
        }
        if (max_sl as usize) < MAX_LENGTH_BUCKETS && (max_pk as usize) < MAX_LENGTH_BUCKETS {
            let dir_b = (max_pk as usize) + 1;
            let mut cl = vec![0usize; (max_sl as usize) + 1];
            let mut cp = vec![0usize; dir_b + 1];
            for it in bucket.iter() {
                cl[it.sort_len as usize] += 1;
                cp[pathname_bucket_24(it.pathname_key, dir_b)] += 1;
            }
            // Two-pass LSB ping-pong: bucket -> scratch by sort_len, then scratch -> bucket
            // by pathname key.
            counting_scatter_to_vec(bucket, scratch, &cl, |it| it.sort_len as usize);
            counting_scatter_into_slice(&scratch[..len], bucket, &cp, |it| {
                pathname_bucket_24(it.pathname_key, dir_b)
            });
            return;
        }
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
    let span = (meta.max_score as i64) - (meta.min_score as i64);

    // Check score span before any histogram allocation to avoid sparse multi-megabyte tables.
    if span > MAX_BUCKET_SPAN {
        let mut out = work.into_flat(total);
        out.sort_unstable_by(compare_scored24_path);
        return out;
    }

    // All-zero scores (e.g. pure negation `!bar`): zero-sort when indices are already ordered.
    if span == 0 && meta.max_score == 0 {
        let mut out = work.into_flat(total);
        if !meta.is_index_sorted {
            out.sort_unstable_by_key(|x| x.item_index);
        }
        return out;
    }

    let fits_u32 = total <= u32::MAX as usize;
    let len_stride = (meta.max_sort_len as usize) + 1;
    let dir_b = (meta.max_non_dir_pk as usize) + 1;
    let nb_pk = dir_b + 1;

    // Single positive score (`span == 0`, `min_score > 0`): 2-pass global parallel radix.
    if span == 0 {
        if meta.min_score > 0
            && meta.is_index_sorted
            && fits_u32
            && (meta.max_sort_len as usize) < MAX_LENGTH_BUCKETS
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
        sort_bucket_scored24_path(&mut out, meta.is_index_sorted, &mut scratch);
        return out;
    }

    let num_scores = (span as usize) + 1;
    let max_i64 = meta.max_score as i64;
    let score_hists = work.score_histograms(total, threads, num_scores, max_i64, |it| it.score);
    let (dense_map, counts, non_empty, max_bucket) = build_dense_score_map(&score_hists, num_scores);

    // Skewed positive scores: 2-pass global parallel radix (`sort_len`, then
    // `(dense_score, pathname_bucket)`); gated on `min_score > 0`.
    if meta.is_index_sorted
        && meta.min_score > 0
        && fits_u32
        && max_bucket.saturating_mul(4) >= total
        && (meta.max_sort_len as usize) < MAX_LENGTH_BUCKETS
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
    let is_idx_sorted = meta.is_index_sorted;
    sort_buckets_lpt(&mut ranked, &counts, threads, Vec::<Scored24>::new, |bucket, sc| {
        sort_bucket_scored24_path(bucket, is_idx_sorted, sc);
    });
    ranked
}

#[cfg(test)]
#[path = "compact_tests.rs"]
mod tests;
