//! x86_64 SSE2 byte-scanning kernels.

use core::arch::x86_64::*;

use super::PREFIX_MASK_TBL;

#[inline]
pub(super) fn is_all_ascii(bytes: &[u8]) -> bool {
    let len = bytes.len();
    debug_assert!(len >= 16);

    // SAFETY: SSE2 is guaranteed on x86_64, `_mm_loadu_si128` permits unaligned addresses, and
    // `len >= 16` guarantees every 16-byte load reads strictly within `bytes[0..len]`.
    unsafe {
        let ptr = bytes.as_ptr();
        let mut i = 0usize;
        while i + 64 <= len {
            let v0 = _mm_loadu_si128(ptr.add(i) as *const __m128i);
            let v1 = _mm_loadu_si128(ptr.add(i + 16) as *const __m128i);
            let v2 = _mm_loadu_si128(ptr.add(i + 32) as *const __m128i);
            let v3 = _mm_loadu_si128(ptr.add(i + 48) as *const __m128i);
            let acc = _mm_or_si128(_mm_or_si128(v0, v1), _mm_or_si128(v2, v3));
            if _mm_movemask_epi8(acc) != 0 {
                return false;
            }
            i += 64;
        }
        while i + 16 <= len {
            let v = _mm_loadu_si128(ptr.add(i) as *const __m128i);
            if _mm_movemask_epi8(v) != 0 {
                return false;
            }
            i += 16;
        }
        if i < len {
            let v = _mm_loadu_si128(ptr.add(len - 16) as *const __m128i);
            if _mm_movemask_epi8(v) != 0 {
                return false;
            }
        }
        true
    }
}

#[inline]
pub(super) fn find_byte(haystack: &[u8], needle: u8) -> Option<usize> {
    let len = haystack.len();
    debug_assert!(len >= 16);

    // SAFETY: SSE2 is baseline on x86_64; `len >= 16` bounds every unaligned 16-byte load to `haystack`.
    unsafe {
        let ptr = haystack.as_ptr();
        let vneedle = _mm_set1_epi8(needle as i8);
        let mut i = 0usize;
        while i + 16 <= len {
            let chunk = _mm_loadu_si128(ptr.add(i) as *const __m128i);
            let eq = _mm_cmpeq_epi8(chunk, vneedle);
            let mask = _mm_movemask_epi8(eq) as u32;
            if mask != 0 {
                return Some(i + mask.trailing_zeros() as usize);
            }
            i += 16;
        }
        if i < len {
            let tail_start = len - 16;
            let chunk = _mm_loadu_si128(ptr.add(tail_start) as *const __m128i);
            let eq = _mm_cmpeq_epi8(chunk, vneedle);
            let mask = _mm_movemask_epi8(eq) as u32;
            if mask != 0 {
                return Some(tail_start + mask.trailing_zeros() as usize);
            }
        }
        None
    }
}

#[inline]
pub(super) fn find_byte_ci(haystack: &[u8], lower: u8) -> Option<usize> {
    let len = haystack.len();
    debug_assert!(len >= 16 && lower.is_ascii_lowercase());

    // SAFETY: SSE2 is baseline on x86_64; `len >= 16` bounds every unaligned 16-byte load to `haystack`.
    unsafe {
        let ptr = haystack.as_ptr();
        let vneedle = _mm_set1_epi8(lower as i8);
        let vcase = _mm_set1_epi8(0x20);
        let mut i = 0usize;
        while i + 16 <= len {
            let chunk = _mm_loadu_si128(ptr.add(i) as *const __m128i);
            let eq = _mm_cmpeq_epi8(_mm_or_si128(chunk, vcase), vneedle);
            let mask = _mm_movemask_epi8(eq) as u32;
            if mask != 0 {
                return Some(i + mask.trailing_zeros() as usize);
            }
            i += 16;
        }
        if i < len {
            let tail_start = len - 16;
            let chunk = _mm_loadu_si128(ptr.add(tail_start) as *const __m128i);
            let eq = _mm_cmpeq_epi8(_mm_or_si128(chunk, vcase), vneedle);
            let mask = _mm_movemask_epi8(eq) as u32;
            if mask != 0 {
                return Some(tail_start + mask.trailing_zeros() as usize);
            }
        }
        None
    }
}

#[inline]
pub(super) fn rfind_byte(haystack: &[u8], needle: u8) -> Option<usize> {
    let len = haystack.len();
    debug_assert!(len >= 16);

    // SAFETY: SSE2 is baseline on x86_64; `len >= 16` bounds every unaligned 16-byte load to `haystack`.
    unsafe {
        let ptr = haystack.as_ptr();
        let vneedle = _mm_set1_epi8(needle as i8);
        let mut i = len;
        while i >= 16 {
            i -= 16;
            let chunk = _mm_loadu_si128(ptr.add(i) as *const __m128i);
            let eq = _mm_cmpeq_epi8(chunk, vneedle);
            let mask = _mm_movemask_epi8(eq) as u32;
            if mask != 0 {
                return Some(i + (31 - mask.leading_zeros()) as usize);
            }
        }
        if i > 0 {
            let chunk = _mm_loadu_si128(ptr as *const __m128i);
            let eq = _mm_cmpeq_epi8(chunk, vneedle);
            let mask = _mm_movemask_epi8(eq) as u32;
            if mask != 0 {
                return Some((31 - mask.leading_zeros()) as usize);
            }
        }
        None
    }
}

#[inline]
pub(super) fn rfind_byte_ci(haystack: &[u8], lower: u8) -> Option<usize> {
    let len = haystack.len();
    debug_assert!(len >= 16 && lower.is_ascii_lowercase());

    // SAFETY: SSE2 is baseline on x86_64; `len >= 16` bounds every unaligned 16-byte load to `haystack`.
    unsafe {
        let ptr = haystack.as_ptr();
        let vneedle = _mm_set1_epi8(lower as i8);
        let vcase = _mm_set1_epi8(0x20);
        let mut i = len;
        while i >= 16 {
            i -= 16;
            let chunk = _mm_loadu_si128(ptr.add(i) as *const __m128i);
            let eq = _mm_cmpeq_epi8(_mm_or_si128(chunk, vcase), vneedle);
            let mask = _mm_movemask_epi8(eq) as u32;
            if mask != 0 {
                return Some(i + (31 - mask.leading_zeros()) as usize);
            }
        }
        if i > 0 {
            let chunk = _mm_loadu_si128(ptr as *const __m128i);
            let eq = _mm_cmpeq_epi8(_mm_or_si128(chunk, vcase), vneedle);
            let mask = _mm_movemask_epi8(eq) as u32;
            if mask != 0 {
                return Some((31 - mask.leading_zeros()) as usize);
            }
        }
        None
    }
}

#[inline]
pub(super) fn find_byte_64(haystack: &[u8], needle: u8) -> Option<usize> {
    let len = haystack.len();
    debug_assert!(len >= 64);

    // SAFETY: SSE2 is baseline on x86_64; `len >= 64` bounds all 64-byte and 16-byte loads.
    unsafe {
        let ptr = haystack.as_ptr();
        let vneedle = _mm_set1_epi8(needle as i8);
        let mut i = 0usize;
        while i + 64 <= len {
            let e0 = _mm_cmpeq_epi8(_mm_loadu_si128(ptr.add(i) as *const __m128i), vneedle);
            let e1 = _mm_cmpeq_epi8(_mm_loadu_si128(ptr.add(i + 16) as *const __m128i), vneedle);
            let e2 = _mm_cmpeq_epi8(_mm_loadu_si128(ptr.add(i + 32) as *const __m128i), vneedle);
            let e3 = _mm_cmpeq_epi8(_mm_loadu_si128(ptr.add(i + 48) as *const __m128i), vneedle);
            let e_all = _mm_or_si128(_mm_or_si128(e0, e1), _mm_or_si128(e2, e3));
            if _mm_movemask_epi8(e_all) != 0 {
                let m0 = _mm_movemask_epi8(e0) as u32;
                if m0 != 0 {
                    return Some(i + m0.trailing_zeros() as usize);
                }
                let m1 = _mm_movemask_epi8(e1) as u32;
                if m1 != 0 {
                    return Some(i + 16 + m1.trailing_zeros() as usize);
                }
                let m2 = _mm_movemask_epi8(e2) as u32;
                if m2 != 0 {
                    return Some(i + 32 + m2.trailing_zeros() as usize);
                }
                let m3 = _mm_movemask_epi8(e3) as u32;
                return Some(i + 48 + m3.trailing_zeros() as usize);
            }
            i += 64;
        }
        while i + 16 <= len {
            let eq = _mm_cmpeq_epi8(_mm_loadu_si128(ptr.add(i) as *const __m128i), vneedle);
            let mask = _mm_movemask_epi8(eq) as u32;
            if mask != 0 {
                return Some(i + mask.trailing_zeros() as usize);
            }
            i += 16;
        }
        if i < len {
            let tail_start = len - 16;
            let eq = _mm_cmpeq_epi8(
                _mm_loadu_si128(ptr.add(tail_start) as *const __m128i),
                vneedle,
            );
            let mask = _mm_movemask_epi8(eq) as u32;
            if mask != 0 {
                return Some(tail_start + mask.trailing_zeros() as usize);
            }
        }
        None
    }
}

#[inline]
pub(super) fn find_byte_ci_64(haystack: &[u8], lower: u8) -> Option<usize> {
    let len = haystack.len();
    debug_assert!(len >= 64 && lower.is_ascii_lowercase());

    // SAFETY: SSE2 is baseline on x86_64; `len >= 64` bounds all 64-byte and 16-byte loads.
    unsafe {
        let ptr = haystack.as_ptr();
        let vneedle = _mm_set1_epi8(lower as i8);
        let vcase = _mm_set1_epi8(0x20);
        let mut i = 0usize;
        while i + 64 <= len {
            let e0 = _mm_cmpeq_epi8(
                _mm_or_si128(_mm_loadu_si128(ptr.add(i) as *const __m128i), vcase),
                vneedle,
            );
            let e1 = _mm_cmpeq_epi8(
                _mm_or_si128(_mm_loadu_si128(ptr.add(i + 16) as *const __m128i), vcase),
                vneedle,
            );
            let e2 = _mm_cmpeq_epi8(
                _mm_or_si128(_mm_loadu_si128(ptr.add(i + 32) as *const __m128i), vcase),
                vneedle,
            );
            let e3 = _mm_cmpeq_epi8(
                _mm_or_si128(_mm_loadu_si128(ptr.add(i + 48) as *const __m128i), vcase),
                vneedle,
            );
            let e_all = _mm_or_si128(_mm_or_si128(e0, e1), _mm_or_si128(e2, e3));
            if _mm_movemask_epi8(e_all) != 0 {
                let m0 = _mm_movemask_epi8(e0) as u32;
                if m0 != 0 {
                    return Some(i + m0.trailing_zeros() as usize);
                }
                let m1 = _mm_movemask_epi8(e1) as u32;
                if m1 != 0 {
                    return Some(i + 16 + m1.trailing_zeros() as usize);
                }
                let m2 = _mm_movemask_epi8(e2) as u32;
                if m2 != 0 {
                    return Some(i + 32 + m2.trailing_zeros() as usize);
                }
                let m3 = _mm_movemask_epi8(e3) as u32;
                return Some(i + 48 + m3.trailing_zeros() as usize);
            }
            i += 64;
        }
        while i + 16 <= len {
            let eq = _mm_cmpeq_epi8(
                _mm_or_si128(_mm_loadu_si128(ptr.add(i) as *const __m128i), vcase),
                vneedle,
            );
            let mask = _mm_movemask_epi8(eq) as u32;
            if mask != 0 {
                return Some(i + mask.trailing_zeros() as usize);
            }
            i += 16;
        }
        if i < len {
            let tail_start = len - 16;
            let eq = _mm_cmpeq_epi8(
                _mm_or_si128(
                    _mm_loadu_si128(ptr.add(tail_start) as *const __m128i),
                    vcase,
                ),
                vneedle,
            );
            let mask = _mm_movemask_epi8(eq) as u32;
            if mask != 0 {
                return Some(tail_start + mask.trailing_zeros() as usize);
            }
        }
        None
    }
}

#[inline]
pub(super) fn find_delim_and_ascii_16(rem: &[u8], delim: u8) -> (Option<usize>, bool) {
    let len = rem.len();
    debug_assert!(len >= 16);

    // SAFETY: SSE2 is baseline on x86_64; all slice reads stay within `rem[0..len]` and
    // `16 - k in 1..=16` bounds the 16-byte mask load strictly within `PREFIX_MASK_TBL[0..32]`.
    unsafe {
        let ptr = rem.as_ptr();
        let vdelim = _mm_set1_epi8(delim as i8);
        let mut or_acc = _mm_setzero_si128();
        let mut i = 0usize;
        while i + 16 <= len {
            let c = _mm_loadu_si128(ptr.add(i) as *const __m128i);
            let e = _mm_cmpeq_epi8(c, vdelim);
            let m = _mm_movemask_epi8(e) as u32;
            if m != 0 {
                let k = m.trailing_zeros() as usize;
                let mask =
                    _mm_loadu_si128(PREFIX_MASK_TBL.as_ptr().add(16 - k) as *const __m128i);
                or_acc = _mm_or_si128(or_acc, _mm_and_si128(c, mask));
                return (Some(i + k), _mm_movemask_epi8(or_acc) == 0);
            }
            or_acc = _mm_or_si128(or_acc, c);
            i += 16;
        }
        let mut tail_or = 0u8;
        while i < len {
            let b = *ptr.add(i);
            if b == delim {
                return (Some(i), _mm_movemask_epi8(or_acc) == 0 && tail_or < 0x80);
            }
            tail_or |= b;
            i += 1;
        }
        (None, _mm_movemask_epi8(or_acc) == 0 && tail_or < 0x80)
    }
}

#[inline]
pub(super) fn find_byte_or_non_ascii(
    haystack: &[u8],
    target: u8,
    ci_letter: bool,
) -> Option<usize> {
    let len = haystack.len();
    debug_assert!(len >= 16);

    // SAFETY: SSE2 is baseline on x86_64; `len >= 16` bounds all 64-byte and 16-byte loads.
    unsafe {
        let ptr = haystack.as_ptr();
        let vneedle = _mm_set1_epi8(target as i8);
        let vcase = _mm_set1_epi8(0x20);
        let mut i = 0usize;
        while i + 64 <= len {
            let c0 = _mm_loadu_si128(ptr.add(i) as *const __m128i);
            let c1 = _mm_loadu_si128(ptr.add(i + 16) as *const __m128i);
            let c2 = _mm_loadu_si128(ptr.add(i + 32) as *const __m128i);
            let c3 = _mm_loadu_si128(ptr.add(i + 48) as *const __m128i);
            let (e0, e1, e2, e3) = if ci_letter {
                (
                    _mm_cmpeq_epi8(_mm_or_si128(c0, vcase), vneedle),
                    _mm_cmpeq_epi8(_mm_or_si128(c1, vcase), vneedle),
                    _mm_cmpeq_epi8(_mm_or_si128(c2, vcase), vneedle),
                    _mm_cmpeq_epi8(_mm_or_si128(c3, vcase), vneedle),
                )
            } else {
                (
                    _mm_cmpeq_epi8(c0, vneedle),
                    _mm_cmpeq_epi8(c1, vneedle),
                    _mm_cmpeq_epi8(c2, vneedle),
                    _mm_cmpeq_epi8(c3, vneedle),
                )
            };
            let e_all = _mm_or_si128(_mm_or_si128(e0, e1), _mm_or_si128(e2, e3));
            let c_all = _mm_or_si128(_mm_or_si128(c0, c1), _mm_or_si128(c2, c3));
            if _mm_movemask_epi8(_mm_or_si128(e_all, c_all)) != 0 {
                let m0 = (_mm_movemask_epi8(e0) | _mm_movemask_epi8(c0)) as u32;
                if m0 != 0 {
                    return Some(i + m0.trailing_zeros() as usize);
                }
                let m1 = (_mm_movemask_epi8(e1) | _mm_movemask_epi8(c1)) as u32;
                if m1 != 0 {
                    return Some(i + 16 + m1.trailing_zeros() as usize);
                }
                let m2 = (_mm_movemask_epi8(e2) | _mm_movemask_epi8(c2)) as u32;
                if m2 != 0 {
                    return Some(i + 32 + m2.trailing_zeros() as usize);
                }
                let m3 = (_mm_movemask_epi8(e3) | _mm_movemask_epi8(c3)) as u32;
                return Some(i + 48 + m3.trailing_zeros() as usize);
            }
            i += 64;
        }
        while i + 16 <= len {
            let chunk = _mm_loadu_si128(ptr.add(i) as *const __m128i);
            let eq = if ci_letter {
                _mm_cmpeq_epi8(_mm_or_si128(chunk, vcase), vneedle)
            } else {
                _mm_cmpeq_epi8(chunk, vneedle)
            };
            let mask = (_mm_movemask_epi8(eq) | _mm_movemask_epi8(chunk)) as u32;
            if mask != 0 {
                return Some(i + mask.trailing_zeros() as usize);
            }
            i += 16;
        }
        if i < len {
            let tail_start = len - 16;
            let chunk = _mm_loadu_si128(ptr.add(tail_start) as *const __m128i);
            let eq = if ci_letter {
                _mm_cmpeq_epi8(_mm_or_si128(chunk, vcase), vneedle)
            } else {
                _mm_cmpeq_epi8(chunk, vneedle)
            };
            let mask = (_mm_movemask_epi8(eq) | _mm_movemask_epi8(chunk)) as u32;
            if mask != 0 {
                return Some(tail_start + mask.trailing_zeros() as usize);
            }
        }
        None
    }
}
