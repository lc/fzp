//! Little-endian AArch64 NEON byte-scanning kernels.

use core::arch::aarch64::*;

use super::PREFIX_MASK_TBL;

/// Extracts a 64-bit nibble mask from a 16-byte NEON comparison result (`0x00` or `0xFF` per lane).
///
/// Shifting each 16-bit lane pair right by 4 with `vshrn_n_u16::<4>` packs lane `k` (`0..16`)
/// into nibble `k` (bits `4*k .. 4*k + 4`) on little-endian AArch64:
/// - First matching lane: `(mask.trailing_zeros() >> 2) as usize`
/// - Last matching lane: `15 - ((mask.leading_zeros() >> 2) as usize)`
#[inline(always)]
unsafe fn neon_nibble_mask(eq: uint8x16_t) -> u64 {
    let narrowed = vshrn_n_u16::<4>(vreinterpretq_u16_u8(eq));
    vget_lane_u64::<0>(vreinterpret_u64_u8(narrowed))
}

#[inline]
pub(super) fn is_all_ascii(bytes: &[u8]) -> bool {
    let len = bytes.len();
    debug_assert!(len >= 16);

    // SAFETY: `len >= 16` guarantees every 16-byte unaligned load (including the overlapping
    // tail load at `len - 16`) reads strictly within `bytes[0..len]`.
    unsafe {
        let ptr = bytes.as_ptr();
        let mut i = 0usize;
        while i + 64 <= len {
            let v0 = vld1q_u8(ptr.add(i));
            let v1 = vld1q_u8(ptr.add(i + 16));
            let v2 = vld1q_u8(ptr.add(i + 32));
            let v3 = vld1q_u8(ptr.add(i + 48));
            let acc = vorrq_u8(vorrq_u8(v0, v1), vorrq_u8(v2, v3));
            if vmaxvq_u8(acc) >= 0x80 {
                return false;
            }
            i += 64;
        }
        while i + 16 <= len {
            let v = vld1q_u8(ptr.add(i));
            if vmaxvq_u8(v) >= 0x80 {
                return false;
            }
            i += 16;
        }
        if i < len {
            let v = vld1q_u8(ptr.add(len - 16));
            if vmaxvq_u8(v) >= 0x80 {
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

    // SAFETY: `len >= 16` guarantees all 16-byte loads stay within `haystack[0..len]`.
    unsafe {
        let ptr = haystack.as_ptr();
        let vneedle = vdupq_n_u8(needle);
        let mut i = 0usize;
        while i + 16 <= len {
            let chunk = vld1q_u8(ptr.add(i));
            let eq = vceqq_u8(chunk, vneedle);
            let mask = neon_nibble_mask(eq);
            if mask != 0 {
                return Some(i + (mask.trailing_zeros() >> 2) as usize);
            }
            i += 16;
        }
        if i < len {
            // Overlapping tail load: bytes in `(len - 16)..i` were already checked and had no match.
            let tail_start = len - 16;
            let chunk = vld1q_u8(ptr.add(tail_start));
            let eq = vceqq_u8(chunk, vneedle);
            let mask = neon_nibble_mask(eq);
            if mask != 0 {
                return Some(tail_start + (mask.trailing_zeros() >> 2) as usize);
            }
        }
        None
    }
}

#[inline]
pub(super) fn find_byte_ci(haystack: &[u8], lower: u8) -> Option<usize> {
    let len = haystack.len();
    debug_assert!(len >= 16 && lower.is_ascii_lowercase());

    // SAFETY: `len >= 16` guarantees all 16-byte loads stay within `haystack[0..len]`.
    unsafe {
        let ptr = haystack.as_ptr();
        let vneedle = vdupq_n_u8(lower);
        let vcase = vdupq_n_u8(0x20);
        let mut i = 0usize;
        while i + 16 <= len {
            let chunk = vld1q_u8(ptr.add(i));
            let eq = vceqq_u8(vorrq_u8(chunk, vcase), vneedle);
            let mask = neon_nibble_mask(eq);
            if mask != 0 {
                return Some(i + (mask.trailing_zeros() >> 2) as usize);
            }
            i += 16;
        }
        if i < len {
            let tail_start = len - 16;
            let chunk = vld1q_u8(ptr.add(tail_start));
            let eq = vceqq_u8(vorrq_u8(chunk, vcase), vneedle);
            let mask = neon_nibble_mask(eq);
            if mask != 0 {
                return Some(tail_start + (mask.trailing_zeros() >> 2) as usize);
            }
        }
        None
    }
}

#[inline]
pub(super) fn rfind_byte(haystack: &[u8], needle: u8) -> Option<usize> {
    let len = haystack.len();
    debug_assert!(len >= 16);

    // SAFETY: `len >= 16` guarantees all 16-byte loads stay within `haystack[0..len]`.
    unsafe {
        let ptr = haystack.as_ptr();
        let vneedle = vdupq_n_u8(needle);
        let mut i = len;
        while i >= 16 {
            i -= 16;
            let chunk = vld1q_u8(ptr.add(i));
            let eq = vceqq_u8(chunk, vneedle);
            let mask = neon_nibble_mask(eq);
            if mask != 0 {
                return Some(i + 15 - (mask.leading_zeros() >> 2) as usize);
            }
        }
        if i > 0 {
            // Overlapping head load `[0..16]`: bytes `[i..16)` already had no match.
            let chunk = vld1q_u8(ptr);
            let eq = vceqq_u8(chunk, vneedle);
            let mask = neon_nibble_mask(eq);
            if mask != 0 {
                return Some(15 - (mask.leading_zeros() >> 2) as usize);
            }
        }
        None
    }
}

#[inline]
pub(super) fn rfind_byte_ci(haystack: &[u8], lower: u8) -> Option<usize> {
    let len = haystack.len();
    debug_assert!(len >= 16 && lower.is_ascii_lowercase());

    // SAFETY: `len >= 16` guarantees all 16-byte loads stay within `haystack[0..len]`.
    unsafe {
        let ptr = haystack.as_ptr();
        let vneedle = vdupq_n_u8(lower);
        let vcase = vdupq_n_u8(0x20);
        let mut i = len;
        while i >= 16 {
            i -= 16;
            let chunk = vld1q_u8(ptr.add(i));
            let eq = vceqq_u8(vorrq_u8(chunk, vcase), vneedle);
            let mask = neon_nibble_mask(eq);
            if mask != 0 {
                return Some(i + 15 - (mask.leading_zeros() >> 2) as usize);
            }
        }
        if i > 0 {
            let chunk = vld1q_u8(ptr);
            let eq = vceqq_u8(vorrq_u8(chunk, vcase), vneedle);
            let mask = neon_nibble_mask(eq);
            if mask != 0 {
                return Some(15 - (mask.leading_zeros() >> 2) as usize);
            }
        }
        None
    }
}

#[inline]
pub(super) fn find_byte_64(haystack: &[u8], needle: u8) -> Option<usize> {
    let len = haystack.len();
    debug_assert!(len >= 64);

    // SAFETY: `len >= 64` guarantees all 64-byte and 16-byte loads stay within `haystack[0..len]`.
    unsafe {
        let ptr = haystack.as_ptr();
        let vneedle = vdupq_n_u8(needle);
        let mut i = 0usize;
        while i + 64 <= len {
            let c0 = vld1q_u8(ptr.add(i));
            let c1 = vld1q_u8(ptr.add(i + 16));
            let c2 = vld1q_u8(ptr.add(i + 32));
            let c3 = vld1q_u8(ptr.add(i + 48));
            let e0 = vceqq_u8(c0, vneedle);
            let e1 = vceqq_u8(c1, vneedle);
            let e2 = vceqq_u8(c2, vneedle);
            let e3 = vceqq_u8(c3, vneedle);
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
        while i + 16 <= len {
            let chunk = vld1q_u8(ptr.add(i));
            let eq = vceqq_u8(chunk, vneedle);
            let mask = neon_nibble_mask(eq);
            if mask != 0 {
                return Some(i + (mask.trailing_zeros() >> 2) as usize);
            }
            i += 16;
        }
        if i < len {
            let tail_start = len - 16;
            let chunk = vld1q_u8(ptr.add(tail_start));
            let eq = vceqq_u8(chunk, vneedle);
            let mask = neon_nibble_mask(eq);
            if mask != 0 {
                return Some(tail_start + (mask.trailing_zeros() >> 2) as usize);
            }
        }
        None
    }
}

#[inline]
pub(super) fn find_byte_ci_64(haystack: &[u8], lower: u8) -> Option<usize> {
    let len = haystack.len();
    debug_assert!(len >= 64 && lower.is_ascii_lowercase());

    // SAFETY: `len >= 64` guarantees all 64-byte and 16-byte loads stay within `haystack[0..len]`.
    unsafe {
        let ptr = haystack.as_ptr();
        let vneedle = vdupq_n_u8(lower);
        let vcase = vdupq_n_u8(0x20);
        let mut i = 0usize;
        while i + 64 <= len {
            let c0 = vld1q_u8(ptr.add(i));
            let c1 = vld1q_u8(ptr.add(i + 16));
            let c2 = vld1q_u8(ptr.add(i + 32));
            let c3 = vld1q_u8(ptr.add(i + 48));
            let e0 = vceqq_u8(vorrq_u8(c0, vcase), vneedle);
            let e1 = vceqq_u8(vorrq_u8(c1, vcase), vneedle);
            let e2 = vceqq_u8(vorrq_u8(c2, vcase), vneedle);
            let e3 = vceqq_u8(vorrq_u8(c3, vcase), vneedle);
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
        while i + 16 <= len {
            let chunk = vld1q_u8(ptr.add(i));
            let eq = vceqq_u8(vorrq_u8(chunk, vcase), vneedle);
            let mask = neon_nibble_mask(eq);
            if mask != 0 {
                return Some(i + (mask.trailing_zeros() >> 2) as usize);
            }
            i += 16;
        }
        if i < len {
            let tail_start = len - 16;
            let chunk = vld1q_u8(ptr.add(tail_start));
            let eq = vceqq_u8(vorrq_u8(chunk, vcase), vneedle);
            let mask = neon_nibble_mask(eq);
            if mask != 0 {
                return Some(tail_start + (mask.trailing_zeros() >> 2) as usize);
            }
        }
        None
    }
}

#[inline]
pub(super) fn find_delim_and_ascii_16(rem: &[u8], delim: u8) -> (Option<usize>, bool) {
    let len = rem.len();
    debug_assert!(len >= 16);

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

#[inline]
pub(super) fn find_byte_or_non_ascii(
    haystack: &[u8],
    target: u8,
    ci_letter: bool,
) -> Option<usize> {
    let len = haystack.len();
    debug_assert!(len >= 16);

    // SAFETY: `len >= 16` guarantees all 64-byte and 16-byte loads stay within `haystack[0..len]`.
    unsafe {
        let ptr = haystack.as_ptr();
        let vneedle = vdupq_n_u8(target);
        let vcase = vdupq_n_u8(0x20);
        let mut i = 0usize;
        if ci_letter {
            while i + 64 <= len {
                let c0 = vld1q_u8(ptr.add(i));
                let c1 = vld1q_u8(ptr.add(i + 16));
                let c2 = vld1q_u8(ptr.add(i + 32));
                let c3 = vld1q_u8(ptr.add(i + 48));
                let e0 = vceqq_u8(vorrq_u8(c0, vcase), vneedle);
                let e1 = vceqq_u8(vorrq_u8(c1, vcase), vneedle);
                let e2 = vceqq_u8(vorrq_u8(c2, vcase), vneedle);
                let e3 = vceqq_u8(vorrq_u8(c3, vcase), vneedle);
                let e_all = vorrq_u8(vorrq_u8(e0, e1), vorrq_u8(e2, e3));
                let c_all = vorrq_u8(vorrq_u8(c0, c1), vorrq_u8(c2, c3));
                let combined = vorrq_u8(e_all, c_all);
                if vmaxvq_u8(combined) >= 0x80 {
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
        } else {
            while i + 64 <= len {
                let c0 = vld1q_u8(ptr.add(i));
                let c1 = vld1q_u8(ptr.add(i + 16));
                let c2 = vld1q_u8(ptr.add(i + 32));
                let c3 = vld1q_u8(ptr.add(i + 48));
                let e0 = vceqq_u8(c0, vneedle);
                let e1 = vceqq_u8(c1, vneedle);
                let e2 = vceqq_u8(c2, vneedle);
                let e3 = vceqq_u8(c3, vneedle);
                let e_all = vorrq_u8(vorrq_u8(e0, e1), vorrq_u8(e2, e3));
                let c_all = vorrq_u8(vorrq_u8(c0, c1), vorrq_u8(c2, c3));
                let combined = vorrq_u8(e_all, c_all);
                if vmaxvq_u8(combined) >= 0x80 {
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
        }
        while i + 16 <= len {
            let chunk = vld1q_u8(ptr.add(i));
            let eq = if ci_letter {
                vceqq_u8(vorrq_u8(chunk, vcase), vneedle)
            } else {
                vceqq_u8(chunk, vneedle)
            };
            let non_ascii = vcltzq_s8(vreinterpretq_s8_u8(chunk));
            let hit = vorrq_u8(eq, non_ascii);
            let mask = neon_nibble_mask(hit);
            if mask != 0 {
                return Some(i + (mask.trailing_zeros() >> 2) as usize);
            }
            i += 16;
        }
        if i < len {
            let tail_start = len - 16;
            let chunk = vld1q_u8(ptr.add(tail_start));
            let eq = if ci_letter {
                vceqq_u8(vorrq_u8(chunk, vcase), vneedle)
            } else {
                vceqq_u8(chunk, vneedle)
            };
            let non_ascii = vcltzq_s8(vreinterpretq_s8_u8(chunk));
            let hit = vorrq_u8(eq, non_ascii);
            let mask = neon_nibble_mask(hit);
            if mask != 0 {
                return Some(tail_start + (mask.trailing_zeros() >> 2) as usize);
            }
        }
        None
    }
}
