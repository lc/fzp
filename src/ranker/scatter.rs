//! Shared parallel radix scatter, chunk grouping, histogram, and LPT bucket-sort primitives.
//!
//! All parallel writes into output buffers rely on one invariant: each worker first computes
//! exact per-bin counts over its read-only partition, then exclusive prefix sums over the
//! `(bin, worker)` table assign each `(worker, bin)` pair a strictly disjoint half-open range
//! `[offsets[w][b], offsets[w][b] + count[w][b])` covering `0..total` without gaps. Because
//! workers appear in ascending order within each bin and scan in input order, every scatter is
//! both data-race-free and stable.

use std::sync::Mutex;

/// Below this item count, direct comparison sort beats bucket allocation and scatter overhead.
pub(super) const DIRECT_SORT_THRESHOLD: usize = 4096;

/// Maximum score span `max_score - min_score` for counting buckets; larger spans fall back to
/// comparison sort to avoid allocating sparse multi-megabyte histograms.
pub(super) const MAX_BUCKET_SPAN: i64 = 65_536;

/// Maximum tiebreak key value (`< 2048`) for O(B) counting/radix sort (`sort_len`,
/// `pathname_tiebreak_key`, `match_end` for `Begin` tiebreak).
pub(super) const MAX_LENGTH_BUCKETS: usize = 2048;

/// Maximum 2D bucket table size for fused parallel radix scatter (`<= 64 KiB` for `u32` counts).
pub(super) const MAX_2D_BUCKETS: usize = 16_384;

/// Minimum item count before parallelizing scatter, copy, or LPT bucket sorting across threads.
pub(super) const PARALLEL_BUCKET_THRESHOLD: usize = 16_384;

/// Raw mutable pointer wrapper for parallel disjoint writes into a pre-allocated buffer.
///
/// # Safety contract
/// Callers must partition the backing allocation into strictly disjoint index ranges (here via
/// exclusive prefix sums over per-worker bin histograms) so no two threads ever write to the
/// same element, and every write stays within `0..total` where `total <= capacity`.
#[derive(Clone, Copy)]
pub(super) struct SendPtr<T>(pub(super) *mut T);

impl<T> SendPtr<T> {
    #[inline(always)]
    pub(super) fn as_ptr(self) -> *mut T {
        self.0
    }
}

// SAFETY: Concurrent writes through `SendPtr` are restricted to strictly disjoint index ranges
// computed by exclusive prefix sums over per-worker histograms; no element is aliased.
unsafe impl<T: Send> Send for SendPtr<T> {}
unsafe impl<T: Send> Sync for SendPtr<T> {}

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
pub(super) fn group_non_empty_chunks<T>(chunks: Vec<Vec<T>>, max_groups: usize) -> Vec<Vec<Vec<T>>> {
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
        if !cur.is_empty()
            && cur_len.saturating_add(clen) > target
            && groups.len() + 1 < max_groups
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

/// Flattens ordered groups of chunks into a single `Vec<T>`, using parallel disjoint copies and
/// parallel worker-thread drops when `total >= PARALLEL_BUCKET_THRESHOLD` and `groups.len() > 1`.
pub(super) fn merge_groups_flat<T: Copy + Send + Sync>(
    mut groups: Vec<Vec<Vec<T>>>,
    total: usize,
) -> Vec<T> {
    if total == 0 {
        return Vec::new();
    }
    if groups.len() == 1 && groups[0].len() == 1 {
        return groups.pop().unwrap().pop().unwrap();
    }
    if total < PARALLEL_BUCKET_THRESHOLD || groups.len() <= 1 {
        let mut out = Vec::with_capacity(total);
        for g in groups {
            for c in g {
                out.extend_from_slice(&c);
            }
        }
        return out;
    }

    let mut starts = Vec::with_capacity(groups.len());
    let mut acc = 0usize;
    for g in &groups {
        starts.push(acc);
        acc += g.iter().map(|c| c.len()).sum::<usize>();
    }
    debug_assert_eq!(acc, total);

    let mut out: Vec<T> = Vec::with_capacity(total);
    let out_ptr = SendPtr(out.as_mut_ptr());
    std::thread::scope(|s| {
        for (group, start) in groups.into_iter().zip(starts) {
            let p = out_ptr;
            s.spawn(move || {
                let mut pos = start;
                let base = p.as_ptr();
                for chunk in group {
                    let len = chunk.len();
                    if len > 0 {
                        // SAFETY: Exclusive prefix sum `starts` assigns this group a disjoint
                        // range `[start, start + group_len)` within `0..total` (`out.capacity()`).
                        unsafe {
                            std::ptr::copy_nonoverlapping(chunk.as_ptr(), base.add(pos), len);
                        }
                        pos += len;
                    }
                    drop(chunk);
                }
            });
        }
    });
    // SAFETY: Group prefix sums partition `0..total` completely, so every element is initialized.
    unsafe {
        out.set_len(total);
    }
    out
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

fn par_map<P: Sync, R: Send>(parts: &[P], f: impl Fn(&P) -> R + Sync) -> Vec<R> {
    if parts.is_empty() {
        return Vec::new();
    }
    if parts.len() == 1 {
        return vec![f(&parts[0])];
    }
    let fr = &f;
    std::thread::scope(|s| {
        let hs: Vec<_> = parts.iter().map(|p| s.spawn(move || fr(p))).collect();
        hs.into_iter().map(|h| h.join().unwrap()).collect()
    })
}

fn fold_par<P: Sync, M: Send>(
    parts: &[P],
    init: impl Fn() -> M + Sync,
    fold_part: impl Fn(&mut M, &P) + Sync,
    combine: impl Fn(&[M]) -> M,
) -> M {
    if parts.is_empty() {
        return init();
    }
    let metas = par_map(parts, |p| {
        let mut m = init();
        fold_part(&mut m, p);
        m
    });
    if metas.len() == 1 {
        metas.into_iter().next().unwrap()
    } else {
        combine(&metas)
    }
}

/// Folds slice partitions in parallel and merges partial accumulators in order via `combine`.
pub(super) fn fold_slices_parallel<T: Sync, M: Send>(
    slices: &[&[T]],
    init: impl Fn() -> M + Sync,
    fold_slice: impl Fn(&mut M, &[T]) + Sync,
    combine: impl Fn(&[M]) -> M,
) -> M {
    fold_par(slices, init, |m: &mut M, &sl| fold_slice(m, sl), combine)
}

/// Folds chunk-group partitions in parallel and merges partial accumulators in order via `combine`.
pub(super) fn fold_groups_parallel<T: Sync, M: Send>(
    groups: &[Vec<Vec<T>>],
    init: impl Fn() -> M + Sync,
    fold_slice: impl Fn(&mut M, &[T]) + Sync,
    combine: impl Fn(&[M]) -> M,
) -> M {
    fold_par(
        groups,
        init,
        |m: &mut M, g| {
            for c in g {
                fold_slice(m, c);
            }
        },
        combine,
    )
}

/// Computes per-slice `usize` histograms in parallel for `key_fn`.
pub(super) fn histogram_slices_usize<T: Sync>(
    slices: &[&[T]],
    num_bins: usize,
    key_fn: impl Fn(&T) -> usize + Sync,
) -> Vec<Vec<usize>> {
    par_map(slices, |&sl| {
        let mut h = vec![0usize; num_bins];
        for it in sl {
            h[key_fn(it)] += 1;
        }
        h
    })
}

/// Computes per-group `usize` histograms in parallel for `key_fn`.
pub(super) fn histogram_groups_usize<T: Sync>(
    groups: &[Vec<Vec<T>>],
    num_bins: usize,
    key_fn: impl Fn(&T) -> usize + Sync,
) -> Vec<Vec<usize>> {
    par_map(groups, |g| {
        let mut h = vec![0usize; num_bins];
        for c in g {
            for it in c {
                h[key_fn(it)] += 1;
            }
        }
        h
    })
}

fn prefix_sums_u32(
    hists: &[Vec<u32>],
    num_bins: usize,
    total: usize,
) -> (Vec<Vec<usize>>, Vec<usize>) {
    let num_parts = hists.len();
    let mut counts = vec![0usize; num_bins];
    let mut offsets = vec![vec![0usize; num_bins]; num_parts];
    let mut acc = 0usize;
    for k in 0..num_bins {
        let mut kc = 0usize;
        for p in 0..num_parts {
            offsets[p][k] = acc;
            let v = hists[p][k] as usize;
            acc += v;
            kc += v;
        }
        counts[k] = kc;
    }
    debug_assert_eq!(acc, total);
    (offsets, counts)
}

fn prefix_sums_usize(hists: &[Vec<usize>], num_bins: usize, total: usize) -> Vec<Vec<usize>> {
    let num_parts = hists.len();
    let mut offsets = vec![vec![0usize; num_bins]; num_parts];
    let mut acc = 0usize;
    for k in 0..num_bins {
        for p in 0..num_parts {
            offsets[p][k] = acc;
            acc += hists[p][k];
        }
    }
    debug_assert_eq!(acc, total);
    offsets
}

/// # Safety
/// Every write index `wp[key_fn(item)]` must lie inside a writable, non-aliasing allocation
/// rooted at `ptr` and must not collide with any concurrent writer.
#[inline]
unsafe fn scatter_slice_into<T: Copy, F: Fn(&T) -> usize>(
    slice: &[T],
    mut wp: Vec<usize>,
    ptr: *mut T,
    key_fn: &F,
) {
    for &item in slice {
        let k = key_fn(&item);
        let pos = wp[k];
        ptr.add(pos).write(item);
        wp[k] = pos + 1;
    }
}

/// # Safety
/// Same disjoint-write contract as `scatter_slice_into`, additionally dropping each chunk as soon
/// as its items are scattered to parallelize deallocation.
#[inline]
unsafe fn scatter_group_into<T: Copy, F: Fn(&T) -> usize>(
    group: Vec<Vec<T>>,
    mut wp: Vec<usize>,
    ptr: *mut T,
    key_fn: &F,
) {
    for chunk in group {
        for &item in &chunk {
            let k = key_fn(&item);
            let pos = wp[k];
            ptr.add(pos).write(item);
            wp[k] = pos + 1;
        }
        drop(chunk);
    }
}

fn scatter_groups_with_offsets<T: Copy + Send + Sync, F: Fn(&T) -> usize + Sync>(
    groups: Vec<Vec<Vec<T>>>,
    mut offsets: Vec<Vec<usize>>,
    total: usize,
    key_fn: F,
) -> Vec<T> {
    let num_groups = groups.len();
    debug_assert_eq!(num_groups, offsets.len());
    let mut out: Vec<T> = Vec::with_capacity(total);
    if num_groups <= 1 {
        let group = groups.into_iter().next().unwrap();
        let wp = offsets.pop().unwrap();
        // SAFETY: Exclusive prefix sums over exact bin counts partition `0..total` (`out.capacity()`).
        unsafe {
            scatter_group_into(group, wp, out.as_mut_ptr(), &key_fn);
        }
    } else {
        let rp = SendPtr(out.as_mut_ptr());
        let kf = &key_fn;
        std::thread::scope(|s| {
            for (group, wp) in groups.into_iter().zip(offsets) {
                let p = rp;
                s.spawn(move || {
                    // SAFETY: Exclusive prefix sums assign worker `g` the disjoint sub-ranges
                    // `[offsets[g][k], offsets[g][k] + count[g][k])`, all inside `0..total`.
                    unsafe {
                        scatter_group_into(group, wp, p.as_ptr(), kf);
                    }
                });
            }
        });
    }
    // SAFETY: Per-group exclusive prefix-sum ranges cover `0..total` without gaps or overlap.
    unsafe {
        out.set_len(total);
    }
    out
}

/// # Safety
/// `dst_ptr` must point to a writable allocation of at least `total` elements of `T` that does
/// not alias any slice in `slices`, and `offsets` must hold the exact exclusive prefix sums of
/// `key_fn` bin counts over `slices`.
unsafe fn scatter_slices_with_offsets<T: Copy + Send + Sync, F: Fn(&T) -> usize + Sync>(
    slices: &[&[T]],
    dst_ptr: SendPtr<T>,
    mut offsets: Vec<Vec<usize>>,
    key_fn: F,
) {
    let ns = slices.len();
    debug_assert_eq!(ns, offsets.len());
    if ns <= 1 {
        scatter_slice_into(slices[0], offsets.pop().unwrap(), dst_ptr.as_ptr(), &key_fn);
    } else {
        let kf = &key_fn;
        std::thread::scope(|s| {
            for (&sl, wp) in slices.iter().zip(offsets) {
                let p = dst_ptr;
                s.spawn(move || {
                    // SAFETY: Exclusive prefix sums assign slice `c` the disjoint sub-ranges
                    // `[offsets[c][k], offsets[c][k] + count[c][k])` in caller's non-aliasing buffer.
                    unsafe {
                        scatter_slice_into(sl, wp, p.as_ptr(), kf);
                    }
                });
            }
        });
    }
}

/// Parallel 1D/2D radix scatter from read-only slice partitions into a raw destination buffer
/// (either uninitialized `Vec` spare capacity or a disjoint `&mut [T]`).
/// Requires `total <= u32::MAX as usize` so per-partition `u32` histograms cannot overflow.
///
/// # Safety
/// `dst_ptr` must point to a valid writable allocation of at least `total` elements of `T` that
/// does not alias any slice in `slices`.
pub(super) unsafe fn scatter_slices_into_raw<T: Copy + Send + Sync, F: Fn(&T) -> usize + Sync>(
    slices: &[&[T]],
    dst_ptr: SendPtr<T>,
    total: usize,
    num_bins: usize,
    key_fn: F,
) -> Vec<usize> {
    if slices.is_empty() || total == 0 {
        return vec![0usize; num_bins];
    }
    debug_assert!(total <= u32::MAX as usize);
    let hists = par_map(slices, |&sl| {
        let mut h = vec![0u32; num_bins];
        for it in sl {
            h[key_fn(it)] += 1;
        }
        h
    });
    let (offsets, counts) = prefix_sums_u32(&hists, num_bins, total);
    scatter_slices_with_offsets(slices, dst_ptr, offsets, key_fn);
    counts
}

/// Allocates a `Vec<T>` of capacity `total` and scatters `slices` into it by `key_fn`.
/// Requires `total <= u32::MAX as usize` so per-partition `u32` histograms cannot overflow.
pub(super) fn scatter_slices_to_vec<T: Copy + Send + Sync, F: Fn(&T) -> usize + Sync>(
    slices: &[&[T]],
    total: usize,
    num_bins: usize,
    key_fn: F,
) -> (Vec<T>, Vec<usize>) {
    let mut out: Vec<T> = Vec::with_capacity(total);
    // SAFETY: `out` is a fresh non-aliasing allocation with capacity `>= total`;
    // `scatter_slices_into_raw` initializes every index in `0..total` once via prefix sums.
    let counts = unsafe {
        let c = scatter_slices_into_raw(slices, SendPtr(out.as_mut_ptr()), total, num_bins, key_fn);
        out.set_len(total);
        c
    };
    (out, counts)
}

/// Parallel 1D/2D radix scatter from owned chunk groups into a freshly allocated `Vec<T>`,
/// dropping each source chunk on its worker thread after scattering.
/// Requires `total <= u32::MAX as usize` so per-group `u32` histograms cannot overflow.
pub(super) fn scatter_groups_by_key<T: Copy + Send + Sync, F: Fn(&T) -> usize + Sync>(
    groups: Vec<Vec<Vec<T>>>,
    total: usize,
    num_bins: usize,
    key_fn: F,
) -> (Vec<T>, Vec<usize>) {
    if groups.is_empty() || total == 0 {
        return (Vec::new(), vec![0usize; num_bins]);
    }
    debug_assert!(total <= u32::MAX as usize);
    let hists = par_map(&groups, |g| {
        let mut h = vec![0u32; num_bins];
        for c in g {
            for it in c {
                h[key_fn(it)] += 1;
            }
        }
        h
    });
    let (offsets, counts) = prefix_sums_u32(&hists, num_bins, total);
    let out = scatter_groups_with_offsets(groups, offsets, total, key_fn);
    (out, counts)
}

/// Parallel scatter from slice partitions into a new `Vec<T>` reusing precomputed `usize` hists.
pub(super) fn scatter_slices_with_hists_to_vec<T: Copy + Send + Sync, F: Fn(&T) -> usize + Sync>(
    slices: &[&[T]],
    total: usize,
    hists: &[Vec<usize>],
    key_fn: F,
) -> Vec<T> {
    if slices.is_empty() || hists.is_empty() || total == 0 {
        return Vec::new();
    }
    let num_bins = hists[0].len();
    debug_assert_eq!(slices.len(), hists.len());
    debug_assert!(hists.iter().all(|h| h.len() == num_bins));
    let offsets = prefix_sums_usize(hists, num_bins, total);
    let mut out: Vec<T> = Vec::with_capacity(total);
    // SAFETY: `out` is a fresh non-aliasing allocation with capacity `>= total`, and `offsets`
    // are exact exclusive prefix sums over `hists` covering `0..total`.
    unsafe {
        scatter_slices_with_offsets(slices, SendPtr(out.as_mut_ptr()), offsets, key_fn);
        out.set_len(total);
    }
    out
}

/// Parallel scatter from chunk groups into a new `Vec<T>` reusing precomputed `usize` hists.
pub(super) fn scatter_groups_with_hists<T: Copy + Send + Sync, F: Fn(&T) -> usize + Sync>(
    groups: Vec<Vec<Vec<T>>>,
    total: usize,
    hists: &[Vec<usize>],
    key_fn: F,
) -> Vec<T> {
    if groups.is_empty() || hists.is_empty() || total == 0 {
        return Vec::new();
    }
    let num_bins = hists[0].len();
    debug_assert_eq!(groups.len(), hists.len());
    debug_assert!(hists.iter().all(|h| h.len() == num_bins));
    let offsets = prefix_sums_usize(hists, num_bins, total);
    scatter_groups_with_offsets(groups, offsets, total, key_fn)
}

#[inline]
fn split_slices<T>(v: &[T], total: usize, threads: usize) -> Vec<&[T]> {
    v.chunks(total.div_ceil(threads).max(1)).collect()
}

/// Unified owned chunk source handling both a single large chunk (sliced across threads) and
/// multi-chunk worker outputs (grouped up to `threads` and dropped in parallel on workers).
pub(super) enum SourceChunks<T> {
    Single(Vec<T>),
    Multi(Vec<Vec<Vec<T>>>),
}

impl<T: Copy + Send + Sync> SourceChunks<T> {
    pub(super) fn from_non_empty_chunks(mut chunks: Vec<Vec<T>>, threads: usize) -> Self {
        if chunks.len() == 1 {
            Self::Single(chunks.pop().unwrap())
        } else {
            Self::Multi(group_non_empty_chunks(chunks, threads))
        }
    }

    pub(super) fn into_flat(self, total: usize) -> Vec<T> {
        match self {
            Self::Single(v) => v,
            Self::Multi(groups) => merge_groups_flat(groups, total),
        }
    }

    pub(super) fn fold_partitions<M: Send>(
        &self,
        total: usize,
        threads: usize,
        init: impl Fn() -> M + Sync,
        fold_slice: impl Fn(&mut M, &[T]) + Sync,
        combine: impl Fn(&[M]) -> M,
    ) -> M {
        match self {
            Self::Single(v) => {
                fold_slices_parallel(&split_slices(v, total, threads), init, fold_slice, combine)
            }
            Self::Multi(groups) => fold_groups_parallel(groups, init, fold_slice, combine),
        }
    }

    pub(super) fn score_histograms(
        &self,
        total: usize,
        threads: usize,
        num_scores: usize,
        max_i64: i64,
        score_fn: impl Fn(&T) -> i32 + Sync,
    ) -> Vec<Vec<usize>> {
        let bin = |it: &T| (max_i64 - score_fn(it) as i64) as usize;
        match self {
            Self::Single(v) => {
                histogram_slices_usize(&split_slices(v, total, threads), num_scores, bin)
            }
            Self::Multi(groups) => histogram_groups_usize(groups, num_scores, bin),
        }
    }

    pub(super) fn scatter_with_hists(
        self,
        total: usize,
        threads: usize,
        hists: &[Vec<usize>],
        key_fn: impl Fn(&T) -> usize + Sync,
    ) -> Vec<T> {
        match self {
            Self::Single(v) => {
                let slices = split_slices(&v, total, threads);
                let out = scatter_slices_with_hists_to_vec(&slices, total, hists, key_fn);
                drop(v);
                out
            }
            Self::Multi(groups) => scatter_groups_with_hists(groups, total, hists, key_fn),
        }
    }
}

/// Parallel 1D/2D radix scatter from a `SourceChunks<T>` into a freshly allocated `Vec<T>`,
/// slicing single chunks across `threads` or scattering multi-chunk groups with parallel drops.
/// Requires `total <= u32::MAX as usize` so per-partition `u32` histograms cannot overflow.
pub(super) fn scatter_source_by_key<T: Copy + Send + Sync, F: Fn(&T) -> usize + Sync>(
    source: SourceChunks<T>,
    total: usize,
    threads: usize,
    num_bins: usize,
    key_fn: F,
) -> (Vec<T>, Vec<usize>) {
    match source {
        SourceChunks::Single(v) => {
            let slices = split_slices(&v, total, threads);
            let result = scatter_slices_to_vec(&slices, total, num_bins, key_fn);
            drop(v);
            result
        }
        SourceChunks::Multi(groups) => scatter_groups_by_key(groups, total, num_bins, key_fn),
    }
}

fn exclusive_prefix_sums_1d(counts: &[usize], expected_total: usize) -> Vec<usize> {
    let mut wp = vec![0usize; counts.len()];
    let mut acc = 0usize;
    for (slot, &c) in wp.iter_mut().zip(counts) {
        *slot = acc;
        acc += c;
    }
    debug_assert_eq!(acc, expected_total);
    wp
}

/// Stable single-threaded O(N + B) counting scatter from `src` into `scratch`.
#[inline]
pub(super) fn counting_scatter_to_vec<T: Copy>(
    src: &[T],
    scratch: &mut Vec<T>,
    counts: &[usize],
    key_fn: impl Fn(&T) -> usize,
) {
    let len = src.len();
    let wp = exclusive_prefix_sums_1d(counts, len);
    scratch.clear();
    if scratch.capacity() < len {
        scratch.reserve(len);
    }
    // SAFETY: Exclusive prefix sums over exact bin counts map every item to a unique index in
    // `0..len` (`len <= scratch.capacity()`), initializing all `len` slots once.
    unsafe {
        scatter_slice_into(src, wp, scratch.as_mut_ptr(), &key_fn);
        scratch.set_len(len);
    }
}

/// Stable single-threaded O(N + B) counting scatter from `src` into `dst`.
#[inline]
pub(super) fn counting_scatter_into_slice<T: Copy>(
    src: &[T],
    dst: &mut [T],
    counts: &[usize],
    key_fn: impl Fn(&T) -> usize,
) {
    debug_assert_eq!(src.len(), dst.len());
    let wp = exclusive_prefix_sums_1d(counts, dst.len());
    // SAFETY: Exclusive prefix sums over exact bin counts map every item to a unique index in
    // `0..dst.len()`, and `src`/`dst` are disjoint borrows.
    unsafe {
        scatter_slice_into(src, wp, dst.as_mut_ptr(), &key_fn);
    }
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
                        let mut g = q.lock().unwrap();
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
