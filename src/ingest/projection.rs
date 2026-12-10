//! Lazy per-chunk display-view and `--nth` field projection slabs.
//!
//! Built once per chunk via `ItemChunk::get_or_init_projection` on the first transformed
//! query (`--ansi`, `--with-nth`, or `--nth`) so subsequent queries run directly on
//! contiguous `ViewSlab` bytes with NEON batching and zero per-line ANSI/field re-parsing.

use crate::domain::{SearchConfig, TiebreakCriterion};
use crate::ingest::chunk::{build_ascii_bits, ItemChunk, CHUNK_MAX_BYTES};
use crate::matcher::simd::{find_byte, trimmed_char_len_ascii_hint};
use crate::text::ansi::strip_ansi_into;
use crate::text::fields::{apply_with_nth_into, nth_ranges_into, TokenSpan};
use crate::text::{leading_ws_runes, pathname_base_start_runes};

/// Contiguous transformed display-view byte slab for a chunk (`--ansi` and/or `--with-nth`).
#[derive(Debug)]
pub struct ViewSlab {
    bytes: Box<[u8]>,
    /// End offset of each record (`start(0) = 0`, `start(i) = ends[i - 1]`, `sep_pad = 0`).
    ends: Box<[u32]>,
    all_ascii: bool,
    ascii_bits: Box<[u64]>,
}

impl ViewSlab {
    #[inline]
    pub fn bytes(&self) -> &[u8] {
        &self.bytes
    }

    #[inline]
    pub fn len(&self) -> usize {
        self.ends.len()
    }

    #[inline]
    pub fn is_empty(&self) -> bool {
        self.ends.is_empty()
    }

    #[inline]
    pub fn all_ascii(&self) -> bool {
        self.all_ascii
    }

    #[inline]
    pub fn record_start(&self, i: usize) -> usize {
        if i == 0 {
            0
        } else {
            self.ends[i - 1] as usize
        }
    }

    #[inline]
    pub fn record_end(&self, i: usize) -> usize {
        self.ends[i] as usize
    }

    #[inline]
    pub fn record_range(&self, i: usize) -> (u32, u32) {
        let start = if i == 0 { 0 } else { self.ends[i - 1] };
        (start, self.ends[i] - start)
    }

    #[inline]
    pub fn get(&self, i: usize) -> &[u8] {
        &self.bytes[self.record_start(i)..self.record_end(i)]
    }

    #[inline]
    pub fn is_ascii(&self, i: usize) -> bool {
        self.all_ascii || ((self.ascii_bits[i >> 6] >> (i & 63)) & 1) != 0
    }
}

/// Precomputed `--nth` field byte ranges relative to each record's display view.
#[derive(Debug)]
pub enum NthIndex {
    /// `nth.len() == 1` (`--nth=1`, `--nth=2..`, `--nth=-1`): `(rel_lo, rel_hi)` in item view.
    /// Out-of-bounds fields map to `(0, 0)` (sound: compiled `QueryPlan` has no empty patterns).
    Single { ranges: Box<[(u32, u32)]> },
    /// `nth.len() > 1` (`--nth=1,3`): CSR slices `&ranges[offsets[i]..offsets[i + 1]]`.
    Multi {
        offsets: Box<[u32]>,
        ranges: Box<[(u32, u32)]>,
    },
}

impl NthIndex {
    /// Returns the CSR slice of `(rel_lo, rel_hi)` byte ranges for item `i`.
    #[inline]
    pub fn multi_ranges(&self, i: usize) -> &[(u32, u32)] {
        match self {
            Self::Multi { offsets, ranges } => {
                let lo = offsets[i] as usize;
                let hi = offsets[i + 1] as usize;
                &ranges[lo..hi]
            }
            Self::Single { ranges } => &ranges[i..=i],
        }
    }
}

/// Lazy per-chunk transformed display view, `--nth` range table, and tiebreak metrics.
///
/// Built once per chunk on first transformed query via `ItemChunk::get_or_init_projection`.
#[derive(Debug)]
pub struct ChunkProjection {
    /// `None` iff the display view is byte-identical to `ItemChunk::raw_bytes()`.
    pub view: Option<ViewSlab>,
    /// `None` iff `field_transform.nth.is_empty()`.
    pub nth: Option<NthIndex>,
    /// Trimmed rune lengths when `Length` or `End` tiebreak is active; empty otherwise.
    pub sort_len: Box<[u32]>,
    /// Basename rune offsets when `Pathname` tiebreak is active and chunk contains `'/'`.
    pub pathname_base_start: Box<[u32]>,
    /// Leading whitespace rune counts when `Begin` or `End` tiebreak is active and non-zero.
    pub leading_ws_runes: Box<[u32]>,
}

impl ChunkProjection {
    #[inline]
    pub fn view_bytes<'a>(&'a self, chunk: &'a ItemChunk) -> &'a [u8] {
        match &self.view {
            Some(v) => v.bytes(),
            None => chunk.raw_bytes(),
        }
    }

    #[inline]
    pub fn view_record_range(&self, chunk: &ItemChunk, i: usize) -> (u32, u32) {
        match &self.view {
            Some(v) => v.record_range(i),
            None => chunk.record_range(i),
        }
    }

    #[inline]
    pub fn view_line<'a>(&'a self, chunk: &'a ItemChunk, i: usize) -> &'a [u8] {
        match &self.view {
            Some(v) => v.get(i),
            None => chunk.get(i),
        }
    }

    #[inline]
    pub fn view_is_ascii(&self, chunk: &ItemChunk, i: usize) -> bool {
        match &self.view {
            Some(v) => v.is_ascii(i),
            None => chunk.is_ascii(i),
        }
    }

    #[inline]
    pub fn sort_len_at(&self, i: usize) -> u32 {
        self.sort_len.get(i).copied().unwrap_or(0)
    }

    #[inline]
    pub fn pathname_base_start_at(&self, i: usize) -> u32 {
        self.pathname_base_start.get(i).copied().unwrap_or(0)
    }

    #[inline]
    pub fn leading_ws_at(&self, i: usize) -> u32 {
        self.leading_ws_runes.get(i).copied().unwrap_or(0)
    }

    /// Computes a `ChunkProjection` for `chunk` under `config` and `tiebreaks`.
    /// Returns `None` only if a pathological `--with-nth` repetition expands past `u32::MAX` bytes.
    pub fn build(
        chunk: &ItemChunk,
        config: &SearchConfig,
        tiebreaks: &[TiebreakCriterion],
    ) -> Option<Self> {
        let n = chunk.len();
        let has_with_nth = !config.field_transform.with_nth.is_empty();
        let need_view_slab =
            has_with_nth || (config.ansi && find_byte(chunk.raw_bytes(), 0x1b).is_some());

        let mut tokens: Vec<TokenSpan> = Vec::with_capacity(32);

        let view = if need_view_slab {
            let mut bytes = Vec::with_capacity(chunk.raw_bytes().len().min(CHUNK_MAX_BYTES));
            let mut ends = Vec::with_capacity(n);
            let mut ansi_scratch = Vec::with_capacity(256);
            let mut display_scratch = Vec::with_capacity(256);

            for i in 0..n {
                let raw = chunk.get(i);
                let clean = if config.ansi {
                    strip_ansi_into(raw, &mut ansi_scratch)
                } else {
                    raw
                };
                let projected = if has_with_nth {
                    apply_with_nth_into(
                        clean,
                        &config.field_transform,
                        &mut tokens,
                        &mut display_scratch,
                    )
                } else {
                    clean
                };
                let new_len = bytes.len().checked_add(projected.len())?;
                if new_len > u32::MAX as usize {
                    return None;
                }
                bytes.extend_from_slice(projected);
                ends.push(new_len as u32);
            }

            let ends = ends.into_boxed_slice();
            let bytes = bytes.into_boxed_slice();
            let (all_ascii, ascii_bits) = build_ascii_bits(&bytes, n, |i| {
                let start = if i == 0 { 0 } else { ends[i - 1] as usize };
                &bytes[start..ends[i] as usize]
            });
            Some(ViewSlab {
                bytes,
                ends,
                all_ascii,
                ascii_bits,
            })
        } else {
            None
        };

        let nth_len = config.field_transform.nth.len();
        let nth = if nth_len == 0 {
            None
        } else if nth_len == 1 {
            let mut ranges = Vec::with_capacity(n);
            let mut tmp_ranges = Vec::with_capacity(4);
            for i in 0..n {
                let line = match &view {
                    Some(v) => v.get(i),
                    None => chunk.get(i),
                };
                nth_ranges_into(line, &config.field_transform, &mut tokens, &mut tmp_ranges);
                if let Some(&(lo, hi)) = tmp_ranges.first() {
                    ranges.push((lo as u32, hi as u32));
                } else {
                    ranges.push((0, 0));
                }
            }
            Some(NthIndex::Single {
                ranges: ranges.into_boxed_slice(),
            })
        } else {
            let mut offsets = Vec::with_capacity(n + 1);
            let mut ranges = Vec::with_capacity(n * nth_len);
            let mut tmp_ranges = Vec::with_capacity(nth_len);
            offsets.push(0u32);
            for i in 0..n {
                let line = match &view {
                    Some(v) => v.get(i),
                    None => chunk.get(i),
                };
                nth_ranges_into(line, &config.field_transform, &mut tokens, &mut tmp_ranges);
                for &(lo, hi) in &tmp_ranges {
                    ranges.push((lo as u32, hi as u32));
                }
                if ranges.len() > u32::MAX as usize {
                    return None;
                }
                offsets.push(ranges.len() as u32);
            }
            Some(NthIndex::Multi {
                offsets: offsets.into_boxed_slice(),
                ranges: ranges.into_boxed_slice(),
            })
        };

        let needs_length = tiebreaks
            .iter()
            .any(|t| matches!(t, TiebreakCriterion::Length | TiebreakCriterion::End));
        let all_view_bytes = match &view {
            Some(v) => v.bytes(),
            None => chunk.raw_bytes(),
        };
        let needs_pathname = tiebreaks.contains(&TiebreakCriterion::Pathname)
            && find_byte(all_view_bytes, b'/').is_some();
        let needs_leading_ws = tiebreaks
            .iter()
            .any(|t| matches!(t, TiebreakCriterion::Begin | TiebreakCriterion::End));

        let mut sort_len = if needs_length {
            Vec::with_capacity(n)
        } else {
            Vec::new()
        };
        let mut pathname_base_start = if needs_pathname {
            Vec::with_capacity(n)
        } else {
            Vec::new()
        };
        let mut leading_ws: Vec<u32> = Vec::new();

        if needs_length || needs_pathname || needs_leading_ws {
            for i in 0..n {
                let (line, ascii) = match &view {
                    Some(v) => (v.get(i), v.is_ascii(i)),
                    None => (chunk.get(i), chunk.is_ascii(i)),
                };
                if needs_length {
                    sort_len.push(trimmed_char_len_ascii_hint(line, ascii));
                }
                if needs_pathname {
                    pathname_base_start.push(pathname_base_start_runes(line, ascii));
                }
                if needs_leading_ws {
                    let lead = leading_ws_runes(line, ascii);
                    if lead > 0 && leading_ws.is_empty() {
                        leading_ws.resize(n, 0);
                    }
                    if !leading_ws.is_empty() {
                        leading_ws[i] = lead;
                    }
                }
            }
        }

        Some(Self {
            view,
            nth,
            sort_len: sort_len.into_boxed_slice(),
            pathname_base_start: pathname_base_start.into_boxed_slice(),
            leading_ws_runes: leading_ws.into_boxed_slice(),
        })
    }
}
