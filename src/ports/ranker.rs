use crate::domain::{ScoredItem, TiebreakCriterion};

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
