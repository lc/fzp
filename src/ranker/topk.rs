//! O(K) histogram + 3-way partition top-K ranker for instant TUI viewport rendering.

use crate::domain::{ScoredItem, TiebreakCriterion};
use crate::ports::ResultRanker;
use crate::ranker::bucket::{bucket_sort_descending, BucketRanker};
use crate::ranker::scatter::{DIRECT_SORT_THRESHOLD, MAX_BUCKET_SPAN};
use crate::ranker::{compare_scored_items, compare_tiebreaks_only};

/// Specialized O(K) top-K ranker implementing `ResultRanker`.
///
/// For `rank_top_k`, builds a single-pass score histogram to locate the exact cutoff score
/// covering the top `k` items, partitions `items` in-place via Dutch National Flag into
/// `[> cutoff | == cutoff | < cutoff]`, sorts only `> cutoff`, and uses `select_nth_unstable_by`
/// on the `== cutoff` boundary bucket, avoiding sorting lower-scoring items outside the viewport.
#[derive(Debug, Default, Clone, Copy)]
pub struct TopKRanker;

/// Core O(K) histogram + 3-way partition top-K implementation shared by `BucketRanker` and `TopKRanker`.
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

    // Pass 1: find `[min_score, max_score]` in O(K).
    let mut min_score = items[0].score;
    let mut max_score = items[0].score;
    for item in &items[1..] {
        if item.score < min_score {
            min_score = item.score;
        } else if item.score > max_score {
            max_score = item.score;
        }
    }

    let span = (max_score as i64) - (min_score as i64);
    if span == 0 {
        items.select_nth_unstable_by(n - 1, |a, b| compare_tiebreaks_only(a, b, tiebreaks));
        items[..n].sort_unstable_by(|a, b| compare_tiebreaks_only(a, b, tiebreaks));
        return n;
    }
    // Fall back to direct selection when score span exceeds MAX_BUCKET_SPAN to avoid giant
    // sparse histogram allocations.
    if span > MAX_BUCKET_SPAN {
        items.select_nth_unstable_by(n - 1, |a, b| compare_scored_items(a, b, tiebreaks));
        items[..n].sort_unstable_by(|a, b| compare_scored_items(a, b, tiebreaks));
        return n;
    }

    // Pass 2: build descending score histogram in O(K).
    let num_buckets = (span as usize) + 1;
    let max_i64 = max_score as i64;
    let mut counts = vec![0usize; num_buckets];
    for item in items.iter() {
        let b = (max_i64 - item.score as i64) as usize;
        counts[b] += 1;
    }

    // Find exact cutoff bucket covering the top `n` items.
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

    // Pass 3: In-place Dutch National Flag 3-way partition in O(K):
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

    // Sort strictly higher-scoring prefix `items[0..lt]`.
    if lt > 1 {
        bucket_sort_descending(&mut items[..lt], tiebreaks);
    }

    // Select and sort only the `need` best items from the boundary bucket `items[lt..gt]`.
    let need = n - lt;
    let boundary = &mut items[lt..gt];
    if need < boundary.len() {
        boundary.select_nth_unstable_by(need - 1, |a, b| compare_tiebreaks_only(a, b, tiebreaks));
    }
    boundary[..need].sort_unstable_by(|a, b| compare_tiebreaks_only(a, b, tiebreaks));

    n
}

impl ResultRanker for TopKRanker {
    fn rank_all(&self, items: &mut [ScoredItem], tiebreaks: &[TiebreakCriterion], sort: bool) {
        BucketRanker.rank_all(items, tiebreaks, sort);
    }

    fn rank_chunks(
        &self,
        chunks: Vec<Vec<ScoredItem>>,
        tiebreaks: &[TiebreakCriterion],
        sort: bool,
    ) -> Vec<ScoredItem> {
        BucketRanker.rank_chunks(chunks, tiebreaks, sort)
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
mod tests {
    use super::*;

    fn make_synthetic_items(count: usize, score_mod: i32, score_offset: i32) -> Vec<ScoredItem> {
        let mut x: u64 = 0x9E37_79B9_7F4A_7C15;
        let mut out = Vec::with_capacity(count);
        for idx in 0..count {
            x ^= x << 13;
            x ^= x >> 7;
            x ^= x << 17;
            let score = score_offset + ((x as u32 % score_mod as u32) as i32);
            let item_len = 5 + ((x >> 16) as u32 % 120);
            let pathname_len = 1 + ((x >> 24) as u32 % item_len);
            let match_begin = (x >> 32) as u32 % item_len;
            let match_end = (match_begin + 1 + ((x >> 40) as u32 % 8)).min(item_len);
            out.push(ScoredItem {
                score,
                match_begin,
                match_end,
                item_len,
                sort_len: item_len,
                pathname_len,
                item_index: (count - 1 - idx) as u32, // deliberately unsorted indices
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
            // Test small (<= 4096), large (> 4096, narrow span), all-equal scores, and wide span (> 65536)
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

                // Verify BucketRanker::rank_all
                let mut full = base.clone();
                BucketRanker.rank_all(&mut full, tiebreaks, true);
                assert_eq!(full, reference);

                // Verify TopKRanker::rank_top_k for multiple k values
                for &k in &[0usize, 1, 17, 50, 200, 5000, base.len(), base.len() + 10] {
                    let mut topk = base.clone();
                    let n = TopKRanker.rank_top_k(&mut topk, k, tiebreaks, true);
                    assert_eq!(n, k.min(base.len()));
                    assert_eq!(&topk[..n], &reference[..n]);
                }

                // Verify sort = false preserves/sorts by item_index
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
                match_end: 1,
                item_len: 10,
                sort_len: 10,
                pathname_len: 5,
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
