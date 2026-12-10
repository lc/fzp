/// Contiguous byte slab and `(offset, len)` span table for a batch of streamed items.
/// Each `(offset, len)` pair in `spans` addresses `&slab[offset..offset + len]`.
#[derive(Debug, Default)]
pub struct WalkedBatch {
    pub slab: Vec<u8>,
    pub spans: Vec<(u32, u32)>,
}

impl WalkedBatch {
    #[inline]
    pub fn with_capacity(slab_cap: usize, span_cap: usize) -> Self {
        Self {
            slab: Vec::with_capacity(slab_cap),
            spans: Vec::with_capacity(span_cap),
        }
    }

    #[inline]
    pub fn is_empty(&self) -> bool {
        self.spans.is_empty()
    }

    #[inline]
    pub fn len(&self) -> usize {
        self.spans.len()
    }

    #[inline]
    pub fn get(&self, index: usize) -> &[u8] {
        let (off, len) = self.spans[index];
        let start = off as usize;
        &self.slab[start..start + len as usize]
    }
}

/// Byte span locating an item inside a `CorpusStore`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[repr(C)]
pub struct ItemSpan {
    pub slab_id: u32,
    pub offset: u32,
    pub len: u32,
    pub index: u32,
}

/// Directory entry type reported by an OS directory reader.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum DirEntryKind {
    File,
    Dir,
    Symlink,
    Other,
    Unknown,
}

/// Result of matching a single item without position traceback (fast path).
///
/// `match_begin`, `match_min_end`, `match_end`, `sort_len`, and `pathname_base_start` are all
/// measured in Unicode scalar (rune) indices of the matched view (identical to bytes for ASCII).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[repr(C)]
pub struct ScoredItem {
    pub score: i32,
    /// Minimum match start across positive terms (`--tiebreak=pathname`).
    pub match_begin: u32,
    /// Minimum match end across positive terms (`--tiebreak=begin`, matching `fzf`'s `minEnd`).
    pub match_min_end: u32,
    /// Maximum match end across positive terms (`--tiebreak=end`).
    pub match_end: u32,
    /// Raw byte length of the item inside the corpus slab.
    pub item_len: u32,
    /// Trimmed Unicode character length (exact `fzf --tiebreak=length` metric).
    pub sort_len: u32,
    /// Rune index where the basename begins after the last `/` in the matched view (`0` if no `/`).
    pub pathname_base_start: u32,
    pub item_index: u32,
    pub slab_id: u32,
    pub offset: u32,
}

impl ScoredItem {
    #[inline]
    pub fn span(&self) -> ItemSpan {
        ItemSpan {
            slab_id: self.slab_id,
            offset: self.offset,
            len: self.item_len,
            index: self.item_index,
        }
    }
}

/// Detailed match result including matched byte offsets (used for TUI highlighting).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MatchTrace {
    pub score: i32,
    pub begin: usize,
    pub end: usize,
    /// Sorted, deduplicated byte indices (start of matched characters) in the text.
    pub positions: Vec<usize>,
}

/// Match score and rune span returned by term/plan matching.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct TermMatch {
    pub score: i32,
    pub begin: u32,
    pub end: u32,
    /// Minimum match end across positive terms (equals `end` for single-term matches).
    pub min_end: u32,
}

impl TermMatch {
    pub const ZERO: Self = Self::single(0, 0, 0);

    #[inline]
    pub const fn single(score: i32, begin: u32, end: u32) -> Self {
        Self {
            score,
            begin,
            end,
            min_end: end,
        }
    }
}

/// Compact 16-byte match for single-slab length tiebreak.
/// Within one slab, byte offset preserves input line order.
#[repr(C)]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Scored16 {
    pub score: i32,
    pub offset: u32,
    pub item_len: u32,
    pub sort_len: u32,
}

/// Compact 24-byte match for single-slab `pathname,length` tiebreak.
#[repr(C)]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Scored24 {
    pub score: i32,
    pub offset: u32,
    pub item_len: u32,
    pub sort_len: u32,
    pub pathname_key: u32,
    pub item_index: u32,
}

const _: () = {
    assert!(std::mem::size_of::<Scored16>() == 16);
    assert!(std::mem::size_of::<Scored24>() == 24);
};
