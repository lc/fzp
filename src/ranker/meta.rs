//! Safe ranking metadata, chunk grouping, histogram helpers, and LPT bucket scheduling.

use std::sync::Mutex;

use super::scatter::{
    counting_scatter_into_slice, counting_scatter_to_vec, MAX_LENGTH_BUCKETS,
    PARALLEL_BUCKET_THRESHOLD,
};

#[inline]
pub(super) fn available_threads() -> usize {
    std::thread::available_parallelism()
        .map(|p| p.get())
        .unwrap_or(4)
}

#[inline]
pub(super) fn resolve_threads(total: usize) -> usize {
    if total < PARALLEL_BUCKET_THRESHOLD {
        1
    } else {
        available_threads().min(total.div_ceil(4096)).max(1)
    }
}

/// Copies `src` into `dst` in parallel across `threads` disjoint slices when large.
pub(super) fn parallel_copy_from_slice<T: Copy + Send + Sync>(
    dst: &mut [T],
    src: &[T],
    threads: usize,
) {
    debug_assert_eq!(dst.len(), src.len());
    let n = dst.len();
    if n < PARALLEL_BUCKET_THRESHOLD || threads <= 1 {
        dst.copy_from_slice(src);
        return;
    }
    let chunk_size = n.div_ceil(threads);
    std::thread::scope(|s| {
        for (d, sr) in dst.chunks_mut(chunk_size).zip(src.chunks(chunk_size)) {
            s.spawn(move || d.copy_from_slice(sr));
        }
    });
}

/// Contiguously groups non-empty `chunks` into at most `max_groups` balanced groups,
/// preserving exact chunk order so stability across chunks is maintained.
pub(super) fn group_non_empty_chunks<T>(
    chunks: Vec<Vec<T>>,
    max_groups: usize,
) -> Vec<Vec<Vec<T>>> {
    let max_groups = max_groups.max(1);
    if chunks.len() <= max_groups {
        return chunks.into_iter().map(|c| vec![c]).collect();
    }
    let total: usize = chunks.iter().map(|c| c.len()).sum();
    let target = total.div_ceil(max_groups).max(1);
    let mut groups: Vec<Vec<Vec<T>>> = Vec::with_capacity(max_groups);
    let mut cur: Vec<Vec<T>> = Vec::new();
    let mut cur_len = 0usize;

    for chunk in chunks {
        let clen = chunk.len();
        if !cur.is_empty() && cur_len.saturating_add(clen) > target && groups.len() + 1 < max_groups
        {
            groups.push(std::mem::take(&mut cur));
            cur_len = 0;
        }
        cur.push(chunk);
        cur_len += clen;
    }
    if !cur.is_empty() {
        groups.push(cur);
    }
    groups
}

/// Maps non-empty score buckets to dense indices `0..non_empty` using `Vec<u32>` (with `u32::MAX`
/// sentinel) so `span == 65_536` (`65_537` buckets) never wraps `u16`.
/// Returns `(dense_map, counts, non_empty, max_bucket)`.
pub(super) fn build_dense_score_map(
    score_hists: &[Vec<usize>],
    num_scores: usize,
) -> (Vec<u32>, Vec<usize>, usize, usize) {
    let mut dense_map = vec![u32::MAX; num_scores];
    let mut counts = vec![0usize; num_scores];
    let mut non_empty = 0u32;
    let mut max_bucket = 0usize;

    for b in 0..num_scores {
        let mut bc = 0usize;
        for h in score_hists {
            bc += h[b];
        }
        counts[b] = bc;
        if bc > 0 {
            dense_map[b] = non_empty;
            non_empty += 1;
            max_bucket = max_bucket.max(bc);
        }
    }
    (dense_map, counts, non_empty as usize, max_bucket)
}

/// Common score, sort-length, and index-monotonicity metadata folded across chunk partitions.
#[derive(Clone, Copy)]
pub(super) struct CoreMeta {
    pub(super) min_score: i32,
    pub(super) max_score: i32,
    pub(super) max_sort_len: u32,
    pub(super) is_sorted: bool,
    pub(super) first_key: u32,
    pub(super) last_key: u32,
    pub(super) count: usize,
}

impl CoreMeta {
    #[inline]
    pub(super) fn empty() -> Self {
        Self {
            min_score: i32::MAX,
            max_score: i32::MIN,
            max_sort_len: 0,
            is_sorted: true,
            first_key: 0,
            last_key: 0,
            count: 0,
        }
    }

    #[inline(always)]
    pub(super) fn fold_slice<T: Copy>(
        &mut self,
        slice: &[T],
        score: impl Fn(&T) -> i32,
        sort_len: impl Fn(&T) -> u32,
        order_key: impl Fn(&T) -> u32,
        mut extra: impl FnMut(&T),
    ) {
        if slice.is_empty() {
            return;
        }
        let first_k = order_key(&slice[0]);
        if self.count == 0 {
            self.first_key = first_k;
        } else if first_k < self.last_key {
            self.is_sorted = false;
        }
        let mut prev_k = first_k;
        let mut min_s = self.min_score;
        let mut max_s = self.max_score;
        let mut max_sl = self.max_sort_len;
        let mut sorted = self.is_sorted;

        for (i, item) in slice.iter().enumerate() {
            let s = score(item);
            let sl = sort_len(item);
            if s < min_s {
                min_s = s;
            }
            if s > max_s {
                max_s = s;
            }
            if sl > max_sl {
                max_sl = sl;
            }
            extra(item);
            if i > 0 {
                let k = order_key(item);
                if k < prev_k {
                    sorted = false;
                }
                prev_k = k;
            }
        }

        self.min_score = min_s;
        self.max_score = max_s;
        self.max_sort_len = max_sl;
        self.is_sorted = sorted;
        self.last_key = prev_k;
        self.count += slice.len();
    }

    /// Merges `other` (which follows `self` in input order) into `self`.
    #[inline(always)]
    pub(super) fn merge_from(&mut self, other: &Self) {
        if other.count == 0 {
            return;
        }
        if self.count == 0 {
            *self = *other;
            return;
        }
        if other.first_key < self.last_key {
            self.is_sorted = false;
        }
        self.min_score = self.min_score.min(other.min_score);
        self.max_score = self.max_score.max(other.max_score);
        self.max_sort_len = self.max_sort_len.max(other.max_sort_len);
        self.is_sorted &= other.is_sorted;
        self.last_key = other.last_key;
        self.count += other.count;
    }
}

/// Folds a slice of partition metadata in order using `merge_into`.
#[inline]
pub(super) fn combine_partition_metas<M: Copy>(
    metas: &[M],
    empty: M,
    is_non_empty: impl Fn(&M) -> bool,
    mut merge_into: impl FnMut(&mut M, &M),
) -> M {
    let mut out = empty;
    let mut initialized = false;
    for m in metas {
        if !is_non_empty(m) {
            continue;
        }
        if !initialized {
            out = *m;
            initialized = true;
        } else {
            merge_into(&mut out, m);
        }
    }
    out
}

/// Stable single-pass counting sort over `bucket` when `max(key) < MAX_LENGTH_BUCKETS`.
#[inline]
pub(super) fn try_counting_sort_1d<T: Copy>(
    bucket: &mut [T],
    scratch: &mut Vec<T>,
    key_fn: impl Fn(&T) -> usize,
) -> bool {
    let max_k = bucket.iter().map(&key_fn).max().unwrap_or(0);
    if max_k >= MAX_LENGTH_BUCKETS {
        return false;
    }
    let mut counts = vec![0usize; max_k + 1];
    for item in bucket.iter() {
        counts[key_fn(item)] += 1;
    }
    counting_scatter_to_vec(bucket, scratch, &counts, key_fn);
    bucket.copy_from_slice(&scratch[..bucket.len()]);
    true
}

/// Stable 2-pass LSB ping-pong counting sort (`bucket -> scratch` by `lsb_key`, then
/// `scratch -> bucket` by `msb_key`) when both key ranges fit under `MAX_LENGTH_BUCKETS`.
#[inline]
pub(super) fn try_counting_sort_2pass_path<T: Copy>(
    bucket: &mut [T],
    scratch: &mut Vec<T>,
    sort_len_fn: impl Fn(&T) -> u32,
    pathname_key_fn: impl Fn(&T) -> u32,
) -> bool {
    let mut max_len = 0u32;
    let mut max_pk = 0u32;
    for item in bucket.iter() {
        max_len = max_len.max(sort_len_fn(item));
        let pk = pathname_key_fn(item);
        if pk != u32::MAX && pk > max_pk {
            max_pk = pk;
        }
    }
    if (max_len as usize) >= MAX_LENGTH_BUCKETS || (max_pk as usize) >= MAX_LENGTH_BUCKETS {
        return false;
    }
    let dir_b = (max_pk as usize) + 1;
    let mut cl = vec![0usize; (max_len as usize) + 1];
    let mut cp = vec![0usize; dir_b + 1];
    for item in bucket.iter() {
        cl[sort_len_fn(item) as usize] += 1;
        let pk = pathname_key_fn(item);
        let b = if pk == u32::MAX { dir_b } else { pk as usize };
        cp[b] += 1;
    }
    let len = bucket.len();
    counting_scatter_to_vec(bucket, scratch, &cl, |it| sort_len_fn(it) as usize);
    counting_scatter_into_slice(&scratch[..len], bucket, &cp, |it| {
        let pk = pathname_key_fn(it);
        if pk == u32::MAX {
            dir_b
        } else {
            pk as usize
        }
    });
    true
}

/// Splits `items` into disjoint buckets by `counts` and sorts non-trivial buckets (`len > 1`)
/// in longest-processing-time-first order across up to `threads` workers.
pub(super) fn sort_buckets_lpt<T: Send, S>(
    items: &mut [T],
    counts: &[usize],
    threads: usize,
    init_scratch: impl Fn() -> S + Sync,
    sort_bucket: impl Fn(&mut [T], &mut S) + Sync,
) {
    let n = items.len();
    let mut work: Vec<&mut [T]> = Vec::new();
    let mut rest = items;
    for &len in counts {
        if len == 0 {
            continue;
        }
        let (head, tail) = rest.split_at_mut(len);
        rest = tail;
        if len > 1 {
            work.push(head);
        }
    }
    if work.is_empty() {
        return;
    }

    if n < PARALLEL_BUCKET_THRESHOLD || work.len() <= 1 || threads <= 1 {
        let mut scratch = init_scratch();
        for bucket in work {
            sort_bucket(bucket, &mut scratch);
        }
        return;
    }

    // LPT: sort ascending so `.pop()` dispatches the largest buckets first.
    work.sort_unstable_by_key(|b| b.len());
    let num_threads = threads.min(work.len()).max(1);
    let queue = Mutex::new(work);
    let init_ref = &init_scratch;
    let sort_ref = &sort_bucket;
    std::thread::scope(|s| {
        for _ in 0..num_threads {
            let q = &queue;
            s.spawn(move || {
                let mut scratch = init_ref();
                loop {
                    let next = {
                        let mut g = q.lock().expect("ranker bucket queue mutex poisoned");
                        g.pop()
                    };
                    let Some(bucket) = next else {
                        break;
                    };
                    sort_ref(bucket, &mut scratch);
                }
            });
        }
    });
}
