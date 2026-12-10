//! Little-endian AArch64 NEON byte-scanning kernels.

use core::arch::aarch64::*;

use super::{all_chunks_64_16, scan_16_with_tail, PREFIX_MASK_TBL};

/// Extracts a 64-bit nibble mask from a 16-byte NEON comparison result (`0x00` or `0xFF` per lane).
///
/// Shifting each 16-bit lane pair right by 4 with `vshrn_n_u16::<4>` packs lane `k` (`0..16`)
/// into nibble `k` (bits `4*k .. 4*k + 4`) on little-endian AArch64:
/// - First matching lane: `(mask.trailing_zeros() >> 2) as usize`
/// - Last matching lane: `15 - ((mask.leading_zeros() >> 2) as usize)`
///
/// # Safety
/// Caller must run on little-endian AArch64 with NEON (baseline on `aarch64`).
#[inline(always)]
unsafe fn neon_nibble_mask(eq: uint8x16_t) -> u64 {
    let narrowed = vshrn_n_u16::<4>(vreinterpretq_u16_u8(eq));
    vget_lane_u64::<0>(vreinterpret_u64_u8(narrowed))
}

/// # Safety
/// Caller must run on AArch64 with NEON.
#[inline(always)]
unsafe fn cmp_eq_16<const CI: bool>(
    chunk: uint8x16_t,
    vneedle: uint8x16_t,
    vcase: uint8x16_t,
) -> uint8x16_t {
    if CI {
        vceqq_u8(vorrq_u8(chunk, vcase), vneedle)
    } else {
        vceqq_u8(chunk, vneedle)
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
    vneedle: uint8x16_t,
    vcase: uint8x16_t,
) -> Option<usize> {
    scan_16_with_tail(len, i, |off| {
        let eq = cmp_eq_16::<CI>(vld1q_u8(ptr.add(off)), vneedle, vcase);
        let mask = neon_nibble_mask(eq);
        (mask != 0).then_some((mask.trailing_zeros() >> 2) as usize)
    })
}

#[inline(always)]
pub(super) fn is_all_ascii(bytes: &[u8]) -> bool {
    let ptr = bytes.as_ptr();
    // SAFETY: `all_chunks_64_16` enforces `bytes.len() >= 16` and guarantees `off + 64 <= len`
    // in `ok64` and `off + 16 <= len` in `ok16`.
    unsafe {
        all_chunks_64_16(
            bytes.len(),
            |off| {
                let v0 = vld1q_u8(ptr.add(off));
                let v1 = vld1q_u8(ptr.add(off + 16));
                let v2 = vld1q_u8(ptr.add(off + 32));
                let v3 = vld1q_u8(ptr.add(off + 48));
                let acc = vorrq_u8(vorrq_u8(v0, v1), vorrq_u8(v2, v3));
                vmaxvq_u8(acc) < 0x80
            },
            |off| vmaxvq_u8(vld1q_u8(ptr.add(off))) < 0x80,
        )
    }
}

#[inline(always)]
fn find_byte_impl<const CI: bool>(haystack: &[u8], target: u8) -> Option<usize> {
    let len = haystack.len();
    assert!(len >= 16);

    // SAFETY: `len >= 16` and `haystack` is readable for `len` bytes.
    unsafe {
        let vneedle = vdupq_n_u8(target);
        let vcase = vdupq_n_u8(0x20);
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

    // SAFETY: `len >= 16` bounds every 16-byte load (`i -= 16` while `i >= 16`, plus the
    // overlapping head load `[0..16]`) strictly within `haystack[0..len]`.
    unsafe {
        let ptr = haystack.as_ptr();
        let vneedle = vdupq_n_u8(target);
        let vcase = vdupq_n_u8(0x20);
        let mut i = len;
        while i >= 16 {
            i -= 16;
            let eq = cmp_eq_16::<CI>(vld1q_u8(ptr.add(i)), vneedle, vcase);
            let mask = neon_nibble_mask(eq);
            if mask != 0 {
                return Some(i + 15 - (mask.leading_zeros() >> 2) as usize);
            }
        }
        if i > 0 {
            // Overlapping head load `[0..16]`: bytes `[i..16)` already had no match.
            let eq = cmp_eq_16::<CI>(vld1q_u8(ptr), vneedle, vcase);
            let mask = neon_nibble_mask(eq);
            if mask != 0 {
                return Some(15 - (mask.leading_zeros() >> 2) as usize);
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

    // SAFETY: `while i + 64 <= len` bounds the 64-byte unrolled loads, and `len >= 64 >= 16`
    // satisfies `scan_tail_16` over `haystack[0..len]`.
    unsafe {
        let ptr = haystack.as_ptr();
        let vneedle = vdupq_n_u8(target);
        let vcase = vdupq_n_u8(0x20);
        let mut i = 0usize;
        while i + 64 <= len {
            let e0 = cmp_eq_16::<CI>(vld1q_u8(ptr.add(i)), vneedle, vcase);
            let e1 = cmp_eq_16::<CI>(vld1q_u8(ptr.add(i + 16)), vneedle, vcase);
            let e2 = cmp_eq_16::<CI>(vld1q_u8(ptr.add(i + 32)), vneedle, vcase);
            let e3 = cmp_eq_16::<CI>(vld1q_u8(ptr.add(i + 48)), vneedle, vcase);
            let e_all = vorrq_u8(vorrq_u8(e0, e1), vorrq_u8(e2, e3));
            if vmaxvq_u8(e_all) != 0 {
                let m0 = neon_nibble_mask(e0);
                if m0 != 0 {
                    return Some(i + (m0.trailing_zeros() >> 2) as usize);
                }
                let m1 = neon_nibble_mask(e1);
                if m1 != 0 {
                    return Some(i + 16 + (m1.trailing_zeros() >> 2) as usize);
                }
                let m2 = neon_nibble_mask(e2);
                if m2 != 0 {
                    return Some(i + 32 + (m2.trailing_zeros() >> 2) as usize);
                }
                let m3 = neon_nibble_mask(e3);
                return Some(i + 48 + (m3.trailing_zeros() >> 2) as usize);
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

    // SAFETY: All slice reads stay within `rem[0..len]`. When a delimiter hits (non-zero `m`),
    // `k in 0..16`, so `16 - k in 1..=16` and the 16-byte load stays within `PREFIX_MASK_TBL[0..32]`.
    unsafe {
        let ptr = rem.as_ptr();
        let vdelim = vdupq_n_u8(delim);
        let mut or_acc = vdupq_n_u8(0);
        let mut i = 0usize;
        while i + 16 <= len {
            let c = vld1q_u8(ptr.add(i));
            let e = vceqq_u8(c, vdelim);
            let m = neon_nibble_mask(e);
            if m != 0 {
                let k = (m.trailing_zeros() >> 2) as usize;
                // Mask out lane `k` (`delim`) and lanes `> k` so post-delimiter bytes cannot taint `or_acc`.
                let mask = vld1q_u8(PREFIX_MASK_TBL.as_ptr().add(16 - k));
                or_acc = vorrq_u8(or_acc, vandq_u8(c, mask));
                return (Some(i + k), vmaxvq_u8(or_acc) < 0x80);
            }
            or_acc = vorrq_u8(or_acc, c);
            i += 16;
        }
        let mut tail_or = 0u8;
        while i < len {
            let b = *ptr.add(i);
            if b == delim {
                return (Some(i), vmaxvq_u8(or_acc) < 0x80 && tail_or < 0x80);
            }
            tail_or |= b;
            i += 1;
        }
        (None, vmaxvq_u8(or_acc) < 0x80 && tail_or < 0x80)
    }
}

#[inline(always)]
fn find_byte_or_non_ascii_impl<const CI: bool>(haystack: &[u8], target: u8) -> Option<usize> {
    let len = haystack.len();
    assert!(len >= 16);

    // SAFETY: `while i + 64 <= len` bounds the 64-byte loop, `while i + 16 <= len` bounds the
    // 16-byte loop, and `len >= 16` bounds the overlapping tail load at `len - 16`.
    unsafe {
        let ptr = haystack.as_ptr();
        let vneedle = vdupq_n_u8(target);
        let vcase = vdupq_n_u8(0x20);
        let mut i = 0usize;
        while i + 64 <= len {
            let c0 = vld1q_u8(ptr.add(i));
            let c1 = vld1q_u8(ptr.add(i + 16));
            let c2 = vld1q_u8(ptr.add(i + 32));
            let c3 = vld1q_u8(ptr.add(i + 48));
            let e0 = cmp_eq_16::<CI>(c0, vneedle, vcase);
            let e1 = cmp_eq_16::<CI>(c1, vneedle, vcase);
            let e2 = cmp_eq_16::<CI>(c2, vneedle, vcase);
            let e3 = cmp_eq_16::<CI>(c3, vneedle, vcase);
            let e_all = vorrq_u8(vorrq_u8(e0, e1), vorrq_u8(e2, e3));
            let c_all = vorrq_u8(vorrq_u8(c0, c1), vorrq_u8(c2, c3));
            if vmaxvq_u8(vorrq_u8(e_all, c_all)) >= 0x80 {
                let h0 = vorrq_u8(e0, vcltzq_s8(vreinterpretq_s8_u8(c0)));
                let m0 = neon_nibble_mask(h0);
                if m0 != 0 {
                    return Some(i + (m0.trailing_zeros() >> 2) as usize);
                }
                let h1 = vorrq_u8(e1, vcltzq_s8(vreinterpretq_s8_u8(c1)));
                let m1 = neon_nibble_mask(h1);
                if m1 != 0 {
                    return Some(i + 16 + (m1.trailing_zeros() >> 2) as usize);
                }
                let h2 = vorrq_u8(e2, vcltzq_s8(vreinterpretq_s8_u8(c2)));
                let m2 = neon_nibble_mask(h2);
                if m2 != 0 {
                    return Some(i + 32 + (m2.trailing_zeros() >> 2) as usize);
                }
                let h3 = vorrq_u8(e3, vcltzq_s8(vreinterpretq_s8_u8(c3)));
                let m3 = neon_nibble_mask(h3);
                return Some(i + 48 + (m3.trailing_zeros() >> 2) as usize);
            }
            i += 64;
        }
        scan_16_with_tail(len, i, |off| {
            let chunk = vld1q_u8(ptr.add(off));
            let eq = cmp_eq_16::<CI>(chunk, vneedle, vcase);
            let hit = vorrq_u8(eq, vcltzq_s8(vreinterpretq_s8_u8(chunk)));
            let mask = neon_nibble_mask(hit);
            (mask != 0).then_some((mask.trailing_zeros() >> 2) as usize)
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
