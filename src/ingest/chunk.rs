//! Immutable chunked corpus storage and lazy per-chunk transform projections.
//!
//! Replaces `CorpusArena` + `Vec<ItemSpan>` in the interactive TUI with immutable
//! `Arc<ItemChunk>` slabs (`4 B/item` `line_ends`, `0 B` ASCII bitset on pure-ASCII chunks),
//! lock-free `CorpusSnapshot` views, and lazy `OnceLock<Option<ChunkProjection>>` transform
//! slabs that feed `--ansi` / `--with-nth` / `--nth` directly into NEON batch matching.

use std::sync::{Arc, OnceLock};

use crate::domain::{ItemSpan, SearchConfig, TiebreakCriterion, WalkedBatch};
use crate::ingest::mmap::ReadOnlyMmap;
use crate::ingest::projection::ChunkProjection;
use crate::matcher::simd::{find_byte, is_all_ascii};
use crate::ports::CorpusStore;

/// Maximum target raw byte size of a standard immutable chunk (256 KiB).
pub const CHUNK_MAX_BYTES: usize = 256 * 1024;
/// Maximum line count per immutable chunk (`<= u16::MAX`, so local indices fit in `u16`).
pub const CHUNK_MAX_LINES: usize = 4096;
const _: () = assert!(CHUNK_MAX_LINES <= (u16::MAX as usize) + 1);

/// Backing byte storage for an immutable `ItemChunk`.
#[derive(Debug)]
pub enum ChunkBytes {
    /// Owned byte slab; `start` advances zero-copy when stripping `--header-lines`.
    Owned { buf: Vec<u8>, start: usize },
    /// Zero-copy slice into an immutable shared slab (used by `run_static` on `Slabs`).
    SharedSlice {
        buf: Arc<Vec<u8>>,
        start: usize,
        len: usize,
    },
    /// Zero-copy slice into a regular-file `ReadOnlyMmap` (used by `run_static` on `Mmap`).
    MmapSlice {
        mmap: Arc<ReadOnlyMmap>,
        start: usize,
        len: usize,
    },
}

impl ChunkBytes {
    #[inline]
    pub fn as_slice(&self) -> &[u8] {
        match self {
            Self::Owned { buf, start } => &buf[*start..],
            Self::SharedSlice { buf, start, len } => &buf[*start..*start + *len],
            Self::MmapSlice { mmap, start, len } => &mmap.as_slice()[*start..*start + *len],
        }
    }

    #[inline]
    fn advance_start(&mut self, delta: usize) {
        match self {
            Self::Owned { start, .. } => *start += delta,
            Self::SharedSlice { start, len, .. } | Self::MmapSlice { start, len, .. } => {
                *start += delta;
                *len -= delta;
            }
        }
    }
}

/// Immutable, lock-free chunk shared across Ingestor, MatcherPool, Cache, and Renderer.
///
/// Invariants:
/// - `1 <= line_ends.len() <= CHUNK_MAX_LINES` (every local index fits in `u16`).
/// - Record `i` is `&raw[start(i)..line_ends[i]]`, where `start(0) = 0`,
///   `start(i) = line_ends[i - 1] + sep_pad as u32` (`i > 0`).
/// - Giant single lines up to `u32::MAX` are stored as singletons (`len == 1`), so
///   `line_ends[0] + sep_pad` is never evaluated.
/// - `all_ascii == true` => `ascii_bits` is empty (`0 B`); otherwise `div_ceil(len, 64)` words.
#[derive(Debug)]
pub struct ItemChunk {
    raw: ChunkBytes,
    sep_pad: u8,
    all_ascii: bool,
    line_ends: Box<[u32]>,
    ascii_bits: Box<[u64]>,
    payload_bytes: u64,
    projection: OnceLock<Option<ChunkProjection>>,
}

#[inline]
pub(super) fn build_ascii_bits<'a, F: Fn(usize) -> &'a [u8]>(
    whole_bytes: &'a [u8],
    len: usize,
    get_line: F,
) -> (bool, Box<[u64]>) {
    if is_all_ascii(whole_bytes) {
        return (true, Box::default());
    }
    let mut bits = vec![0u64; len.div_ceil(64)];
    let mut all_ascii = true;
    for i in 0..len {
        if is_all_ascii(get_line(i)) {
            bits[i >> 6] |= 1u64 << (i & 63);
        } else {
            all_ascii = false;
        }
    }
    if all_ascii {
        (true, Box::default())
    } else {
        (false, bits.into_boxed_slice())
    }
}

impl ItemChunk {
    /// Constructs an `ItemChunk` from validated `ChunkBytes`, `sep_pad`, `line_ends`, and
    /// `payload_bytes`, computing `all_ascii` and `ascii_bits` once.
    fn from_parts(raw: ChunkBytes, sep_pad: u8, line_ends: Vec<u32>, payload_bytes: u64) -> Self {
        debug_assert!(!line_ends.is_empty());
        debug_assert!(line_ends.len() <= CHUNK_MAX_LINES);
        let len = line_ends.len();
        let line_ends = line_ends.into_boxed_slice();
        let slice = raw.as_slice();
        let (all_ascii, ascii_bits) = build_ascii_bits(slice, len, |i| {
            let start = if i == 0 {
                0
            } else {
                line_ends[i - 1] as usize + sep_pad as usize
            };
            &slice[start..line_ends[i] as usize]
        });
        Self {
            raw,
            sep_pad,
            all_ascii,
            line_ends,
            ascii_bits,
            payload_bytes,
            projection: OnceLock::new(),
        }
    }

    #[inline]
    pub fn raw_bytes(&self) -> &[u8] {
        self.raw.as_slice()
    }

    #[inline]
    pub fn sep_pad(&self) -> u8 {
        self.sep_pad
    }

    #[inline]
    pub fn len(&self) -> usize {
        self.line_ends.len()
    }

    #[inline]
    pub fn is_empty(&self) -> bool {
        self.line_ends.is_empty()
    }

    #[inline]
    pub fn all_ascii(&self) -> bool {
        self.all_ascii
    }

    #[inline]
    pub fn payload_bytes(&self) -> u64 {
        self.payload_bytes
    }

    #[inline]
    pub fn line_ends(&self) -> &[u32] {
        &self.line_ends
    }

    #[inline]
    pub fn record_start(&self, i: usize) -> usize {
        if i == 0 {
            0
        } else {
            self.line_ends[i - 1] as usize + self.sep_pad as usize
        }
    }

    #[inline]
    pub fn record_end(&self, i: usize) -> usize {
        self.line_ends[i] as usize
    }

    #[inline]
    pub fn record_range(&self, i: usize) -> (u32, u32) {
        let start = if i == 0 {
            0
        } else {
            self.line_ends[i - 1] + self.sep_pad as u32
        };
        (start, self.line_ends[i] - start)
    }

    #[inline]
    pub fn get(&self, i: usize) -> &[u8] {
        let start = self.record_start(i);
        let end = self.record_end(i);
        &self.raw.as_slice()[start..end]
    }

    #[inline]
    pub fn is_ascii(&self, i: usize) -> bool {
        self.all_ascii || ((self.ascii_bits[i >> 6] >> (i & 63)) & 1) != 0
    }

    #[inline]
    pub fn item_span(&self, slab_id: u32, local_idx: usize, item_index: u32) -> ItemSpan {
        let (offset, len) = self.record_range(local_idx);
        ItemSpan {
            slab_id,
            offset,
            len,
            index: item_index,
        }
    }

    /// Monotonic cumulative work prefix at index `idx` (`bytes + alpha * (idx + 1)`),
    /// used for O(log m) binary-search intra-chunk splitting in `MatcherPool`.
    #[inline]
    pub fn cumulative_work_at(&self, idx: usize, alpha: u64) -> u64 {
        self.line_ends[idx] as u64 + alpha.saturating_mul(idx as u64 + 1)
    }

    /// Converts a `WalkedBatch` into one or more valid `ItemChunk`s (`<= CHUNK_MAX_LINES` each).
    ///
    /// Zero-copy whenever `batch.len() <= CHUNK_MAX_LINES` and record offsets have uniform
    /// `sep_pad` in `{0, 1}` (true for all batches from `stream.rs`, `executor.rs`, and `walker`).
    /// Falls back to splitting/compacting (`sep_pad = 0`) for oversized or synthetic batches.
    pub fn from_walked_batch(batch: WalkedBatch) -> Vec<Self> {
        let n = batch.spans.len();
        if n == 0 {
            return Vec::new();
        }

        if n == 1 {
            let (off, len) = batch.spans[0];
            let chunk = Self::from_parts(
                ChunkBytes::Owned {
                    buf: batch.slab,
                    start: off as usize,
                },
                0,
                vec![len],
                len as u64,
            );
            return vec![chunk];
        }

        if n <= CHUNK_MAX_LINES {
            if let Some(sep_pad) = detect_uniform_sep_pad(&batch.spans) {
                let base = batch.spans[0].0;
                let mut line_ends = Vec::with_capacity(n);
                let mut payload_bytes = 0u64;
                let mut fits_u32 = true;
                for &(off, len) in &batch.spans {
                    let Some(end) = (off - base).checked_add(len) else {
                        fits_u32 = false;
                        break;
                    };
                    line_ends.push(end);
                    payload_bytes += len as u64;
                }
                if fits_u32 {
                    let chunk = Self::from_parts(
                        ChunkBytes::Owned {
                            buf: batch.slab,
                            start: base as usize,
                        },
                        sep_pad,
                        line_ends,
                        payload_bytes,
                    );
                    return vec![chunk];
                }
            }
        }

        // Defensive split/compaction for synthetic or oversized (> CHUNK_MAX_LINES) batches.
        let mut out = Vec::with_capacity(n.div_ceil(CHUNK_MAX_LINES));
        let mut idx = 0usize;
        while idx < n {
            let mut buf = Vec::new();
            let mut line_ends = Vec::with_capacity((n - idx).min(CHUNK_MAX_LINES));
            let mut payload_bytes = 0u64;
            while idx < n && line_ends.len() < CHUNK_MAX_LINES {
                let (off, len) = batch.spans[idx];
                let rec = &batch.slab[off as usize..off as usize + len as usize];
                if !line_ends.is_empty()
                    && (buf.len().saturating_add(rec.len()) > CHUNK_MAX_BYTES
                        || buf.len().saturating_add(rec.len()) > u32::MAX as usize)
                {
                    break;
                }
                buf.extend_from_slice(rec);
                line_ends.push(buf.len() as u32);
                payload_bytes += rec.len() as u64;
                idx += 1;
                if buf.len() >= CHUNK_MAX_BYTES {
                    break;
                }
            }
            out.push(Self::from_parts(
                ChunkBytes::Owned { buf, start: 0 },
                0,
                line_ends,
                payload_bytes,
            ));
        }
        out
    }

    /// Splits a delimited byte slice into zero-copy `ItemChunk`s via `make_bytes(start, len)`,
    /// extracting up to `*header_remaining` leading records into `header_out`.
    pub(crate) fn from_delimited_backing<F>(
        data: &[u8],
        delimiter: u8,
        header_remaining: &mut usize,
        header_out: &mut Vec<Vec<u8>>,
        mut make_bytes: F,
    ) -> Vec<Self>
    where
        F: FnMut(usize, usize) -> ChunkBytes,
    {
        let mut chunks = Vec::new();
        let mut pos = 0usize;
        let total = data.len();

        while pos < total && *header_remaining > 0 {
            let end = match find_byte(&data[pos..], delimiter) {
                Some(rel) => pos + rel,
                None => total,
            };
            header_out.push(data[pos..end].to_vec());
            *header_remaining -= 1;
            pos = if end < total { end + 1 } else { total };
        }

        while pos < total {
            let slice_start = pos;
            let mut line_ends = Vec::with_capacity(256);
            let mut payload_bytes = 0u64;
            let mut last_end = slice_start;

            while pos < total && line_ends.len() < CHUNK_MAX_LINES {
                let end = match find_byte(&data[pos..], delimiter) {
                    Some(rel) => pos + rel,
                    None => total,
                };
                let rec_len = end - pos;
                let next_pos = if end < total { end + 1 } else { total };
                if rec_len > u32::MAX as usize {
                    if line_ends.is_empty() {
                        pos = next_pos;
                        continue;
                    }
                    break;
                }
                let span_bytes = end - slice_start;
                if !line_ends.is_empty()
                    && (span_bytes > CHUNK_MAX_BYTES || span_bytes > u32::MAX as usize)
                {
                    break;
                }
                line_ends.push(span_bytes as u32);
                payload_bytes += rec_len as u64;
                last_end = end;
                pos = next_pos;
                if span_bytes >= CHUNK_MAX_BYTES {
                    break;
                }
            }

            if !line_ends.is_empty() {
                let slice_len = last_end - slice_start;
                chunks.push(Self::from_parts(
                    make_bytes(slice_start, slice_len),
                    1,
                    line_ends,
                    payload_bytes,
                ));
            }
        }

        chunks
    }

    /// Strips the first `skip` records from this chunk zero-copy (used for `--header-lines`).
    /// Returns `None` if `skip >= self.len()`.
    pub fn strip_leading_records(mut self, skip: usize) -> Option<Self> {
        if skip == 0 {
            return Some(self);
        }
        if skip >= self.len() {
            return None;
        }
        let delta = self.record_start(skip);
        let delta_u32 = delta as u32;
        self.raw.advance_start(delta);

        let new_len = self.len() - skip;
        let mut new_ends = Vec::with_capacity(new_len);
        let mut payload_bytes = 0u64;
        for i in skip..self.len() {
            let new_end = self.line_ends[i] - delta_u32;
            let rec_len = self.record_end(i) - self.record_start(i);
            new_ends.push(new_end);
            payload_bytes += rec_len as u64;
        }
        let (all_ascii, ascii_bits) = if self.all_ascii {
            (true, Box::default())
        } else {
            let mut bits = vec![0u64; new_len.div_ceil(64)];
            let mut all = true;
            for j in 0..new_len {
                if self.is_ascii(skip + j) {
                    bits[j >> 6] |= 1u64 << (j & 63);
                } else {
                    all = false;
                }
            }
            if all {
                (true, Box::default())
            } else {
                (false, bits.into_boxed_slice())
            }
        };
        Some(Self {
            raw: self.raw,
            sep_pad: self.sep_pad,
            all_ascii,
            line_ends: new_ends.into_boxed_slice(),
            ascii_bits,
            payload_bytes,
            projection: OnceLock::new(),
        })
    }

    /// Creates a truncated copy containing only the first `keep` records (`1 <= keep < self.len()`).
    /// Only invoked if corpus ingestion ever reaches the `u32::MAX` item ceiling.
    pub fn clone_prefix(&self, keep: usize) -> Self {
        let keep = keep.min(self.len());
        let end_byte = self.record_end(keep - 1);
        let buf = self.raw_bytes()[..end_byte].to_vec();
        let line_ends = self.line_ends[..keep].to_vec();
        let mut payload_bytes = 0u64;
        for i in 0..keep {
            payload_bytes += (self.record_end(i) - self.record_start(i)) as u64;
        }
        Self::from_parts(
            ChunkBytes::Owned { buf, start: 0 },
            self.sep_pad,
            line_ends,
            payload_bytes,
        )
    }

    /// Returns the lazily initialized `ChunkProjection` for this chunk.
    /// Returns `None` only if a pathological `--with-nth` repetition expands past `u32::MAX` bytes.
    pub fn get_or_init_projection(
        &self,
        config: &SearchConfig,
        tiebreaks: &[TiebreakCriterion],
    ) -> Option<&ChunkProjection> {
        self.projection
            .get_or_init(|| ChunkProjection::build(self, config, tiebreaks))
            .as_ref()
    }

    /// Computes a `ChunkProjection` for this chunk under `config` and `tiebreaks`.
    pub fn build_projection(
        &self,
        config: &SearchConfig,
        tiebreaks: &[TiebreakCriterion],
    ) -> Option<ChunkProjection> {
        ChunkProjection::build(self, config, tiebreaks)
    }
}

/// Checks if every consecutive span in `spans` (`spans.len() >= 2`) is separated by a single
/// uniform `sep_pad` in `{0, 1}`.
fn detect_uniform_sep_pad(spans: &[(u32, u32)]) -> Option<u8> {
    let first_end = spans[0].0.checked_add(spans[0].1)?;
    let cand = spans[1].0.checked_sub(first_end)?;
    if cand > 1 {
        return None;
    }
    let mut prev_end = first_end;
    for &(off, len) in &spans[1..] {
        if prev_end.checked_add(cand)? != off {
            return None;
        }
        prev_end = off.checked_add(len)?;
    }
    Some(cand as u8)
}

/// Immutable point-in-time snapshot of all ingested corpus chunks.
///
/// Sealed chunks `0..sealed.len()` are permanently immutable and cacheable in `QueryChunkCache`.
/// Optional `tail` holds an unsealed trickle batch (`<= 256` lines and `<= 16 KiB`) for live UX
/// without polluting the chunk cache.
#[derive(Debug, Clone)]
pub struct CorpusSnapshot {
    pub corpus_epoch: u64,
    pub sealed: Vec<Arc<ItemChunk>>,
    pub sealed_starts: Vec<u32>,
    pub tail: Option<Arc<ItemChunk>>,
    pub tail_base_seq: u32,
    pub total_items: u32,
    pub total_payload_bytes: u64,
    pub stream_done: bool,
}

impl CorpusSnapshot {
    pub fn empty(corpus_epoch: u64, stream_done: bool) -> Self {
        Self {
            corpus_epoch,
            sealed: Vec::new(),
            sealed_starts: Vec::new(),
            tail: None,
            tail_base_seq: 0,
            total_items: 0,
            total_payload_bytes: 0,
            stream_done,
        }
    }

    pub fn from_sealed(corpus_epoch: u64, chunks: Vec<Arc<ItemChunk>>, stream_done: bool) -> Self {
        let mut snap = Self::empty(corpus_epoch, stream_done);
        snap.sealed.reserve(chunks.len());
        snap.sealed_starts.reserve(chunks.len());
        for chunk in chunks {
            if !snap.push_sealed_chunk(chunk) {
                break;
            }
        }
        snap
    }

    /// Appends a permanently sealed chunk, saturating cleanly at `u32::MAX` total items so
    /// canonical `seq: u32` values remain strictly unique (`0..total_items`).
    pub fn push_sealed_chunk(&mut self, chunk: Arc<ItemChunk>) -> bool {
        if chunk.is_empty() {
            return true;
        }
        debug_assert!(self.tail.is_none(), "clear tail before sealing chunks");
        let remaining = (u32::MAX - self.total_items) as usize;
        if remaining == 0 {
            return false;
        }
        let chunk = if chunk.len() > remaining {
            Arc::new(chunk.clone_prefix(remaining))
        } else {
            chunk
        };
        let base = self.total_items;
        self.sealed_starts.push(base);
        self.total_items += chunk.len() as u32;
        self.tail_base_seq = self.total_items;
        self.total_payload_bytes = self
            .total_payload_bytes
            .saturating_add(chunk.payload_bytes());
        self.sealed.push(chunk);
        true
    }

    /// Replaces the unsealed live tail chunk, keeping `total_items` and `total_payload_bytes`
    /// synchronized with `sealed`.
    pub fn set_tail(&mut self, tail: Option<Arc<ItemChunk>>) {
        if let Some(old) = self.tail.take() {
            self.total_items -= old.len() as u32;
            self.total_payload_bytes = self.total_payload_bytes.saturating_sub(old.payload_bytes());
        }
        self.tail_base_seq = self.total_items;
        if let Some(chunk) = tail {
            if chunk.is_empty() {
                return;
            }
            let remaining = (u32::MAX - self.total_items) as usize;
            if remaining == 0 {
                return;
            }
            let chunk = if chunk.len() > remaining {
                Arc::new(chunk.clone_prefix(remaining))
            } else {
                chunk
            };
            self.total_items += chunk.len() as u32;
            self.total_payload_bytes = self
                .total_payload_bytes
                .saturating_add(chunk.payload_bytes());
            self.tail = Some(chunk);
        }
    }

    #[inline]
    pub fn total_items(&self) -> usize {
        self.total_items as usize
    }

    /// Locates canonical 0-based `seq` in O(log C) time, returning `(sealed_cid, chunk, local_idx)`
    /// where `sealed_cid` is `Some(cid)` for sealed chunks and `None` for the unsealed live tail.
    #[inline]
    pub fn locate_seq_with_cid(&self, seq: u32) -> Option<(Option<u32>, &ItemChunk, usize)> {
        if seq >= self.total_items {
            return None;
        }
        if let Some(ref tail) = self.tail {
            if seq >= self.tail_base_seq {
                let local = (seq - self.tail_base_seq) as usize;
                return (local < tail.len()).then_some((None, tail.as_ref(), local));
            }
        }
        let idx = self.sealed_starts.partition_point(|&s| s <= seq);
        if idx == 0 {
            return None;
        }
        let cid = idx - 1;
        let local = (seq - self.sealed_starts[cid]) as usize;
        let chunk = self.sealed.get(cid)?;
        (local < chunk.len()).then_some((Some(cid as u32), chunk.as_ref(), local))
    }

    /// Locates canonical 0-based `seq` in O(log C) time, returning `(chunk, local_idx)`.
    #[inline]
    pub fn locate_seq(&self, seq: u32) -> Option<(&ItemChunk, usize)> {
        let (_, chunk, local) = self.locate_seq_with_cid(seq)?;
        Some((chunk, local))
    }

    /// Returns raw item bytes for canonical 0-based `seq`.
    #[inline]
    pub fn get_by_seq(&self, seq: u32) -> Option<&[u8]> {
        let (chunk, local) = self.locate_seq(seq)?;
        Some(chunk.get(local))
    }

    /// Returns an `ItemSpan` addressing `seq` inside `self` (as a `CorpusStore`).
    #[inline]
    pub fn span_for_seq(&self, seq: u32) -> Option<ItemSpan> {
        if seq >= self.total_items {
            return None;
        }
        if let Some(ref tail) = self.tail {
            if seq >= self.tail_base_seq {
                let local = (seq - self.tail_base_seq) as usize;
                if local < tail.len() {
                    return Some(tail.item_span(self.sealed.len() as u32, local, seq));
                }
                return None;
            }
        }
        let idx = self.sealed_starts.partition_point(|&s| s <= seq);
        if idx == 0 {
            return None;
        }
        let cid = idx - 1;
        let local = (seq - self.sealed_starts[cid]) as usize;
        let chunk = self.sealed.get(cid)?;
        (local < chunk.len()).then(|| chunk.item_span(cid as u32, local, seq))
    }
}

impl CorpusStore for CorpusSnapshot {
    #[inline]
    fn get_bytes(&self, span: ItemSpan) -> &[u8] {
        let slab = self.slab_bytes(span.slab_id as usize);
        let start = span.offset as usize;
        &slab[start..start + span.len as usize]
    }

    #[inline]
    fn total_bytes(&self) -> usize {
        self.total_payload_bytes.min(usize::MAX as u64) as usize
    }

    #[inline]
    fn slab_count(&self) -> usize {
        self.sealed.len() + usize::from(self.tail.is_some())
    }

    #[inline]
    fn slab_bytes(&self, slab_id: usize) -> &[u8] {
        if slab_id < self.sealed.len() {
            self.sealed[slab_id].raw_bytes()
        } else {
            self.tail
                .as_ref()
                .expect("slab_id out of bounds in CorpusSnapshot")
                .raw_bytes()
        }
    }
}
