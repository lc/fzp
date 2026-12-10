//! Scalar and 64-bit SWAR byte-scanning implementations.
//!
//! Used for slices shorter than 16 bytes on SIMD targets, as portable fallbacks
//! on other architectures, and as reference oracles in unit tests.

#[inline]
pub(super) fn scalar_is_all_ascii(bytes: &[u8]) -> bool {
    let mut chunks = bytes.chunks_exact(8);
    for chunk in chunks.by_ref() {
        let word = u64::from_ne_bytes([
            chunk[0], chunk[1], chunk[2], chunk[3], chunk[4], chunk[5], chunk[6], chunk[7],
        ]);
        if (word & 0x8080_8080_8080_8080) != 0 {
            return false;
        }
    }
    for &b in chunks.remainder() {
        if b >= 0x80 {
            return false;
        }
    }
    true
}

#[inline]
pub(super) fn scalar_find_byte(haystack: &[u8], needle: u8) -> Option<usize> {
    let mut i = 0;
    let len = haystack.len();
    while i < len {
        if haystack[i] == needle {
            return Some(i);
        }
        i += 1;
    }
    None
}

#[inline]
pub(super) fn scalar_find_byte_ci(haystack: &[u8], lower_needle: u8) -> Option<usize> {
    let lower = lower_needle.to_ascii_lowercase();
    if !lower.is_ascii_lowercase() {
        return scalar_find_byte(haystack, lower_needle);
    }
    let mut i = 0;
    let len = haystack.len();
    while i < len {
        if (haystack[i] | 0x20) == lower {
            return Some(i);
        }
        i += 1;
    }
    None
}

#[inline]
pub(super) fn scalar_rfind_byte(haystack: &[u8], needle: u8) -> Option<usize> {
    let mut i = haystack.len();
    while i > 0 {
        i -= 1;
        if haystack[i] == needle {
            return Some(i);
        }
    }
    None
}

#[inline]
pub(super) fn scalar_rfind_byte_ci(haystack: &[u8], lower_needle: u8) -> Option<usize> {
    let lower = lower_needle.to_ascii_lowercase();
    if !lower.is_ascii_lowercase() {
        return scalar_rfind_byte(haystack, lower_needle);
    }
    let mut i = haystack.len();
    while i > 0 {
        i -= 1;
        if (haystack[i] | 0x20) == lower {
            return Some(i);
        }
    }
    None
}

/// Compares two byte slices with optional ASCII case folding.
#[inline]
pub fn eq_bytes(a: &[u8], b: &[u8], case_sensitive: bool) -> bool {
    if case_sensitive {
        a == b
    } else {
        a.eq_ignore_ascii_case(b)
    }
}

#[inline]
pub(super) fn scalar_find_delim_and_ascii(rem: &[u8], delim: u8) -> (Option<usize>, bool) {
    let mut or_acc = 0u8;
    for (i, &b) in rem.iter().enumerate() {
        if b == delim {
            return (Some(i), or_acc < 0x80);
        }
        or_acc |= b;
    }
    (None, or_acc < 0x80)
}

#[inline]
pub(super) fn scalar_find_byte_or_non_ascii(
    haystack: &[u8],
    target: u8,
    ci_letter: bool,
) -> Option<usize> {
    if ci_letter {
        for (i, &b) in haystack.iter().enumerate() {
            if b >= 0x80 || (b | 0x20) == target {
                return Some(i);
            }
        }
    } else {
        for (i, &b) in haystack.iter().enumerate() {
            if b >= 0x80 || b == target {
                return Some(i);
            }
        }
    }
    None
}

#[cfg(test)]
#[inline]
pub(super) fn scalar_find_subslice(
    haystack: &[u8],
    needle: &[u8],
    case_sensitive: bool,
) -> Option<usize> {
    let m = needle.len();
    if m == 0 {
        return Some(0);
    }
    if m > haystack.len() {
        return None;
    }
    let max_start = haystack.len() - m;
    for i in 0..=max_start {
        if eq_bytes(&haystack[i..i + m], needle, case_sensitive) {
            return Some(i);
        }
    }
    None
}

#[cfg(test)]
#[inline]
pub(super) fn scalar_rfind_subslice(
    haystack: &[u8],
    needle: &[u8],
    case_sensitive: bool,
) -> Option<usize> {
    let m = needle.len();
    if m == 0 {
        return Some(haystack.len());
    }
    if m > haystack.len() {
        return None;
    }
    let max_start = haystack.len() - m;
    for i in (0..=max_start).rev() {
        if eq_bytes(&haystack[i..i + m], needle, case_sensitive) {
            return Some(i);
        }
    }
    None
}

#[cfg(test)]
#[inline]
pub(super) fn scalar_subsequence_advance_ascii(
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
            scalar_find_byte(&text[pos..], p)
        } else {
            scalar_find_byte_ci(&text[pos..], p)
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
