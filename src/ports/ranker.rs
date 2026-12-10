use crate::domain::{Scored16, Scored24, ScoredItem, TiebreakCriterion};

/// Ranks matched items according to score and tiebreak criteria.
pub trait ResultRanker: Send + Sync {
    /// Ranks all items in-place (used by `--filter` mode).
    fn rank_all(&self, items: &mut [ScoredItem], tiebreaks: &[TiebreakCriterion], sort: bool);

    /// Ranks pre-partitioned ordered chunks directly into a single ranked vector, avoiding
    /// intermediate merge copies and redundant page faults.
    fn rank_chunks(
        &self,
        chunks: Vec<Vec<ScoredItem>>,
        tiebreaks: &[TiebreakCriterion],
        sort: bool,
    ) -> Vec<ScoredItem> {
        let total: usize = chunks.iter().map(|c| c.len()).sum();
        let mut merged = Vec::with_capacity(total);
        for chunk in chunks {
            merged.extend(chunk);
        }
        self.rank_all(&mut merged, tiebreaks, sort);
        merged
    }

    /// Returns `true` if this ranker overrides `rank_chunks_scored16` and
    /// `rank_chunks_scored24_path` with a specialized single-slab implementation.
    fn supports_compact_single_slab(&self) -> bool {
        false
    }

    /// Ranks compact 16-byte single-slab `[Length]` chunks (preserving `offset` order when `score == 0`).
    fn rank_chunks_scored16(&self, chunks: Vec<Vec<Scored16>>, sort: bool) -> Vec<Scored16> {
        let mut out: Vec<Scored16> = chunks.into_iter().flatten().collect();
        if sort {
            out.sort_unstable_by(|a, b| {
                b.score.cmp(&a.score).then_with(|| {
                    if a.score == 0 {
                        a.offset.cmp(&b.offset)
                    } else {
                        a.sort_len
                            .cmp(&b.sort_len)
                            .then_with(|| a.offset.cmp(&b.offset))
                    }
                })
            });
        }
        out
    }

    /// Ranks compact 24-byte single-slab `[Pathname, Length]` chunks (preserving `item_index` order when `score == 0`).
    fn rank_chunks_scored24_path(&self, chunks: Vec<Vec<Scored24>>, sort: bool) -> Vec<Scored24> {
        let mut out: Vec<Scored24> = chunks.into_iter().flatten().collect();
        if sort {
            out.sort_unstable_by(|a, b| {
                b.score.cmp(&a.score).then_with(|| {
                    if a.score == 0 {
                        a.item_index.cmp(&b.item_index)
                    } else {
                        a.pathname_key
                            .cmp(&b.pathname_key)
                            .then_with(|| a.sort_len.cmp(&b.sort_len))
                            .then_with(|| a.item_index.cmp(&b.item_index))
                    }
                })
            });
        }
        out
    }

    /// Partially ranks so the top `min(k, items.len())` items occupy `items[..n]` in exact
    /// sorted order, avoiding a full sort when rendering the TUI viewport.
    /// Returns `n = min(k, items.len())`.
    fn rank_top_k(
        &self,
        items: &mut [ScoredItem],
        k: usize,
        tiebreaks: &[TiebreakCriterion],
        sort: bool,
    ) -> usize;
}
