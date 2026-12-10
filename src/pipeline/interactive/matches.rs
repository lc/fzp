//! Compact per-chunk match payloads (`Indices` 2 B/item, `Slim` 12 B/item, `Full` 28 B/item)
//! and minimal 4 B/item (or 0 B/item empty-query) UI match views.

use std::mem::size_of;
use std::sync::Arc;

use crate::domain::{ScoredItem, TiebreakCriterion};
use crate::ranker::topk::TopKHeap;

/// Encodes canonical 0-based `seq` into ranking tiebreak `item_index` (reversed under `--tac`).
#[inline]
pub(crate) const fn encode_rank_index(seq: u32, tac: bool) -> u32 {
    if tac {
        u32::MAX - seq
    } else {
        seq
    }
}

/// Decodes ranking tiebreak `item_index` back into canonical 0-based `seq`.
#[inline]
pub(crate) const fn decode_rank_index(rank_index: u32, tac: bool) -> u32 {
    if tac {
        u32::MAX - rank_index
    } else {
        rank_index
    }
}

/// Compact scored match used when `sort && !needs_span` (12 B/item, <= 48 KiB/chunk).
///
/// Sound because positive terms in `FzfV2Evaluator` always score `>= 16 > 0`, while
/// `has_positive_span` distinguishes `match_end > 0` from `match_end == 0` under `score == 0`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[repr(C)]
pub(crate) struct SlimMatch {
    pub(crate) score: i32,
    pub(crate) sort_len: u32,
    pub(crate) local_idx: u16,
    pub(crate) has_positive_span: u8,
    pub(crate) _pad: u8,
}
const _: () = assert!(size_of::<SlimMatch>() == 12);

/// Full scored match used when `sort && needs_span` (28 B/item, <= 112 KiB/chunk).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[repr(C)]
pub(crate) struct FullChunkMatch {
    pub(crate) score: i32,
    pub(crate) match_begin: u32,
    pub(crate) match_min_end: u32,
    pub(crate) match_end: u32,
    pub(crate) sort_len: u32,
    pub(crate) pathname_base_start: u32,
    pub(crate) local_idx: u16,
    pub(crate) _pad: u16,
}
const _: () = assert!(size_of::<FullChunkMatch>() == 28);

impl SlimMatch {
    #[inline]
    fn to_scored(self, cid: u32, base_seq: u32, tac: bool) -> ScoredItem {
        let seq = base_seq + self.local_idx as u32;
        ScoredItem {
            score: self.score,
            match_begin: 0,
            match_min_end: 0,
            match_end: self.has_positive_span as u32,
            item_len: 0,
            sort_len: self.sort_len,
            pathname_base_start: 0,
            item_index: encode_rank_index(seq, tac),
            slab_id: cid,
            offset: self.local_idx as u32,
        }
    }
}

impl FullChunkMatch {
    #[inline]
    fn to_scored(self, cid: u32, base_seq: u32, tac: bool) -> ScoredItem {
        let seq = base_seq + self.local_idx as u32;
        ScoredItem {
            score: self.score,
            match_begin: self.match_begin,
            match_min_end: self.match_min_end,
            match_end: self.match_end,
            item_len: 0,
            sort_len: self.sort_len,
            pathname_base_start: self.pathname_base_start,
            item_index: encode_rank_index(seq, tac),
            slab_id: cid,
            offset: self.local_idx as u32,
        }
    }
}

#[inline]
fn index_to_scored(local_idx: u16, cid: u32, base_seq: u32, tac: bool) -> ScoredItem {
    let seq = base_seq + local_idx as u32;
    ScoredItem {
        score: 0,
        match_begin: 0,
        match_min_end: 0,
        match_end: 0,
        item_len: 0,
        sort_len: 0,
        pathname_base_start: 0,
        item_index: encode_rank_index(seq, tac),
        slab_id: cid,
        offset: local_idx as u32,
    }
}

/// Folds any slice of chunk match records into `heap` with fast `score < min_bar` rejection.
#[inline]
fn fold_slice_into_topk<T: Copy>(
    slice: &[T],
    tiebreaks: &[TiebreakCriterion],
    heap: &mut TopKHeap,
    score_of: impl Fn(T) -> i32,
    to_scored: impl Fn(T) -> ScoredItem,
) {
    let mut min_bar = heap.worst_score().unwrap_or(i32::MIN);
    for &entry in slice {
        if score_of(entry) < min_bar {
            continue;
        }
        heap.push(to_scored(entry), tiebreaks);
        if let Some(w) = heap.worst_score() {
            min_bar = w;
        }
    }
}

/// Compact immutable payload for one chunk's matches under a single `QueryPlan`.
/// All `local_idx: u16` entries are strictly ascending.
#[derive(Debug, Clone)]
pub(crate) enum ChunkPayload {
    Empty,
    Indices(Arc<[u16]>),
    Slim(Arc<[SlimMatch]>),
    Full(Arc<[FullChunkMatch]>),
}

impl ChunkPayload {
    #[inline]
    pub(crate) fn len(&self) -> usize {
        match self {
            Self::Empty => 0,
            Self::Indices(v) => v.len(),
            Self::Slim(v) => v.len(),
            Self::Full(v) => v.len(),
        }
    }

    #[inline]
    pub(crate) fn is_empty(&self) -> bool {
        self.len() == 0
    }

    #[inline]
    pub(crate) fn heap_bytes(&self) -> usize {
        match self {
            Self::Empty => 0,
            Self::Indices(v) => v.len() * size_of::<u16>(),
            Self::Slim(v) => v.len() * size_of::<SlimMatch>(),
            Self::Full(v) => v.len() * size_of::<FullChunkMatch>(),
        }
    }

    #[inline]
    pub(crate) fn contains_local_idx(&self, target: u16) -> bool {
        match self {
            Self::Empty => false,
            Self::Indices(v) => v.binary_search(&target).is_ok(),
            Self::Slim(v) => v.binary_search_by_key(&target, |m| m.local_idx).is_ok(),
            Self::Full(v) => v.binary_search_by_key(&target, |m| m.local_idx).is_ok(),
        }
    }

    /// Appends every matched `local_idx` in strictly ascending order into `out`.
    pub(crate) fn push_local_indices(&self, out: &mut Vec<u16>) {
        match self {
            Self::Empty => {}
            Self::Indices(v) => out.extend_from_slice(v),
            Self::Slim(v) => out.extend(v.iter().map(|m| m.local_idx)),
            Self::Full(v) => out.extend(v.iter().map(|m| m.local_idx)),
        }
    }
}

/// Per-chunk match results plus score bounds for strict `<` top-K pruning.
#[derive(Debug, Clone)]
pub(crate) struct ChunkMatches {
    pub(crate) payload: ChunkPayload,
    pub(crate) max_score: i32,
    pub(crate) min_score: i32,
    pub(crate) all_match_end_zero: bool,
}

impl ChunkMatches {
    #[inline]
    pub(crate) fn empty() -> Self {
        Self {
            payload: ChunkPayload::Empty,
            max_score: i32::MIN,
            min_score: i32::MAX,
            all_match_end_zero: true,
        }
    }

    #[inline]
    pub(crate) fn len(&self) -> usize {
        self.payload.len()
    }

    #[inline]
    pub(crate) fn is_empty(&self) -> bool {
        self.payload.is_empty()
    }

    #[inline]
    pub(crate) fn heap_bytes(&self) -> usize {
        self.payload.heap_bytes()
    }

    /// Hydrates a chunk payload into `ScoredItem`s for full `rank_chunks` sorting.
    pub(crate) fn materialize_scored(
        &self,
        cid: u32,
        base_seq: u32,
        tac: bool,
        out: &mut Vec<ScoredItem>,
    ) {
        match &self.payload {
            ChunkPayload::Empty => {}
            ChunkPayload::Indices(v) => {
                out.reserve(v.len());
                out.extend(
                    v.iter()
                        .map(|&idx| index_to_scored(idx, cid, base_seq, tac)),
                );
            }
            ChunkPayload::Slim(v) => {
                out.reserve(v.len());
                out.extend(v.iter().map(|m| m.to_scored(cid, base_seq, tac)));
            }
            ChunkPayload::Full(v) => {
                out.reserve(v.len());
                out.extend(v.iter().map(|m| m.to_scored(cid, base_seq, tac)));
            }
        }
    }

    /// Folds this chunk's matches directly into `heap` without intermediate `Vec<ScoredItem>`
    /// allocation, using strict `<` pruning on both `self.max_score` and per-item scores.
    pub(crate) fn fold_into_topk(
        &self,
        cid: u32,
        base_seq: u32,
        tac: bool,
        tiebreaks: &[TiebreakCriterion],
        heap: &mut TopKHeap,
    ) {
        if self.is_empty() {
            return;
        }
        if let Some(worst) = heap.worst_score() {
            if self.max_score < worst {
                return;
            }
        }
        match &self.payload {
            ChunkPayload::Empty => {}
            ChunkPayload::Indices(v) => fold_slice_into_topk(
                v,
                tiebreaks,
                heap,
                |_| 0,
                |idx| index_to_scored(idx, cid, base_seq, tac),
            ),
            ChunkPayload::Slim(v) => fold_slice_into_topk(
                v,
                tiebreaks,
                heap,
                |m| m.score,
                |m| m.to_scored(cid, base_seq, tac),
            ),
            ChunkPayload::Full(v) => fold_slice_into_topk(
                v,
                tiebreaks,
                heap,
                |m| m.score,
                |m| m.to_scored(cid, base_seq, tac),
            ),
        }
    }
}

/// Minimal 4 B/item (or 0 B/item for empty query) UI match payload storing canonical 0-based `seq`.
#[derive(Debug, Clone)]
pub(crate) enum ActiveMatches {
    /// `plan.is_empty()`: 0 heap bytes, O(1) `--tac` reversal (`seq = total - 1 - rank`).
    AllUnscored { total: usize },
    /// `!sort || plan.is_pure_negation()`: 2 B/item shared `Arc` slices, O(log C) random access.
    Indexed {
        total: usize,
        chunks: Arc<[Arc<[u16]>]>,
        chunk_base_seq: Arc<[u32]>,
        /// Exclusive prefix sums (`prefix_counts.len() == chunks.len()`), `prefix_counts[i]` = total
        /// matches in chunks `0..=i`.
        prefix_counts: Arc<[usize]>,
    },
    /// Sorted non-empty query: 4 B/item canonical 0-based `seq: u32` in exact ranked order.
    Ranked {
        total: usize,
        ranked_seqs: Arc<[u32]>,
    },
}

impl ActiveMatches {
    #[inline]
    pub(crate) fn empty() -> Self {
        Self::AllUnscored { total: 0 }
    }

    #[inline]
    pub(crate) fn len(&self) -> usize {
        match self {
            Self::AllUnscored { total }
            | Self::Indexed { total, .. }
            | Self::Ranked { total, .. } => *total,
        }
    }

    #[inline]
    pub(crate) fn is_empty(&self) -> bool {
        self.len() == 0
    }

    /// Number of leading ranks currently materialized for instant lookup.
    #[inline]
    pub(crate) fn ranked_len(&self) -> usize {
        match self {
            Self::AllUnscored { total } | Self::Indexed { total, .. } => *total,
            Self::Ranked { ranked_seqs, .. } => ranked_seqs.len(),
        }
    }

    /// True if all ranks in `0..k.min(self.len())` are ready for lookup without further ranking.
    #[inline]
    pub(crate) fn covers_rank(&self, k: usize) -> bool {
        self.ranked_len() >= k.min(self.len())
    }

    /// Returns the canonical 0-based `seq: u32` at ranked position `rank`.
    #[inline]
    pub(crate) fn seq_at(&self, rank: usize, tac: bool) -> Option<u32> {
        match self {
            Self::AllUnscored { total } => {
                if rank >= *total {
                    return None;
                }
                let seq = if tac { *total - 1 - rank } else { rank };
                Some(seq as u32)
            }
            Self::Indexed {
                total,
                chunks,
                chunk_base_seq,
                prefix_counts,
            } => {
                if rank >= *total {
                    return None;
                }
                let idx = if tac { *total - 1 - rank } else { rank };
                let ci = prefix_counts.partition_point(|&end| end <= idx);
                let prev = if ci == 0 { 0 } else { prefix_counts[ci - 1] };
                let local = chunks[ci][idx - prev] as u32;
                Some(chunk_base_seq[ci] + local)
            }
            Self::Ranked { ranked_seqs, .. } => ranked_seqs.get(rank).copied(),
        }
    }
}
