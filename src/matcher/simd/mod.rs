//! SIMD-accelerated byte and ASCII scanning primitives using `core::arch` intrinsics.
//!
//! Dispatches to AArch64 NEON, x86_64 SSE2, or portable 64-bit SWAR/scalar fallbacks.

#[cfg(all(target_arch = "aarch64", target_endian = "little"))]
mod neon;
mod scalar;
#[cfg(target_arch = "x86_64")]
mod sse2;
#[cfg(test)]
mod tests;

use crate::text::is_fzf_ascii_whitespace;

pub use scalar::eq_bytes;

/// 32-byte lookup window for prefix-masking a 16-byte SIMD vector at lane `k in 0..16`:
/// reading 16 bytes at `&PREFIX_MASK_TBL[16 - k]` yields `0xFF` for lanes `< k` and `0x00`
/// for lanes `>= k`, keeping bytes at or after a delimiter from tainting the ASCII mask.
#[cfg(any(
    all(target_arch = "aarch64", target_endian = "little"),
    target_arch = "x86_64"
))]
pub(super) static PREFIX_MASK_TBL: [u8; 32] = [
    0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF,
    0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF,
    0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00,
    0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00,
];

/// Steps `[i..len)` in 16-byte chunks plus an overlapping tail at `len - 16`, returning the
/// first matching byte offset reported by `probe16(offset)`.
#[cfg(any(
    all(target_arch = "aarch64", target_endian = "little"),
    target_arch = "x86_64"
))]
#[inline(always)]
pub(super) fn scan_16_with_tail(
    len: usize,
    mut i: usize,
    mut probe16: impl FnMut(usize) -> Option<usize>,
) -> Option<usize> {
    assert!(len >= 16);
    while i + 16 <= len {
        if let Some(rel) = probe16(i) {
            return Some(i + rel);
        }
        i += 16;
    }
    if i < len {
        // Overlapping tail load: bytes in `(len - 16)..i` were already checked and had no match.
        let tail_start = len - 16;
        if let Some(rel) = probe16(tail_start) {
            return Some(tail_start + rel);
        }
    }
    None
}

/// Checks a predicate across `len >= 16` bytes using 64-byte chunks, 16-byte chunks, and an
/// overlapping 16-byte tail at `len - 16`.
#[cfg(any(
    all(target_arch = "aarch64", target_endian = "little"),
    target_arch = "x86_64"
))]
#[inline(always)]
pub(super) fn all_chunks_64_16(
    len: usize,
    mut ok64: impl FnMut(usize) -> bool,
    mut ok16: impl FnMut(usize) -> bool,
) -> bool {
    assert!(len >= 16);
    let mut i = 0usize;
    while i + 64 <= len {
        if !ok64(i) {
            return false;
        }
        i += 64;
    }
    while i + 16 <= len {
        if !ok16(i) {
            return false;
        }
        i += 16;
    }
    if i < len && !ok16(len - 16) {
        return false;
    }
    true
}

/// Returns `true` iff every byte in `bytes` is strictly less than `0x80` (7-bit ASCII).
#[inline]
pub fn is_all_ascii(bytes: &[u8]) -> bool {
    if bytes.len() < 16 {
        return scalar::scalar_is_all_ascii(bytes);
    }

    #[cfg(all(target_arch = "aarch64", target_endian = "little"))]
    {
        neon::is_all_ascii(bytes)
    }
    #[cfg(target_arch = "x86_64")]
    {
        sse2::is_all_ascii(bytes)
    }
    #[cfg(not(any(
        all(target_arch = "aarch64", target_endian = "little"),
        target_arch = "x86_64"
    )))]
    {
        scalar::scalar_is_all_ascii(bytes)
    }
}

/// Finds the first occurrence of `needle` in `haystack`.
#[inline]
pub fn find_byte(haystack: &[u8], needle: u8) -> Option<usize> {
    if haystack.len() < 16 {
        return scalar::scalar_find_byte(haystack, needle);
    }

    #[cfg(all(target_arch = "aarch64", target_endian = "little"))]
    {
        neon::find_byte(haystack, needle)
    }
    #[cfg(target_arch = "x86_64")]
    {
        sse2::find_byte(haystack, needle)
    }
    #[cfg(not(any(
        all(target_arch = "aarch64", target_endian = "little"),
        target_arch = "x86_64"
    )))]
    {
        scalar::scalar_find_byte(haystack, needle)
    }
}

/// Finds the first ASCII case-insensitive occurrence of `lower_needle` in `haystack`.
///
/// When `lower_needle` (lowercased) is in `b'a'..=b'z'`, compares `(v | 0x20) == lower`.
/// Across all 256 byte values, setting bit 5 only maps `b'A'..=b'Z'` onto `b'a'..=b'z'`,
/// leaving all non-letters and all bytes `>= 0x80` (bit 7 stays set) outside `b'a'..=b'z'`,
/// so zero false-positive collisions can occur. Non-letters delegate to `find_byte`.
#[inline]
pub fn find_byte_ci(haystack: &[u8], lower_needle: u8) -> Option<usize> {
    let lower = lower_needle.to_ascii_lowercase();
    if !lower.is_ascii_lowercase() {
        return find_byte(haystack, lower_needle);
    }
    if haystack.len() < 16 {
        return scalar::scalar_find_byte_ci(haystack, lower);
    }

    #[cfg(all(target_arch = "aarch64", target_endian = "little"))]
    {
        neon::find_byte_ci(haystack, lower)
    }
    #[cfg(target_arch = "x86_64")]
    {
        sse2::find_byte_ci(haystack, lower)
    }
    #[cfg(not(any(
        all(target_arch = "aarch64", target_endian = "little"),
        target_arch = "x86_64"
    )))]
    {
        scalar::scalar_find_byte_ci(haystack, lower)
    }
}

/// Finds the last (rightmost) occurrence of `needle` in `haystack`.
#[inline]
pub fn rfind_byte(haystack: &[u8], needle: u8) -> Option<usize> {
    if haystack.len() < 16 {
        return scalar::scalar_rfind_byte(haystack, needle);
    }

    #[cfg(all(target_arch = "aarch64", target_endian = "little"))]
    {
        neon::rfind_byte(haystack, needle)
    }
    #[cfg(target_arch = "x86_64")]
    {
        sse2::rfind_byte(haystack, needle)
    }
    #[cfg(not(any(
        all(target_arch = "aarch64", target_endian = "little"),
        target_arch = "x86_64"
    )))]
    {
        scalar::scalar_rfind_byte(haystack, needle)
    }
}

/// Finds the last (rightmost) ASCII case-insensitive occurrence of `lower_needle` in `haystack`.
#[inline]
pub fn rfind_byte_ci(haystack: &[u8], lower_needle: u8) -> Option<usize> {
    let lower = lower_needle.to_ascii_lowercase();
    if !lower.is_ascii_lowercase() {
        return rfind_byte(haystack, lower_needle);
    }
    if haystack.len() < 16 {
        return scalar::scalar_rfind_byte_ci(haystack, lower);
    }

    #[cfg(all(target_arch = "aarch64", target_endian = "little"))]
    {
        neon::rfind_byte_ci(haystack, lower)
    }
    #[cfg(target_arch = "x86_64")]
    {
        sse2::rfind_byte_ci(haystack, lower)
    }
    #[cfg(not(any(
        all(target_arch = "aarch64", target_endian = "little"),
        target_arch = "x86_64"
    )))]
    {
        scalar::scalar_rfind_byte_ci(haystack, lower)
    }
}

/// 64-byte unrolled exact byte search for large chunk scans when non-ASCII checking is disabled.
#[inline]
fn find_byte_64(haystack: &[u8], needle: u8) -> Option<usize> {
    if haystack.len() < 64 {
        return find_byte(haystack, needle);
    }

    #[cfg(all(target_arch = "aarch64", target_endian = "little"))]
    {
        neon::find_byte_64(haystack, needle)
    }
    #[cfg(target_arch = "x86_64")]
    {
        sse2::find_byte_64(haystack, needle)
    }
    #[cfg(not(any(
        all(target_arch = "aarch64", target_endian = "little"),
        target_arch = "x86_64"
    )))]
    {
        find_byte(haystack, needle)
    }
}

/// 64-byte unrolled ASCII case-insensitive letter search (`lower` must be in `b'a'..=b'z'`).
#[inline]
fn find_byte_ci_64(haystack: &[u8], lower: u8) -> Option<usize> {
    if haystack.len() < 64 {
        return find_byte_ci(haystack, lower);
    }

    #[cfg(all(target_arch = "aarch64", target_endian = "little"))]
    {
        neon::find_byte_ci_64(haystack, lower)
    }
    #[cfg(target_arch = "x86_64")]
    {
        sse2::find_byte_ci_64(haystack, lower)
    }
    #[cfg(not(any(
        all(target_arch = "aarch64", target_endian = "little"),
        target_arch = "x86_64"
    )))]
    {
        find_byte_ci(haystack, lower)
    }
}

/// Fused single-pass delimiter scan and pure-ASCII check over `rem`.
///
/// Returns `(Some(pos), is_ascii)` where `pos` is the first index with `rem[pos] == delim`
/// and `is_ascii` is `true` iff every byte strictly before `pos` (`rem[..pos]`) is `< 0x80`
/// (bytes at or after `delim` never taint `is_ascii`).
/// Returns `(None, is_ascii)` when `delim` is absent, with `is_ascii` covering all of `rem`.
#[inline]
pub fn find_delim_and_ascii_16(rem: &[u8], delim: u8) -> (Option<usize>, bool) {
    if rem.len() < 16 {
        return scalar::scalar_find_delim_and_ascii(rem, delim);
    }

    #[cfg(all(target_arch = "aarch64", target_endian = "little"))]
    {
        neon::find_delim_and_ascii_16(rem, delim)
    }
    #[cfg(target_arch = "x86_64")]
    {
        sse2::find_delim_and_ascii_16(rem, delim)
    }
    #[cfg(not(any(
        all(target_arch = "aarch64", target_endian = "little"),
        target_arch = "x86_64"
    )))]
    {
        scalar::scalar_find_delim_and_ascii(rem, delim)
    }
}

/// Finds the first index in `haystack` where the byte matches `needle` (optionally ASCII
/// case-insensitively) or, when `check_non_ascii` is true, has its high bit set (`>= 0x80`).
///
/// Used for whole-chunk rare-byte skipping so non-matching lines are skipped at memory
/// bandwidth without missing UTF-8 or Latin-diacritic candidates.
#[inline]
pub fn find_byte_or_non_ascii(
    haystack: &[u8],
    needle: u8,
    case_sensitive: bool,
    check_non_ascii: bool,
) -> Option<usize> {
    let ci_letter = !case_sensitive && needle.is_ascii_alphabetic();
    let target = if ci_letter {
        needle.to_ascii_lowercase()
    } else {
        needle
    };

    if !check_non_ascii {
        return if ci_letter {
            find_byte_ci_64(haystack, target)
        } else {
            find_byte_64(haystack, target)
        };
    }

    if haystack.len() < 16 {
        return scalar::scalar_find_byte_or_non_ascii(haystack, target, ci_letter);
    }

    #[cfg(all(target_arch = "aarch64", target_endian = "little"))]
    {
        neon::find_byte_or_non_ascii(haystack, target, ci_letter)
    }
    #[cfg(target_arch = "x86_64")]
    {
        sse2::find_byte_or_non_ascii(haystack, target, ci_letter)
    }
    #[cfg(not(any(
        all(target_arch = "aarch64", target_endian = "little"),
        target_arch = "x86_64"
    )))]
    {
        scalar::scalar_find_byte_or_non_ascii(haystack, target, ci_letter)
    }
}

/// Computes `fzf`'s `--tiebreak=length` metric using a caller-supplied `is_ascii` hint.
///
/// When `is_ascii` is `true`, skips the redundant `is_all_ascii` scan and takes an O(1)
/// edge-byte check when neither end is whitespace.
#[inline]
pub fn trimmed_char_len_ascii_hint(bytes: &[u8], is_ascii: bool) -> u32 {
    if !is_ascii {
        return trimmed_char_len(bytes);
    }
    if bytes.is_empty() {
        return 0;
    }
    if bytes[0] > b' ' && bytes[bytes.len() - 1] > b' ' {
        return bytes.len().min(u32::MAX as usize) as u32;
    }
    let mut start = 0usize;
    let mut end = bytes.len();
    while start < end && is_fzf_ascii_whitespace(bytes[start]) {
        start += 1;
    }
    while end > start && is_fzf_ascii_whitespace(bytes[end - 1]) {
        end -= 1;
    }
    (end - start).min(u32::MAX as usize) as u32
}

/// Computes `fzf`'s `--tiebreak=length` metric: trimmed Unicode character (rune) length.
#[inline]
pub fn trimmed_char_len(bytes: &[u8]) -> u32 {
    if bytes.is_empty() {
        return 0;
    }
    if bytes[0] > b' ' && bytes[bytes.len() - 1] > b' ' && is_all_ascii(bytes) {
        return bytes.len().min(u32::MAX as usize) as u32;
    }
    let mut start = 0usize;
    let mut end = bytes.len();
    while start < end && is_fzf_ascii_whitespace(bytes[start]) {
        start += 1;
    }
    while end > start && is_fzf_ascii_whitespace(bytes[end - 1]) {
        end -= 1;
    }
    let trimmed = &bytes[start..end];
    if is_all_ascii(trimmed) {
        return trimmed.len().min(u32::MAX as usize) as u32;
    }
    match std::str::from_utf8(trimmed) {
        Ok(s) => s.trim().chars().count().min(u32::MAX as usize) as u32,
        Err(_) => String::from_utf8_lossy(trimmed)
            .trim()
            .chars()
            .count()
            .min(u32::MAX as usize) as u32,
    }
}

/// Finds the first occurrence of `needle` inside `haystack` using SIMD first-byte jumps.
pub fn find_subslice(haystack: &[u8], needle: &[u8], case_sensitive: bool) -> Option<usize> {
    let m = needle.len();
    if m == 0 {
        return Some(0);
    }
    if m > haystack.len() {
        return None;
    }
    if m == 1 {
        return if case_sensitive {
            find_byte(haystack, needle[0])
        } else {
            find_byte_ci(haystack, needle[0])
        };
    }

    let first = if case_sensitive {
        needle[0]
    } else {
        needle[0].to_ascii_lowercase()
    };
    let tail = &needle[1..];
    let search_end = haystack.len() - m + 1;
    let mut pos = 0;

    while pos < search_end {
        let off = if case_sensitive {
            find_byte(&haystack[pos..search_end], first)
        } else {
            find_byte_ci(&haystack[pos..search_end], first)
        }?;
        let idx = pos + off;
        if eq_bytes(&haystack[idx + 1..idx + m], tail, case_sensitive) {
            return Some(idx);
        }
        pos = idx + 1;
    }
    None
}

/// Finds the last (rightmost) occurrence of `needle` inside `haystack` using SIMD first-byte jumps.
pub fn rfind_subslice(haystack: &[u8], needle: &[u8], case_sensitive: bool) -> Option<usize> {
    let m = needle.len();
    if m == 0 {
        return Some(haystack.len());
    }
    if m > haystack.len() {
        return None;
    }
    if m == 1 {
        return if case_sensitive {
            rfind_byte(haystack, needle[0])
        } else {
            rfind_byte_ci(haystack, needle[0])
        };
    }

    let first = if case_sensitive {
        needle[0]
    } else {
        needle[0].to_ascii_lowercase()
    };
    let tail = &needle[1..];
    let mut end = haystack.len() - m + 1;

    while end > 0 {
        let idx = if case_sensitive {
            rfind_byte(&haystack[..end], first)
        } else {
            rfind_byte_ci(&haystack[..end], first)
        }?;
        if eq_bytes(&haystack[idx + 1..idx + m], tail, case_sensitive) {
            return Some(idx);
        }
        end = idx;
    }
    None
}

/// Advances subsequence progress `k` from `start_k` up to `pattern.len()` across `text`
/// using SIMD byte searches (`find_byte` / `find_byte_ci`).
#[inline]
pub fn subsequence_advance_ascii(
    text: &[u8],
    pattern: &[u8],
    case_sensitive: bool,
    start_k: usize,
) -> usize {
    let m = pattern.len();
    let mut k = start_k.min(m);
    if k == m || text.is_empty() {
        return k;
    }
    let mut pos = 0;
    while k < m && pos < text.len() {
        let p = pattern[k];
        let found = if case_sensitive {
            find_byte(&text[pos..], p)
        } else {
            find_byte_ci(&text[pos..], p)
        };
        match found {
            Some(off) => {
                pos += off + 1;
                k += 1;
            }
            None => break,
        }
    }
    k
}
