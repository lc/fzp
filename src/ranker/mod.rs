//! Counting-bucket, radix, and histogram top-K rankers implementing exact `fzf` ordering.
//!
//! Dispatch overview:
//! - `compact.rs`: single-slab `--tiebreak=length` (`Scored16`) and `--tiebreak=pathname,length`
//!   (`Scored24`) paths where byte offset preserves input order.
//! - `bucket.rs`: general `--filter` ranking over `ScoredItem` using counting/radix fast paths
//!   and parallel LPT bucket sorting.
//! - `topk.rs`: partial histogram + 3-way partition top-K selection for interactive TUI viewports.
//! - `meta.rs`: shared metadata folding, chunk grouping, counting sort, and LPT scheduling.
//! - `scatter.rs`: shared parallel radix scatter primitives.
//!
//! The exact tiebreak comparators below (`pathname_tiebreak_key`, `compare_tiebreaks_only`, and
//! `compare_scored_items`) serve as the single reference ordering shared by all rankers.

pub mod bucket;
pub mod compact;
mod meta;
mod scatter;
pub mod topk;

pub use bucket::BucketRanker;
pub use compact::{
    compare_scored16, compare_scored24_path, rank_chunks_scored16, rank_chunks_scored24_path,
    Scored16, Scored24,
};
pub use topk::TopKRanker;

use std::cmp::Ordering;

use crate::domain::{ScoredItem, TiebreakCriterion};

/// Exact `fzf --tiebreak=pathname` sort key (smaller is better):
/// - If the match starts inside the final path segment (basename), returns the offset
///   within the basename (`match_begin - basename_start`, so `0` at start of basename).
/// - If the match starts before the last `/`, returns `u32::MAX` (all directory matches tie).
#[inline]
pub fn pathname_tiebreak_key(item: &ScoredItem) -> u32 {
    if item.match_begin >= item.pathname_base_start {
        item.match_begin - item.pathname_base_start
    } else {
        u32::MAX
    }
}

/// Compares two equal-score `ScoredItem`s using only tiebreak criteria and final `item_index`.
#[inline]
pub fn compare_tiebreaks_only(
    a: &ScoredItem,
    b: &ScoredItem,
    tiebreaks: &[TiebreakCriterion],
) -> Ordering {
    // Pure-negation or empty-query matches (score == 0, no positive match span) preserve input
    // order, matching `fzf`. Ordering `(match_end > 0)` before `(match_end == 0)` within
    // `score == 0` guarantees a strict total order even on synthetic mixed datasets.
    if a.score == 0 && b.score == 0 {
        match (a.match_end == 0, b.match_end == 0) {
            (true, true) => return a.item_index.cmp(&b.item_index),
            (false, true) => return Ordering::Less,
            (true, false) => return Ordering::Greater,
            (false, false) => {}
        }
    }
    for &criterion in tiebreaks {
        let ord = match criterion {
            TiebreakCriterion::Length => a.sort_len.cmp(&b.sort_len),
            TiebreakCriterion::Pathname => pathname_tiebreak_key(a).cmp(&pathname_tiebreak_key(b)),
            TiebreakCriterion::Begin => a.match_min_end.cmp(&b.match_min_end),
            // Exact `fzf --tiebreak=end`: prefer higher `match_end / (sort_len - match_end + 1)`,
            // computed via overflow-free `u64` cross-multiplication.
            TiebreakCriterion::End => {
                let a_len = a.sort_len.max(a.match_end);
                let b_len = b.sort_len.max(b.match_end);
                let a_tail = a_len.saturating_sub(a.match_end) as u64 + 1;
                let b_tail = b_len.saturating_sub(b.match_end) as u64 + 1;
                (b.match_end as u64 * a_tail).cmp(&(a.match_end as u64 * b_tail))
            }
            TiebreakCriterion::Index => a.item_index.cmp(&b.item_index),
        };
        if ord != Ordering::Equal {
            return ord;
        }
    }
    a.item_index.cmp(&b.item_index)
}

/// Exact `fzf` total ordering over `ScoredItem`:
/// 1. Higher `score` first (`b.score.cmp(&a.score)`).
/// 2. Configured `tiebreaks` in order.
/// 3. Deterministic final tiebreak by `item_index` ascending.
#[inline]
pub fn compare_scored_items(
    a: &ScoredItem,
    b: &ScoredItem,
    tiebreaks: &[TiebreakCriterion],
) -> Ordering {
    match b.score.cmp(&a.score) {
        Ordering::Equal => compare_tiebreaks_only(a, b, tiebreaks),
        ord => ord,
    }
}

#[cfg(test)]
pub(super) struct TestRng(pub(super) u64);

#[cfg(test)]
impl TestRng {
    pub(super) fn next(&mut self) -> u64 {
        let mut x = self.0;
        x ^= x >> 12;
        x ^= x << 25;
        x ^= x >> 27;
        self.0 = x;
        x.wrapping_mul(0x2545_F491_4F6C_DD1D)
    }

    pub(super) fn range(&mut self, hi: usize) -> usize {
        (self.next() as usize) % hi
    }
}

#[cfg(test)]
pub(super) fn chunkify_with_empties<T: Clone>(items: &[T], num_chunks: usize) -> Vec<Vec<T>> {
    if items.is_empty() {
        return vec![Vec::new(); num_chunks];
    }
    let csz = items.len().div_ceil(num_chunks.max(1));
    let mut out: Vec<Vec<T>> = items.chunks(csz).map(|c| c.to_vec()).collect();
    out.insert(0, Vec::new());
    out.push(Vec::new());
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn mk(
        score: i32,
        begin: u32,
        min_end: u32,
        end: u32,
        item_len: u32,
        pathname_base_start: u32,
        item_index: u32,
    ) -> ScoredItem {
        ScoredItem {
            score,
            match_begin: begin,
            match_min_end: min_end,
            match_end: end,
            item_len,
            sort_len: item_len,
            pathname_base_start,
            item_index,
            slab_id: 0,
            offset: 0,
        }
    }

    #[test]
    fn tiebreak_semantics_match_fzf() {
        // Score always dominates.
        let hi = mk(100, 10, 15, 15, 50, 40, 5);
        let lo = mk(90, 0, 3, 3, 3, 0, 0);
        assert_eq!(
            compare_scored_items(&hi, &lo, &[TiebreakCriterion::Length]),
            Ordering::Less
        );

        // Pathname: basename match beats dir match; earlier offset in basename beats later offset.
        let base_0 = mk(50, 4, 7, 7, 10, 4, 3); // key = 0
        let base_2 = mk(50, 6, 9, 9, 10, 4, 2); // key = 2
        let in_dir = mk(50, 1, 4, 4, 10, 6, 1); // key = MAX
        assert_eq!(
            compare_scored_items(&base_0, &base_2, &[TiebreakCriterion::Pathname]),
            Ordering::Less
        );
        assert_eq!(
            compare_scored_items(&base_2, &in_dir, &[TiebreakCriterion::Pathname]),
            Ordering::Less
        );

        // Pathname with expanded --with-nth view where pathname_base_start > item_len.
        let expanded_base_2 = mk(50, 22, 25, 25, 10, 20, 0); // key = 2
        let short_base_1 = mk(50, 3, 6, 6, 6, 2, 1); // key = 1
        assert_eq!(pathname_tiebreak_key(&expanded_base_2), 2);
        assert_eq!(pathname_tiebreak_key(&short_base_1), 1);
        assert_eq!(
            compare_scored_items(
                &short_base_1,
                &expanded_base_2,
                &[TiebreakCriterion::Pathname]
            ),
            Ordering::Less
        );

        // End: higher match_end / (sort_len - match_end + 1) comes first.
        let near_end = mk(50, 5, 7, 7, 8, 0, 2); // tail = 1
        let far_end = mk(50, 1, 3, 3, 8, 0, 1); // tail = 5
        assert_eq!(
            compare_scored_items(&near_end, &far_end, &[TiebreakCriterion::End]),
            Ordering::Less
        );

        // Begin compares `match_min_end` distinctly from both `match_begin` and `match_end`:
        // `x bar xx fooooo` (begin=2, min_end=5, end=15) beats
        // `fooooo xx bar x` (begin=0, min_end=6, end=13).
        let smaller_min_end = mk(50, 2, 5, 15, 15, 0, 1);
        let larger_min_end = mk(50, 0, 6, 13, 15, 0, 0);
        assert_eq!(
            compare_scored_items(
                &smaller_min_end,
                &larger_min_end,
                &[TiebreakCriterion::Begin]
            ),
            Ordering::Less
        );
    }
}
