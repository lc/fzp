//! O(N) histogram + 3-way partition and L1d bounded-heap top-K ranker for TUI viewports.

use std::cmp::Ordering;

use crate::domain::{ScoredItem, TiebreakCriterion};
use crate::ranker::bucket::bucket_sort_descending;
use crate::ranker::scatter::{DIRECT_SORT_THRESHOLD, MAX_BUCKET_SPAN};
use crate::ranker::{compare_scored_items, compare_tiebreaks_only};

/// Re-export of `BucketRanker`, which implements `rank_top_k` via `rank_top_k_histogram`.
pub use crate::ranker::bucket::BucketRanker as TopKRanker;

/// Upper bound on `n` for the L1d-resident bounded-heap + cycle-safe `2n`-write fast path.
const SMALL_K_HEAP_MAX: usize = 512;
/// Minimum total item count before preferring the bounded-heap fast path over histogram DNF.
const SMALL_K_MIN_TOTAL: usize = 8192;

/// Bounded max-heap storing up to `k` best `ScoredItem`s (with the **worst** among the top `k`
/// at index `0` so non-contending items reject in a single `item.score < worst.score` check).
pub(crate) struct TopKHeap {
    k: usize,
    items: Vec<ScoredItem>,
}

impl TopKHeap {
    #[inline]
    pub(crate) fn new(k: usize) -> Self {
        Self {
            k,
            items: Vec::with_capacity(k),
        }
    }

    /// Returns the score of the worst item currently in the full heap, or `None` if not full.
    #[inline]
    pub(crate) fn worst_score(&self) -> Option<i32> {
        if self.k > 0 && self.items.len() >= self.k {
            Some(self.items[0].score)
        } else {
            None
        }
    }

    #[inline]
    pub(crate) fn push(&mut self, item: ScoredItem, tiebreaks: &[TiebreakCriterion]) {
        if self.k == 0 {
            return;
        }
        if self.items.len() < self.k {
            self.items.push(item);
            let last = self.items.len() - 1;
            sift_up_scored(&mut self.items, last, tiebreaks);
            return;
        }
        let worst = &self.items[0];
        // Fast reject: strictly lower score can never displace the worst top-K item.
        if item.score < worst.score {
            return;
        }
        if item.score == worst.score
            && compare_tiebreaks_only(&item, worst, tiebreaks) != Ordering::Less
        {
            return;
        }
        self.items[0] = item;
        sift_down_scored(&mut self.items, 0, tiebreaks);
    }

    /// Folds all items from `other` into this heap.
    pub(crate) fn merge_slice(&mut self, other: &[ScoredItem], tiebreaks: &[TiebreakCriterion]) {
        for &item in other {
            self.push(item, tiebreaks);
        }
    }

    /// Consumes the heap and returns the top items sorted in exact `fzf` rank order.
    pub(crate) fn into_sorted_vec(mut self, tiebreaks: &[TiebreakCriterion]) -> Vec<ScoredItem> {
        self.items
            .sort_unstable_by(|a, b| compare_scored_items(a, b, tiebreaks));
        self.items
    }
}

/// Returns `true` iff `a` ranks **worse** than `b` (so `a` should sit higher in the max-heap).
#[inline]
fn is_worse(a: &ScoredItem, b: &ScoredItem, tiebreaks: &[TiebreakCriterion]) -> bool {
    compare_scored_items(a, b, tiebreaks) == Ordering::Greater
}

#[inline]
fn sift_up_scored(heap: &mut [ScoredItem], mut idx: usize, tiebreaks: &[TiebreakCriterion]) {
    while idx > 0 {
        let parent = (idx - 1) >> 1;
        if is_worse(&heap[idx], &heap[parent], tiebreaks) {
            heap.swap(idx, parent);
            idx = parent;
        } else {
            break;
        }
    }
}

#[inline]
fn sift_down_scored(heap: &mut [ScoredItem], mut idx: usize, tiebreaks: &[TiebreakCriterion]) {
    let len = heap.len();
    loop {
        let left = (idx << 1) + 1;
        if left >= len {
            break;
        }
        let right = left + 1;
        let mut worst = left;
        if right < len && is_worse(&heap[right], &heap[left], tiebreaks) {
            worst = right;
        }
        if is_worse(&heap[worst], &heap[idx], tiebreaks) {
            heap.swap(idx, worst);
            idx = worst;
        } else {
            break;
        }
    }
}

#[inline]
fn sift_up_indexed(
    heap: &mut [(ScoredItem, usize)],
    mut idx: usize,
    tiebreaks: &[TiebreakCriterion],
) {
    while idx > 0 {
        let parent = (idx - 1) >> 1;
        if is_worse(&heap[idx].0, &heap[parent].0, tiebreaks) {
            heap.swap(idx, parent);
            idx = parent;
        } else {
            break;
        }
    }
}

#[inline]
fn sift_down_indexed(
    heap: &mut [(ScoredItem, usize)],
    mut idx: usize,
    tiebreaks: &[TiebreakCriterion],
) {
    let len = heap.len();
    loop {
        let left = (idx << 1) + 1;
        if left >= len {
            break;
        }
        let right = left + 1;
        let mut worst = left;
        if right < len && is_worse(&heap[right].0, &heap[left].0, tiebreaks) {
            worst = right;
        }
        if is_worse(&heap[worst].0, &heap[idx].0, tiebreaks) {
            heap.swap(idx, worst);
            idx = worst;
        } else {
            break;
        }
    }
}

/// Single read-only scan into an L1d-resident max-heap of size `n <= 512`, followed by
/// cycle-safe `<= 2n`-write placement into `items[..n]` preserving the exact multiset of `items`.
fn rank_top_k_small_heap(
    items: &mut [ScoredItem],
    n: usize,
    tiebreaks: &[TiebreakCriterion],
) -> usize {
    let mut heap: Vec<(ScoredItem, usize)> = Vec::with_capacity(n);
    for (idx, &item) in items.iter().enumerate().take(n) {
        heap.push((item, idx));
        let last = heap.len() - 1;
        sift_up_indexed(&mut heap, last, tiebreaks);
    }

    for (idx, &item) in items.iter().enumerate().skip(n) {
        let worst = &heap[0].0;
        if item.score < worst.score {
            continue;
        }
        if item.score == worst.score
            && compare_tiebreaks_only(&item, worst, tiebreaks) != Ordering::Less
        {
            continue;
        }
        heap[0] = (item, idx);
        sift_down_indexed(&mut heap, 0, tiebreaks);
    }

    heap.sort_unstable_by(|a, b| compare_scored_items(&a.0, &b.0, tiebreaks));

    // Cycle-safe `<= 2n`-write placement:
    // Every displaced non-winner in `0..n` moves into a disjoint hole vacated by a winner in `n..`.
    let mut winner_in_prefix = [false; SMALL_K_HEAP_MAX];
    let mut holes: Vec<usize> = Vec::with_capacity(n);
    for &(_, orig_idx) in &heap {
        if orig_idx < n {
            winner_in_prefix[orig_idx] = true;
        } else {
            holes.push(orig_idx);
        }
    }

    let mut hole_iter = holes.into_iter();
    for (slot, &occupied_by_winner) in winner_in_prefix.iter().enumerate().take(n) {
        if !occupied_by_winner {
            let dst = hole_iter
                .next()
                .expect("displaced prefix count equals out-of-prefix winner count");
            items[dst] = items[slot];
        }
    }
    debug_assert!(hole_iter.next().is_none());

    for (dst, (winner, _)) in heap.into_iter().enumerate() {
        items[dst] = winner;
    }

    n
}

/// Core O(N) histogram + 3-way partition top-K selection with a small-K L1d heap fast path.
pub(crate) fn rank_top_k_histogram(
    items: &mut [ScoredItem],
    k: usize,
    tiebreaks: &[TiebreakCriterion],
    sort: bool,
) -> usize {
    let total = items.len();
    let n = k.min(total);
    if n == 0 || total <= 1 {
        return n;
    }

    if !sort {
        if !items.windows(2).all(|w| w[0].item_index <= w[1].item_index) {
            if n < total {
                items.select_nth_unstable_by_key(n - 1, |x| x.item_index);
            }
            items[..n].sort_unstable_by_key(|x| x.item_index);
        }
        return n;
    }

    if n == total {
        bucket_sort_descending(items, tiebreaks);
        return n;
    }

    if total <= DIRECT_SORT_THRESHOLD {
        items.select_nth_unstable_by(n - 1, |a, b| compare_scored_items(a, b, tiebreaks));
        items[..n].sort_unstable_by(|a, b| compare_scored_items(a, b, tiebreaks));
        return n;
    }

    if n <= SMALL_K_HEAP_MAX && total >= SMALL_K_MIN_TOTAL {
        return rank_top_k_small_heap(items, n, tiebreaks);
    }

    // Fused single pass for min/max score, all-zero match_end, and index monotonicity.
    let mut min_score = items[0].score;
    let mut max_score = items[0].score;
    let mut all_end_zero = items[0].match_end == 0;
    let mut index_sorted = true;
    let mut prev_index = items[0].item_index;
    for item in &items[1..] {
        let s = item.score;
        if s < min_score {
            min_score = s;
        } else if s > max_score {
            max_score = s;
        }
        all_end_zero &= item.match_end == 0;
        index_sorted &= prev_index <= item.item_index;
        prev_index = item.item_index;
    }

    let span = (max_score as i64) - (min_score as i64);
    if span == 0 {
        if max_score == 0 && all_end_zero {
            if !index_sorted {
                items.select_nth_unstable_by_key(n - 1, |x| x.item_index);
                items[..n].sort_unstable_by_key(|x| x.item_index);
            }
            return n;
        }
        items.select_nth_unstable_by(n - 1, |a, b| compare_tiebreaks_only(a, b, tiebreaks));
        items[..n].sort_unstable_by(|a, b| compare_tiebreaks_only(a, b, tiebreaks));
        return n;
    }
    if span > MAX_BUCKET_SPAN {
        items.select_nth_unstable_by(n - 1, |a, b| compare_scored_items(a, b, tiebreaks));
        items[..n].sort_unstable_by(|a, b| compare_scored_items(a, b, tiebreaks));
        return n;
    }

    let num_buckets = (span as usize) + 1;
    let max_i64 = max_score as i64;
    let mut counts = vec![0usize; num_buckets];
    for item in items.iter() {
        let b = (max_i64 - item.score as i64) as usize;
        counts[b] += 1;
    }

    let mut cumulative = 0usize;
    let mut cutoff_bucket = 0usize;
    for (b, &cnt) in counts.iter().enumerate() {
        cumulative += cnt;
        if cumulative >= n {
            cutoff_bucket = b;
            break;
        }
    }
    let cutoff_score = (max_i64 - cutoff_bucket as i64) as i32;

    // In-place Dutch National Flag 3-way partition in O(N):
    //   items[0..lt]   : score > cutoff_score
    //   items[lt..gt]  : score == cutoff_score
    //   items[gt..len] : score < cutoff_score  (left untouched afterwards)
    let mut lt = 0usize;
    let mut i = 0usize;
    let mut gt = total;
    while i < gt {
        let s = items[i].score;
        if s > cutoff_score {
            items.swap(lt, i);
            lt += 1;
            i += 1;
        } else if s < cutoff_score {
            gt -= 1;
            items.swap(i, gt);
        } else {
            i += 1;
        }
    }

    debug_assert!(lt < n && gt >= n);

    if lt > 1 {
        bucket_sort_descending(&mut items[..lt], tiebreaks);
    }

    let need = n - lt;
    let boundary = &mut items[lt..gt];
    if need < boundary.len() {
        boundary.select_nth_unstable_by(need - 1, |a, b| compare_tiebreaks_only(a, b, tiebreaks));
    }
    boundary[..need].sort_unstable_by(|a, b| compare_tiebreaks_only(a, b, tiebreaks));

    n
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ports::ResultRanker;
    use crate::ranker::BucketRanker;

    fn make_synthetic_items(count: usize, score_mod: i32, score_offset: i32) -> Vec<ScoredItem> {
        let mut x: u64 = 0x9E37_79B9_7F4A_7C15;
        let mut out = Vec::with_capacity(count);
        for idx in 0..count {
            x ^= x << 13;
            x ^= x >> 7;
            x ^= x << 17;
            let score = score_offset + ((x as u32 % score_mod as u32) as i32);
            let item_len = 5 + ((x >> 16) as u32 % 120);
            let pathname_base_start = (x >> 24) as u32 % item_len;
            let match_begin = (x >> 32) as u32 % item_len;
            let match_end = (match_begin + 1 + ((x >> 40) as u32 % 8)).min(item_len);
            let match_min_end =
                match_begin + 1 + ((x >> 48) as u32 % (match_end - match_begin).max(1));
            out.push(ScoredItem {
                score,
                match_begin,
                match_min_end: match_min_end.min(match_end),
                match_end,
                item_len,
                sort_len: item_len,
                pathname_base_start,
                item_index: (count - 1 - idx) as u32,
                slab_id: 0,
                offset: idx as u32,
            });
        }
        out
    }

    #[test]
    fn bucket_and_topk_match_reference_sort_large_and_edge_cases() {
        let tiebreak_sets: &[&[TiebreakCriterion]] = &[
            &[TiebreakCriterion::Length],
            &[TiebreakCriterion::Pathname, TiebreakCriterion::Length],
            &[TiebreakCriterion::Begin, TiebreakCriterion::End],
            &[TiebreakCriterion::End, TiebreakCriterion::Index],
            &[TiebreakCriterion::Index],
        ];

        for &tiebreaks in tiebreak_sets {
            let datasets = [
                make_synthetic_items(0, 10, 0),
                make_synthetic_items(1, 10, 0),
                make_synthetic_items(500, 80, -20),
                make_synthetic_items(12_000, 300, -50),
                make_synthetic_items(6_000, 1, 42),
                make_synthetic_items(6_000, 200_000, -100_000),
            ];

            for base in &datasets {
                let mut reference = base.clone();
                reference.sort_by(|a, b| compare_scored_items(a, b, tiebreaks));

                let mut full = base.clone();
                BucketRanker.rank_all(&mut full, tiebreaks, true);
                assert_eq!(full, reference);

                for &k in &[
                    0usize,
                    1,
                    17,
                    50,
                    200,
                    512,
                    513,
                    5000,
                    base.len(),
                    base.len() + 10,
                ] {
                    let mut topk = base.clone();
                    let n = TopKRanker.rank_top_k(&mut topk, k, tiebreaks, true);
                    assert_eq!(n, k.min(base.len()));
                    assert_eq!(&topk[..n], &reference[..n]);

                    // Verify cycle-safe placement preserves exact multiset permutation.
                    if base.len() >= SMALL_K_MIN_TOTAL && k <= SMALL_K_HEAP_MAX {
                        topk.sort_by(|a, b| compare_scored_items(a, b, tiebreaks));
                        assert_eq!(topk, reference);
                    }
                }

                // Verify TopKHeap matches exact reference ordering too.
                let mut heap = TopKHeap::new(64);
                heap.merge_slice(base, tiebreaks);
                let got_heap = heap.into_sorted_vec(tiebreaks);
                assert_eq!(got_heap, reference[..64.min(reference.len())]);

                let mut ref_unsorted = base.clone();
                ref_unsorted.sort_by_key(|x| x.item_index);

                let mut uns_full = base.clone();
                BucketRanker.rank_all(&mut uns_full, tiebreaks, false);
                assert_eq!(uns_full, ref_unsorted);

                let mut uns_top = base.clone();
                let n_uns = TopKRanker.rank_top_k(&mut uns_top, 37, tiebreaks, false);
                assert_eq!(n_uns, 37.min(base.len()));
                assert_eq!(&uns_top[..n_uns], &ref_unsorted[..n_uns]);
            }
        }
    }

    #[test]
    fn extreme_i32_scores_do_not_overflow() {
        let mut items = Vec::with_capacity(5000);
        for i in 0..5000u32 {
            let score = if i % 2 == 0 { i32::MAX } else { i32::MIN };
            items.push(ScoredItem {
                score,
                match_begin: 0,
                match_min_end: 1,
                match_end: 1,
                item_len: 10,
                sort_len: 10,
                pathname_base_start: 5,
                item_index: i,
                slab_id: 0,
                offset: i,
            });
        }
        let mut expected = items.clone();
        expected.sort_by(|a, b| compare_scored_items(a, b, &[TiebreakCriterion::Index]));

        let mut got = items.clone();
        BucketRanker.rank_all(&mut got, &[TiebreakCriterion::Index], true);
        assert_eq!(got, expected);

        let mut got_top = items;
        let n = TopKRanker.rank_top_k(&mut got_top, 100, &[TiebreakCriterion::Index], true);
        assert_eq!(n, 100);
        assert_eq!(&got_top[..n], &expected[..n]);
    }
}
