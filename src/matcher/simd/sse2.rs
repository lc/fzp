//! x86_64 SSE2 byte-scanning kernels.

use core::arch::x86_64::*;

use super::{all_chunks_64_16, scan_16_with_tail, PREFIX_MASK_TBL};

/// # Safety
/// Caller must run on x86_64 with SSE2 (baseline on `x86_64`).
#[inline(always)]
unsafe fn cmp_eq_16<const CI: bool>(chunk: __m128i, vneedle: __m128i, vcase: __m128i) -> __m128i {
    if CI {
        _mm_cmpeq_epi8(_mm_or_si128(chunk, vcase), vneedle)
    } else {
        _mm_cmpeq_epi8(chunk, vneedle)
    }
}

/// Scans `ptr[i..len]` in 16-byte steps plus an overlapping tail load at `len - 16`.
///
/// # Safety
/// `len >= 16`, `i <= len`, and `ptr` must be valid for reads of `len` bytes.
#[inline(always)]
unsafe fn scan_tail_16<const CI: bool>(
    ptr: *const u8,
    len: usize,
    i: usize,
    vneedle: __m128i,
    vcase: __m128i,
) -> Option<usize> {
    scan_16_with_tail(len, i, |off| {
        let eq = cmp_eq_16::<CI>(
            _mm_loadu_si128(ptr.add(off) as *const __m128i),
            vneedle,
            vcase,
        );
        let mask = _mm_movemask_epi8(eq) as u32;
        (mask != 0).then_some(mask.trailing_zeros() as usize)
    })
}

#[inline(always)]
pub(super) fn is_all_ascii(bytes: &[u8]) -> bool {
    let ptr = bytes.as_ptr();
    // SAFETY: SSE2 is baseline on x86_64; `all_chunks_64_16` guarantees `bytes.len() >= 16`,
    // `off + 64 <= len` in `ok64`, and `off + 16 <= len` in `ok16`.
    unsafe {
        all_chunks_64_16(
            bytes.len(),
            |off| {
                let v0 = _mm_loadu_si128(ptr.add(off) as *const __m128i);
                let v1 = _mm_loadu_si128(ptr.add(off + 16) as *const __m128i);
                let v2 = _mm_loadu_si128(ptr.add(off + 32) as *const __m128i);
                let v3 = _mm_loadu_si128(ptr.add(off + 48) as *const __m128i);
                let acc = _mm_or_si128(_mm_or_si128(v0, v1), _mm_or_si128(v2, v3));
                _mm_movemask_epi8(acc) == 0
            },
            |off| _mm_movemask_epi8(_mm_loadu_si128(ptr.add(off) as *const __m128i)) == 0,
        )
    }
}

#[inline(always)]
fn find_byte_impl<const CI: bool>(haystack: &[u8], target: u8) -> Option<usize> {
    let len = haystack.len();
    assert!(len >= 16);

    // SAFETY: SSE2 is baseline on x86_64; `len >= 16` satisfies `scan_tail_16`.
    unsafe {
        let vneedle = _mm_set1_epi8(target as i8);
        let vcase = _mm_set1_epi8(0x20);
        scan_tail_16::<CI>(haystack.as_ptr(), len, 0, vneedle, vcase)
    }
}

#[inline(always)]
pub(super) fn find_byte(haystack: &[u8], needle: u8) -> Option<usize> {
    find_byte_impl::<false>(haystack, needle)
}

#[inline(always)]
pub(super) fn find_byte_ci(haystack: &[u8], lower: u8) -> Option<usize> {
    debug_assert!(lower.is_ascii_lowercase());
    find_byte_impl::<true>(haystack, lower)
}

#[inline(always)]
fn rfind_byte_impl<const CI: bool>(haystack: &[u8], target: u8) -> Option<usize> {
    let len = haystack.len();
    assert!(len >= 16);

    // SAFETY: SSE2 is baseline on x86_64; `len >= 16` bounds all 16-byte loads to `haystack`.
    unsafe {
        let ptr = haystack.as_ptr();
        let vneedle = _mm_set1_epi8(target as i8);
        let vcase = _mm_set1_epi8(0x20);
        let mut i = len;
        while i >= 16 {
            i -= 16;
            let eq = cmp_eq_16::<CI>(
                _mm_loadu_si128(ptr.add(i) as *const __m128i),
                vneedle,
                vcase,
            );
            let mask = _mm_movemask_epi8(eq) as u32;
            if mask != 0 {
                return Some(i + (31 - mask.leading_zeros()) as usize);
            }
        }
        if i > 0 {
            let eq = cmp_eq_16::<CI>(_mm_loadu_si128(ptr as *const __m128i), vneedle, vcase);
            let mask = _mm_movemask_epi8(eq) as u32;
            if mask != 0 {
                return Some((31 - mask.leading_zeros()) as usize);
            }
        }
        None
    }
}

#[inline(always)]
pub(super) fn rfind_byte(haystack: &[u8], needle: u8) -> Option<usize> {
    rfind_byte_impl::<false>(haystack, needle)
}

#[inline(always)]
pub(super) fn rfind_byte_ci(haystack: &[u8], lower: u8) -> Option<usize> {
    debug_assert!(lower.is_ascii_lowercase());
    rfind_byte_impl::<true>(haystack, lower)
}

#[inline(always)]
fn find_byte_64_impl<const CI: bool>(haystack: &[u8], target: u8) -> Option<usize> {
    let len = haystack.len();
    assert!(len >= 64);

    // SAFETY: SSE2 is baseline on x86_64; `i + 64 <= len` bounds the unrolled loop and
    // `len >= 64 >= 16` satisfies `scan_tail_16`.
    unsafe {
        let ptr = haystack.as_ptr();
        let vneedle = _mm_set1_epi8(target as i8);
        let vcase = _mm_set1_epi8(0x20);
        let mut i = 0usize;
        while i + 64 <= len {
            let e0 = cmp_eq_16::<CI>(
                _mm_loadu_si128(ptr.add(i) as *const __m128i),
                vneedle,
                vcase,
            );
            let e1 = cmp_eq_16::<CI>(
                _mm_loadu_si128(ptr.add(i + 16) as *const __m128i),
                vneedle,
                vcase,
            );
            let e2 = cmp_eq_16::<CI>(
                _mm_loadu_si128(ptr.add(i + 32) as *const __m128i),
                vneedle,
                vcase,
            );
            let e3 = cmp_eq_16::<CI>(
                _mm_loadu_si128(ptr.add(i + 48) as *const __m128i),
                vneedle,
                vcase,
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
        scan_tail_16::<CI>(ptr, len, i, vneedle, vcase)
    }
}

#[inline(always)]
pub(super) fn find_byte_64(haystack: &[u8], needle: u8) -> Option<usize> {
    find_byte_64_impl::<false>(haystack, needle)
}

#[inline(always)]
pub(super) fn find_byte_ci_64(haystack: &[u8], lower: u8) -> Option<usize> {
    debug_assert!(lower.is_ascii_lowercase());
    find_byte_64_impl::<true>(haystack, lower)
}

#[inline(always)]
pub(super) fn find_delim_and_ascii_16(rem: &[u8], delim: u8) -> (Option<usize>, bool) {
    let len = rem.len();
    assert!(len >= 16);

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
                let mask = _mm_loadu_si128(PREFIX_MASK_TBL.as_ptr().add(16 - k) as *const __m128i);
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

#[inline(always)]
fn find_byte_or_non_ascii_impl<const CI: bool>(haystack: &[u8], target: u8) -> Option<usize> {
    let len = haystack.len();
    assert!(len >= 16);

    // SAFETY: SSE2 is baseline on x86_64; `i + 64 <= len` and `i + 16 <= len` guard bulk loops,
    // and `len >= 16` guards the overlapping tail load at `len - 16`.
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
            let e0 = cmp_eq_16::<CI>(c0, vneedle, vcase);
            let e1 = cmp_eq_16::<CI>(c1, vneedle, vcase);
            let e2 = cmp_eq_16::<CI>(c2, vneedle, vcase);
            let e3 = cmp_eq_16::<CI>(c3, vneedle, vcase);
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
        scan_16_with_tail(len, i, |off| {
            let chunk = _mm_loadu_si128(ptr.add(off) as *const __m128i);
            let eq = cmp_eq_16::<CI>(chunk, vneedle, vcase);
            let mask = (_mm_movemask_epi8(eq) | _mm_movemask_epi8(chunk)) as u32;
            (mask != 0).then_some(mask.trailing_zeros() as usize)
        })
    }
}

#[inline(always)]
pub(super) fn find_byte_or_non_ascii(
    haystack: &[u8],
    target: u8,
    ci_letter: bool,
) -> Option<usize> {
    if ci_letter {
        find_byte_or_non_ascii_impl::<true>(haystack, target)
    } else {
        find_byte_or_non_ascii_impl::<false>(haystack, target)
    }
}
