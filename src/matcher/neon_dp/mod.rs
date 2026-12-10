//! AArch64 NEON vertical SIMD Smith-Waterman DP kernels (16-lane `int8x16_t` and 8-lane `int16x8_t`).
//!
//! - `lane16`: 16-lane `int8x16_t` register-resident column-major DP (`m in 2..=4`, `w <= 255`),
//!   overflow-free because `4 * (16 + 10) + 10 = 114 <= 127` and minimum intermediate value is
//!   `-3 >= -128`.
//! - `lane8`: 8-lane `int16x8_t` banded vertical DP (`m in 2..=512`, `w <= 512`), packing windows
//!   via 8x8 NEON byte transpose and 2-column-batched `vqtbl4q_u8` bonus lookups.
//! - Both kernels support score-only and exact `(begin, end)` tracking, falling back to full
//!   matrix backtrace only on rare lanes where `s1 == left_h`.

#[cfg(all(target_arch = "aarch64", target_endian = "little"))]
mod lane16;
#[cfg(all(target_arch = "aarch64", target_endian = "little"))]
mod lane8;

#[cfg(all(target_arch = "aarch64", target_endian = "little"))]
mod shared {
    use core::arch::aarch64::*;
    use std::cell::RefCell;

    pub(crate) const MAX_W8: usize = 512;

    #[inline(always)]
    pub(super) fn row_mask(pat_byte: u8, cs: bool) -> u8 {
        if !cs && pat_byte.is_ascii_lowercase() {
            0x20
        } else {
            0x00
        }
    }

    /// Loads a 64-byte NEON table into four `uint8x16_t` registers for `vqtbl4q_u8`.
    ///
    /// # Safety
    /// `ptr` must be valid for unaligned reads of 64 bytes on AArch64.
    #[inline(always)]
    pub(super) unsafe fn load_tbl64(ptr: *const u8) -> uint8x16x4_t {
        uint8x16x4_t(
            vld1q_u8(ptr),
            vld1q_u8(ptr.add(16)),
            vld1q_u8(ptr.add(32)),
            vld1q_u8(ptr.add(48)),
        )
    }

    /// Transposes an 8x8 byte block in NEON registers using three butterfly stages.
    ///
    /// # Safety
    /// Pure register NEON intrinsics; caller must run on AArch64.
    #[inline(always)]
    pub(super) unsafe fn transpose_8x8(r: [uint8x8_t; 8]) -> [uint8x8_t; 8] {
        let a0 = vtrn1_u8(r[0], r[1]);
        let a1 = vtrn2_u8(r[0], r[1]);
        let a2 = vtrn1_u8(r[2], r[3]);
        let a3 = vtrn2_u8(r[2], r[3]);
        let a4 = vtrn1_u8(r[4], r[5]);
        let a5 = vtrn2_u8(r[4], r[5]);
        let a6 = vtrn1_u8(r[6], r[7]);
        let a7 = vtrn2_u8(r[6], r[7]);

        let b0 = vreinterpret_u8_u16(vtrn1_u16(vreinterpret_u16_u8(a0), vreinterpret_u16_u8(a2)));
        let b2 = vreinterpret_u8_u16(vtrn2_u16(vreinterpret_u16_u8(a0), vreinterpret_u16_u8(a2)));
        let b1 = vreinterpret_u8_u16(vtrn1_u16(vreinterpret_u16_u8(a1), vreinterpret_u16_u8(a3)));
        let b3 = vreinterpret_u8_u16(vtrn2_u16(vreinterpret_u16_u8(a1), vreinterpret_u16_u8(a3)));
        let b4 = vreinterpret_u8_u16(vtrn1_u16(vreinterpret_u16_u8(a4), vreinterpret_u16_u8(a6)));
        let b6 = vreinterpret_u8_u16(vtrn2_u16(vreinterpret_u16_u8(a4), vreinterpret_u16_u8(a6)));
        let b5 = vreinterpret_u8_u16(vtrn1_u16(vreinterpret_u16_u8(a5), vreinterpret_u16_u8(a7)));
        let b7 = vreinterpret_u8_u16(vtrn2_u16(vreinterpret_u16_u8(a5), vreinterpret_u16_u8(a7)));

        [
            vreinterpret_u8_u32(vtrn1_u32(vreinterpret_u32_u8(b0), vreinterpret_u32_u8(b4))),
            vreinterpret_u8_u32(vtrn1_u32(vreinterpret_u32_u8(b1), vreinterpret_u32_u8(b5))),
            vreinterpret_u8_u32(vtrn1_u32(vreinterpret_u32_u8(b2), vreinterpret_u32_u8(b6))),
            vreinterpret_u8_u32(vtrn1_u32(vreinterpret_u32_u8(b3), vreinterpret_u32_u8(b7))),
            vreinterpret_u8_u32(vtrn2_u32(vreinterpret_u32_u8(b0), vreinterpret_u32_u8(b4))),
            vreinterpret_u8_u32(vtrn2_u32(vreinterpret_u32_u8(b1), vreinterpret_u32_u8(b5))),
            vreinterpret_u8_u32(vtrn2_u32(vreinterpret_u32_u8(b2), vreinterpret_u32_u8(b6))),
            vreinterpret_u8_u32(vtrn2_u32(vreinterpret_u32_u8(b3), vreinterpret_u32_u8(b7))),
        ]
    }

    /// Loads up to 8 bytes from `text[off..]`, zero-padding lanes past the end of `text`.
    ///
    /// # Safety
    /// Caller must run on AArch64; all slice bounds are checked inside this function.
    #[inline(always)]
    pub(super) unsafe fn load8_safe(text: &[u8], off: usize) -> uint8x8_t {
        if text.len().saturating_sub(off) >= 8 {
            vld1_u8(text.as_ptr().add(off))
        } else if off < text.len() {
            let mut tmp = [0u8; 8];
            let rem = text.len() - off;
            core::ptr::copy_nonoverlapping(text.as_ptr().add(off), tmp.as_mut_ptr(), rem);
            vld1_u8(tmp.as_ptr())
        } else {
            vdup_n_u8(0)
        }
    }

    #[derive(Copy, Clone)]
    pub(crate) struct Win16<'a> {
        pub(crate) slot: usize,
        pub(crate) text: &'a [u8],
        pub(crate) sidx: usize,
        pub(crate) f_col: [u8; 4],
        pub(crate) last_col: u8,
    }

    impl Win16<'_> {
        pub(crate) const EMPTY: Self = Self {
            slot: 0,
            text: b"",
            sidx: 0,
            f_col: [0; 4],
            last_col: 0,
        };
    }

    #[derive(Copy, Clone)]
    pub(crate) struct Win8Meta<'a> {
        pub(crate) slot: usize,
        pub(crate) text: &'a [u8],
        pub(crate) sidx: usize,
        pub(crate) w: usize,
    }

    impl Win8Meta<'_> {
        pub(crate) const EMPTY: Self = Self {
            slot: 0,
            text: b"",
            sidx: 0,
            w: 0,
        };
    }

    #[derive(Copy, Clone)]
    pub(crate) struct BatchSurvivor {
        pub(crate) slot: usize,
        pub(crate) off: u32,
        pub(crate) len: u32,
        pub(crate) winners: [usize; 16],
    }

    #[repr(align(16))]
    pub(crate) struct NeonBatchWorkspace {
        pub(super) chars_t: [[u8; 8]; MAX_W8 + 8],
        pub(super) bonus_t: [[i8; 8]; MAX_W8 + 8],
        pub(super) h_row: [int16x8_t; MAX_W8],
        pub(super) bc_row: [int16x8_t; MAX_W8],
        pub(super) b_row: [uint16x8_t; MAX_W8],
        pub(crate) f_bins: Vec<u16>,
        pub(crate) l_bins: Vec<u16>,
        pub(crate) f_tmp: Vec<u16>,
        pub(crate) l_tmp: Vec<u16>,
        pub(crate) survivors: Vec<BatchSurvivor>,
    }

    impl NeonBatchWorkspace {
        fn new() -> Box<Self> {
            // SAFETY: Pure NEON register splat intrinsics with no memory access.
            unsafe {
                let z_s16 = vdupq_n_s16(0);
                let z_u16 = vdupq_n_u16(0);
                Box::new(Self {
                    chars_t: [[0u8; 8]; MAX_W8 + 8],
                    bonus_t: [[0i8; 8]; MAX_W8 + 8],
                    h_row: [z_s16; MAX_W8],
                    bc_row: [z_s16; MAX_W8],
                    b_row: [z_u16; MAX_W8],
                    f_bins: Vec::with_capacity(3 * 8 * 32),
                    l_bins: Vec::with_capacity(3 * 8 * 32),
                    f_tmp: Vec::with_capacity(32),
                    l_tmp: Vec::with_capacity(32),
                    survivors: Vec::with_capacity(256),
                })
            }
        }

        #[inline]
        pub(crate) fn ensure_bin_stride(&mut self, num_bins: usize, m: usize) {
            let needed = num_bins * 8 * m;
            if self.f_bins.len() < needed {
                self.f_bins.resize(needed, 0);
            }
            if self.l_bins.len() < needed {
                self.l_bins.resize(needed, 0);
            }
            if self.f_tmp.len() < m {
                self.f_tmp.resize(m, 0);
            }
            if self.l_tmp.len() < m {
                self.l_tmp.resize(m, 0);
            }
        }
    }

    thread_local! {
        static NEON_WS: RefCell<Option<Box<NeonBatchWorkspace>>> = const { RefCell::new(None) };
    }

    #[inline]
    pub(crate) fn with_neon_ws<R>(f: impl FnOnce(&mut NeonBatchWorkspace) -> R) -> R {
        NEON_WS.with(|cell| {
            if let Ok(mut guard) = cell.try_borrow_mut() {
                let ws = guard.get_or_insert_with(NeonBatchWorkspace::new);
                f(ws)
            } else {
                let mut local = NeonBatchWorkspace::new();
                f(&mut local)
            }
        })
    }
}

#[cfg(all(target_arch = "aarch64", target_endian = "little"))]
pub(super) use lane16::dispatch_16lane;
#[cfg(all(target_arch = "aarch64", target_endian = "little"))]
pub(super) use lane8::dispatch_8lane;
#[cfg(all(target_arch = "aarch64", target_endian = "little"))]
pub(super) use shared::{
    with_neon_ws, BatchSurvivor, NeonBatchWorkspace, Win16, Win8Meta, MAX_W8,
};

#[cfg(test)]
#[path = "../neon_dp_tests.rs"]
mod tests;
