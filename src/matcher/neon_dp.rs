//! AArch64 NEON vertical SIMD Smith-Waterman DP kernels (16-lane `int8x16_t` and 8-lane `int16x8_t`).
//!
//! - **16-lane `int8x16_t` register-resident column-major DP** (`m in 2..=4`, `w <= 255`):
//!   overflow-free because `4 * (16 + 10) + 10 = 114 <= 127` and minimum intermediate value is
//!   `-3 >= -128`. Keeps all DP rows in NEON registers without RAM `h_row`/`bc_row` traffic.
//! - **8-lane `int16x8_t` vertical DP** (`m in 2..=512`, `w <= 512`):
//!   packs windows via NEON 8x8 byte transpose (`vtrn1`/`vtrn2`) and 2-column-batched `vqtbl4q_u8`
//!   bonus lookups, then runs zero-gather `b_carry` DP with per-row `[min_f..=max_l]` bands.
//! - Both kernels support score-only and exact `(begin, end)` tracking, falling back to full
//!   matrix Phase 4 backtrace only on rare lanes where `s1 == prev_h`.

#[cfg(all(target_arch = "aarch64", target_endian = "little"))]
mod kernels {
    use core::arch::aarch64::*;
    use std::cell::RefCell;

    use crate::domain::{ScoreScheme, TermMatch};
    use crate::matcher::dp_ascii::exact_matrix_term_ascii;
    use crate::matcher::scoring::{
        ascii_class_table, bonus_lut_u8, initial_class, BONUS_BOUNDARY, BONUS_CONSECUTIVE,
        SCORE_GAP_EXTENSION, SCORE_GAP_START, SCORE_MATCH,
    };
    use crate::ports::MatcherScratch;

    pub(crate) const MAX_W8: usize = 512;

    #[inline(always)]
    fn row_mask(pat_byte: u8, cs: bool) -> u8 {
        if !cs && pat_byte.is_ascii_lowercase() {
            0x20
        } else {
            0x00
        }
    }

    #[inline(always)]
    unsafe fn load_tbl64(ptr: *const u8) -> uint8x16x4_t {
        uint8x16x4_t(
            vld1q_u8(ptr),
            vld1q_u8(ptr.add(16)),
            vld1q_u8(ptr.add(32)),
            vld1q_u8(ptr.add(48)),
        )
    }

    #[inline(always)]
    unsafe fn transpose_8x8(r: [uint8x8_t; 8]) -> [uint8x8_t; 8] {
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

    #[inline(always)]
    unsafe fn load8_safe(text: &[u8], off: usize) -> uint8x8_t {
        if off + 8 <= text.len() {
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
        chars_t: [[u8; 8]; MAX_W8 + 8],
        bonus_t: [[i8; 8]; MAX_W8 + 8],
        h_row: [int16x8_t; MAX_W8],
        bc_row: [int16x8_t; MAX_W8],
        b_row: [uint16x8_t; MAX_W8],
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

    #[derive(Copy, Clone)]
    struct Consts16 {
        zero: int8x16_t,
        sm: int8x16_t,
        gs: int8x16_t,
        ge: int8x16_t,
        bb: int8x16_t,
        bc: int8x16_t,
    }

    #[allow(clippy::too_many_arguments)]
    #[inline(always)]
    unsafe fn step_mid_row_16<const WITH_SPAN: bool>(
        c: &Consts16,
        ch: uint8x16_t,
        b: int8x16_t,
        v_col: uint8x16_t,
        in_win: uint8x16_t,
        v_p: uint8x16_t,
        v_m: uint8x16_t,
        v_f: uint8x16_t,
        prev_h: int8x16_t,
        prev_bc: int8x16_t,
        prev_bg: uint8x16_t,
        h: &mut int8x16_t,
        bc: &mut int8x16_t,
        bg: &mut uint8x16_t,
        ambig: &mut uint8x16_t,
    ) {
        let in_gap = vceqq_s8(*bc, c.zero);
        let gap = vbslq_s8(in_gap, c.ge, c.gs);
        let s2 = vmaxq_s8(vaddq_s8(*h, gap), c.zero);
        let s1 = vaddq_s8(vaddq_s8(prev_h, c.sm), vmaxq_s8(b, prev_bc));
        let eq = vceqq_u8(vorrq_u8(ch, v_m), v_p);
        let take = vandq_u8(vandq_u8(eq, vcgeq_u8(v_col, v_f)), vcgeq_s8(s1, s2));
        let reset = vorrq_u8(
            vceqq_s8(prev_bc, c.zero),
            vandq_u8(vcgeq_s8(b, c.bb), vcgtq_s8(b, prev_bc)),
        );
        let bc_m = vbslq_s8(reset, vmaxq_s8(b, c.bc), prev_bc);
        if WITH_SPAN {
            let take_gt = vandq_u8(take, vcgtq_s8(s1, *h));
            let take_eq = vandq_u8(vandq_u8(take, in_win), vceqq_s8(s1, *h));
            *bg = vbslq_u8(take_gt, prev_bg, *bg);
            *ambig = vorrq_u8(*ambig, take_eq);
        }
        *h = vbslq_s8(take, s1, s2);
        *bc = vandq_s8(vreinterpretq_s8_u8(take), bc_m);
    }

    #[inline]
    unsafe fn dp_neon_16lane_reg<const M: usize, const WITH_SPAN: bool, const FORWARD: bool>(
        batch: &[Win16; 16],
        pat: &[u8],
        cs: bool,
        scheme: ScoreScheme,
        scratch: &mut MatcherScratch,
    ) -> [TermMatch; 16] {
        debug_assert!(M >= 2 && M <= 4 && pat.len() == M);

        let cls_tbl = ascii_class_table(scheme);
        let blut = bonus_lut_u8(scheme);
        let t_cls_lo = load_tbl64(cls_tbl.as_ptr());
        let t_cls_hi = load_tbl64(cls_tbl.as_ptr().add(64));
        let t_bonus = load_tbl64(blut.as_ptr());
        let icls = initial_class(scheme);

        let v64 = vdupq_n_u8(64);
        let c16 = Consts16 {
            zero: vdupq_n_s8(0),
            sm: vdupq_n_s8(SCORE_MATCH as i8),
            gs: vdupq_n_s8(SCORE_GAP_START as i8),
            ge: vdupq_n_s8(SCORE_GAP_EXTENSION as i8),
            bb: vdupq_n_s8(BONUS_BOUNDARY as i8),
            bc: vdupq_n_s8(BONUS_CONSECUTIVE as i8),
        };
        let v_one_u8 = vdupq_n_u8(1);

        let p0 = pat[0];
        let p1 = pat[1];
        let p2 = if M >= 3 { pat[2] } else { 0 };
        let p3 = if M >= 4 { pat[3] } else { 0 };
        let v_p0 = vdupq_n_u8(p0);
        let v_m0 = vdupq_n_u8(row_mask(p0, cs));
        let v_p1 = vdupq_n_u8(p1);
        let v_m1 = vdupq_n_u8(row_mask(p1, cs));
        let v_p2 = vdupq_n_u8(p2);
        let v_m2 = vdupq_n_u8(row_mask(p2, cs));
        let v_p3 = vdupq_n_u8(p3);
        let v_m3 = vdupq_n_u8(row_mask(p3, cs));

        let mut init_c = [0u8; 16];
        let mut f1_arr = [0u8; 16];
        let mut f2_arr = [0u8; 16];
        let mut f3_arr = [0u8; 16];
        let mut last_arr = [0u8; 16];
        let mut max_last = 0usize;
        for k in 0..16 {
            let sidx = batch[k].sidx;
            init_c[k] = if sidx == 0 {
                icls
            } else {
                cls_tbl[batch[k].text[sidx - 1] as usize]
            };
            f1_arr[k] = batch[k].f_col[1];
            if M >= 3 {
                f2_arr[k] = batch[k].f_col[2];
            }
            if M >= 4 {
                f3_arr[k] = batch[k].f_col[3];
            }
            last_arr[k] = batch[k].last_col;
            if batch[k].last_col as usize > max_last {
                max_last = batch[k].last_col as usize;
            }
        }

        let mut prev_cls = vld1q_u8(init_c.as_ptr());
        let v_f1 = vld1q_u8(f1_arr.as_ptr());
        let v_f2 = vld1q_u8(f2_arr.as_ptr());
        let v_f3 = vld1q_u8(f3_arr.as_ptr());
        let v_last = vld1q_u8(last_arr.as_ptr());

        // All DP rows stay resident in NEON registers (no per-column RAM traffic).
        let mut h0 = c16.zero;
        let mut bc0 = c16.zero;
        let mut bg0 = vdupq_n_u8(0);

        let mut h1 = c16.zero;
        let mut bc1 = c16.zero;
        let mut bg1 = vdupq_n_u8(0);

        let mut h2 = c16.zero;
        let mut bc2 = c16.zero;
        let mut bg2 = vdupq_n_u8(0);

        let mut h_last = c16.zero;
        let mut was_m_last = vdupq_n_u8(0);
        let mut max_score = vdupq_n_s8(i8::MIN);
        let mut max_end = vdupq_n_u8(0);
        let mut best_beg = vdupq_n_u8(0);
        let mut ambig = vdupq_n_u8(0);

        let mut col = 0usize;
        let mut v_col = vdupq_n_u8(0);

        while col <= max_last {
            let lo_cols = transpose_8x8([
                load8_safe(batch[0].text, batch[0].sidx + col),
                load8_safe(batch[1].text, batch[1].sidx + col),
                load8_safe(batch[2].text, batch[2].sidx + col),
                load8_safe(batch[3].text, batch[3].sidx + col),
                load8_safe(batch[4].text, batch[4].sidx + col),
                load8_safe(batch[5].text, batch[5].sidx + col),
                load8_safe(batch[6].text, batch[6].sidx + col),
                load8_safe(batch[7].text, batch[7].sidx + col),
            ]);
            let hi_cols = transpose_8x8([
                load8_safe(batch[8].text, batch[8].sidx + col),
                load8_safe(batch[9].text, batch[9].sidx + col),
                load8_safe(batch[10].text, batch[10].sidx + col),
                load8_safe(batch[11].text, batch[11].sidx + col),
                load8_safe(batch[12].text, batch[12].sidx + col),
                load8_safe(batch[13].text, batch[13].sidx + col),
                load8_safe(batch[14].text, batch[14].sidx + col),
                load8_safe(batch[15].text, batch[15].sidx + col),
            ]);

            let step_end = (max_last + 1 - col).min(8);
            for d in 0..step_end {
                let ch = vcombine_u8(lo_cols[d], hi_cols[d]);
                let cl = vorrq_u8(
                    vqtbl4q_u8(t_cls_lo, ch),
                    vqtbl4q_u8(t_cls_hi, vsubq_u8(ch, v64)),
                );
                let b = vreinterpretq_s8_u8(vqtbl4q_u8(
                    t_bonus,
                    vorrq_u8(vshlq_n_u8::<3>(prev_cls), cl),
                ));
                prev_cls = cl;
                let in_win = vcleq_u8(v_col, v_last);

                // Update rows top-down (M - 1 down to 0) so each row reads its predecessor's
                // previous-column value (`col - 1`) before that register is overwritten.
                let (prev_h, prev_bc, prev_bg, v_pl, v_ml, v_fl) = if M == 2 {
                    (h0, bc0, bg0, v_p1, v_m1, v_f1)
                } else if M == 3 {
                    (h1, bc1, bg1, v_p2, v_m2, v_f2)
                } else {
                    (h2, bc2, bg2, v_p3, v_m3, v_f3)
                };

                let gap_l = vbslq_s8(was_m_last, c16.gs, c16.ge);
                let s2_l = vmaxq_s8(vaddq_s8(h_last, gap_l), c16.zero);
                let s1_l = vaddq_s8(vaddq_s8(prev_h, c16.sm), vmaxq_s8(b, prev_bc));
                let eq_l = vceqq_u8(vorrq_u8(ch, v_ml), v_pl);
                let in_l = vandq_u8(vcgeq_u8(v_col, v_fl), in_win);
                let take_l = vandq_u8(vandq_u8(eq_l, in_l), vcgeq_s8(s1_l, s2_l));
                h_last = vbslq_s8(take_l, s1_l, s2_l);
                was_m_last = take_l;
                let cmp_max = if FORWARD {
                    vcgtq_s8(s1_l, max_score)
                } else {
                    vcgeq_s8(s1_l, max_score)
                };
                let upd = vandq_u8(take_l, cmp_max);
                max_score = vbslq_s8(upd, s1_l, max_score);
                if WITH_SPAN {
                    max_end = vbslq_u8(upd, v_col, max_end);
                    best_beg = vbslq_u8(upd, prev_bg, best_beg);
                }

                if M == 4 {
                    step_mid_row_16::<WITH_SPAN>(
                        &c16, ch, b, v_col, in_win, v_p2, v_m2, v_f2, h1, bc1, bg1, &mut h2,
                        &mut bc2, &mut bg2, &mut ambig,
                    );
                }

                if M >= 3 {
                    step_mid_row_16::<WITH_SPAN>(
                        &c16, ch, b, v_col, in_win, v_p1, v_m1, v_f1, h0, bc0, bg0, &mut h1,
                        &mut bc1, &mut bg1, &mut ambig,
                    );
                }

                let in_gap0 = vceqq_s8(bc0, c16.zero);
                let gap0 = vbslq_s8(in_gap0, c16.ge, c16.gs);
                let s2_0 = vmaxq_s8(vaddq_s8(h0, gap0), c16.zero);
                let s1_0 = vaddq_s8(c16.sm, vaddq_s8(b, b));
                let eq0 = vceqq_u8(vorrq_u8(ch, v_m0), v_p0);
                if WITH_SPAN {
                    let take_gt0 = vandq_u8(eq0, vcgtq_s8(s1_0, h0));
                    let take_eq0 = vandq_u8(vandq_u8(eq0, in_win), vceqq_s8(s1_0, h0));
                    bg0 = vbslq_u8(take_gt0, v_col, bg0);
                    ambig = vorrq_u8(ambig, take_eq0);
                }
                h0 = vbslq_s8(eq0, s1_0, s2_0);
                bc0 = vandq_s8(vreinterpretq_s8_u8(eq0), vmaxq_s8(b, c16.bc));

                v_col = vaddq_u8(v_col, v_one_u8);
            }
            col += 8;
        }

        let mut sc = [0i8; 16];
        vst1q_s8(sc.as_mut_ptr(), max_score);

        let mut out = [TermMatch {
            score: 0,
            begin: 0,
            end: 0,
        }; 16];
        if WITH_SPAN {
            let mut bg = [0u8; 16];
            let mut en = [0u8; 16];
            vst1q_u8(bg.as_mut_ptr(), best_beg);
            vst1q_u8(en.as_mut_ptr(), max_end);
            for k in 0..16 {
                out[k] = TermMatch {
                    score: sc[k] as i32,
                    begin: (batch[k].sidx + bg[k] as usize) as u32,
                    end: (batch[k].sidx + en[k] as usize + 1) as u32,
                };
            }
            // Fall back to full matrix Phase 4 backtrace only on lanes where `s1 == prev_h` occurred.
            if vmaxvq_u8(ambig) != 0 {
                let mut amb = [0u8; 16];
                vst1q_u8(amb.as_mut_ptr(), ambig);
                for k in 0..16 {
                    if amb[k] != 0 {
                        out[k] = exact_matrix_term_ascii(
                            batch[k].text,
                            pat,
                            cs,
                            scheme,
                            FORWARD,
                            scratch,
                        );
                    }
                }
            }
        } else {
            for k in 0..16 {
                out[k] = TermMatch {
                    score: sc[k] as i32,
                    begin: 0,
                    end: 0,
                };
            }
        }
        out
    }

    #[inline]
    pub(crate) unsafe fn dispatch_16lane(
        batch: &[Win16; 16],
        pat: &[u8],
        cs: bool,
        scheme: ScoreScheme,
        forward: bool,
        needs_span: bool,
        scratch: &mut MatcherScratch,
    ) -> [TermMatch; 16] {
        match (pat.len(), needs_span, forward) {
            (2, false, _) => dp_neon_16lane_reg::<2, false, false>(batch, pat, cs, scheme, scratch),
            (2, true, false) => {
                dp_neon_16lane_reg::<2, true, false>(batch, pat, cs, scheme, scratch)
            }
            (2, true, true) => dp_neon_16lane_reg::<2, true, true>(batch, pat, cs, scheme, scratch),
            (3, false, _) => dp_neon_16lane_reg::<3, false, false>(batch, pat, cs, scheme, scratch),
            (3, true, false) => {
                dp_neon_16lane_reg::<3, true, false>(batch, pat, cs, scheme, scratch)
            }
            (3, true, true) => dp_neon_16lane_reg::<3, true, true>(batch, pat, cs, scheme, scratch),
            (4, false, _) => dp_neon_16lane_reg::<4, false, false>(batch, pat, cs, scheme, scratch),
            (4, true, false) => {
                dp_neon_16lane_reg::<4, true, false>(batch, pat, cs, scheme, scratch)
            }
            (4, true, true) => dp_neon_16lane_reg::<4, true, true>(batch, pat, cs, scheme, scratch),
            _ => unreachable!("16-lane NEON DP only dispatched for m in 2..=4"),
        }
    }

    #[inline]
    #[allow(clippy::too_many_arguments)]
    unsafe fn dp_neon_8lane<const WITH_SPAN: bool, const FORWARD: bool>(
        batch: &[Win8Meta; 8],
        bin_idx: usize,
        pat: &[u8],
        cs: bool,
        scheme: ScoreScheme,
        ws: &mut NeonBatchWorkspace,
        scratch: &mut MatcherScratch,
    ) -> [TermMatch; 8] {
        let m = pat.len();
        let cls_tbl = ascii_class_table(scheme);
        let blut = bonus_lut_u8(scheme);
        let t_cls_lo = load_tbl64(cls_tbl.as_ptr());
        let t_cls_hi = load_tbl64(cls_tbl.as_ptr().add(64));
        let t_bonus = load_tbl64(blut.as_ptr());
        let icls = initial_class(scheme);
        let v64q = vdupq_n_u8(64);

        let mut max_w = 0usize;
        let mut init_c = [0u8; 8];
        for k in 0..8 {
            if batch[k].w > max_w {
                max_w = batch[k].w;
            }
            let sidx = batch[k].sidx;
            init_c[k] = if sidx == 0 {
                icls
            } else {
                cls_tbl[batch[k].text[sidx - 1] as usize]
            };
        }

        // Pack 8 windows via NEON 8x8 byte transpose and compute bonuses 2 columns at a time.
        let mut prev_cls = vld1_u8(init_c.as_ptr());
        let mut col = 0usize;
        while col < max_w {
            let cols = transpose_8x8([
                load8_safe(batch[0].text, batch[0].sidx + col),
                load8_safe(batch[1].text, batch[1].sidx + col),
                load8_safe(batch[2].text, batch[2].sidx + col),
                load8_safe(batch[3].text, batch[3].sidx + col),
                load8_safe(batch[4].text, batch[4].sidx + col),
                load8_safe(batch[5].text, batch[5].sidx + col),
                load8_safe(batch[6].text, batch[6].sidx + col),
                load8_safe(batch[7].text, batch[7].sidx + col),
            ]);
            for pair in 0..4 {
                let ca = cols[pair * 2];
                let cb = cols[pair * 2 + 1];
                vst1_u8(ws.chars_t[col + pair * 2].as_mut_ptr(), ca);
                vst1_u8(ws.chars_t[col + pair * 2 + 1].as_mut_ptr(), cb);
                let ch16 = vcombine_u8(ca, cb);
                let cl16 = vorrq_u8(
                    vqtbl4q_u8(t_cls_lo, ch16),
                    vqtbl4q_u8(t_cls_hi, vsubq_u8(ch16, v64q)),
                );
                let prev16 = vcombine_u8(prev_cls, vget_low_u8(cl16));
                let b16 = vqtbl4q_u8(t_bonus, vorrq_u8(vshlq_n_u8::<3>(prev16), cl16));
                vst1_s8(
                    ws.bonus_t[col + pair * 2].as_mut_ptr(),
                    vreinterpret_s8_u8(vget_low_u8(b16)),
                );
                vst1_s8(
                    ws.bonus_t[col + pair * 2 + 1].as_mut_ptr(),
                    vreinterpret_s8_u8(vget_high_u8(b16)),
                );
                prev_cls = vget_high_u8(cl16);
            }
            col += 8;
        }

        let bin_base = bin_idx * 8 * m;
        let f_bin = &ws.f_bins[bin_base..bin_base + 8 * m];
        let l_bin = &ws.l_bins[bin_base..bin_base + 8 * m];

        let v_zero = vdupq_n_s16(0);
        let v_sm = vdupq_n_s16(SCORE_MATCH);
        let v_gs = vdupq_n_s16(SCORE_GAP_START);
        let v_ge = vdupq_n_s16(SCORE_GAP_EXTENSION);
        let v_bb = vdupq_n_s16(BONUS_BOUNDARY);
        let v_bc = vdupq_n_s16(BONUS_CONSECUTIVE);
        let v_one = vdupq_n_u16(1);

        let mut r0e = 0usize;
        let mut l0_arr = [0u16; 8];
        for k in 0..8 {
            let e = l_bin[k * m + 1] as usize - 1;
            if e > r0e {
                r0e = e;
            }
            l0_arr[k] = l_bin[k * m];
        }
        let v_l0 = vld1q_u16(l0_arr.as_ptr());
        let p0 = pat[0];
        let v_p0 = vdupq_n_u16(p0 as u16);
        let v_m0 = vdupq_n_u16(row_mask(p0, cs) as u16);

        let b0 = vmovl_s8(vld1_s8(ws.bonus_t[0].as_ptr()));
        let mut lh = vaddq_s16(v_sm, vaddq_s16(b0, b0));
        let mut lbc = vmaxq_s16(b0, v_bc);
        ws.h_row[0] = lh;
        ws.bc_row[0] = lbc;
        let mut lbg = vdupq_n_u16(0);
        let mut ambig = vdupq_n_u16(0);
        if WITH_SPAN {
            ws.b_row[0] = lbg;
        }

        let mut vc = v_one;
        for c in 1..=r0e {
            let ch = vmovl_u8(vld1_u8(ws.chars_t[c].as_ptr()));
            let eq = vceqq_u16(vorrq_u16(ch, v_m0), v_p0);
            let im = vandq_u16(eq, vcleq_u16(vc, v_l0));
            let b = vmovl_s8(vld1_s8(ws.bonus_t[c].as_ptr()));
            let sm = vaddq_s16(v_sm, vaddq_s16(b, b));
            let sg = vmaxq_s16(
                vaddq_s16(lh, vbslq_s16(vceqq_s16(lbc, v_zero), v_ge, v_gs)),
                v_zero,
            );
            if WITH_SPAN {
                let take_gt = vandq_u16(im, vcgtq_s16(sm, lh));
                let take_eq = vandq_u16(im, vceqq_s16(sm, lh));
                lbg = vbslq_u16(take_gt, vc, lbg);
                ambig = vorrq_u16(ambig, take_eq);
                ws.b_row[c] = lbg;
            }
            lh = vbslq_s16(im, sm, sg);
            lbc = vandq_s16(vreinterpretq_s16_u16(im), vmaxq_s16(b, v_bc));
            ws.h_row[c] = lh;
            ws.bc_row[c] = lbc;
            vc = vaddq_u16(vc, v_one);
        }

        for i in 1..m - 1 {
            let pi = pat[i];
            let v_pi = vdupq_n_u16(pi as u16);
            let v_mi = vdupq_n_u16(row_mask(pi, cs) as u16);

            let mut f_arr = [0u16; 8];
            let mut l_arr = [0u16; 8];
            let mut min_f = usize::MAX;
            let mut max_l = 0usize;
            let mut max_end = 0usize;
            for k in 0..8 {
                let base = k * m;
                let fk = f_bin[base + i] as usize;
                let lk = l_bin[base + i] as usize;
                let ek = l_bin[base + i + 1] as usize - 1;
                f_arr[k] = fk as u16;
                l_arr[k] = lk as u16;
                if fk < min_f {
                    min_f = fk;
                }
                if lk > max_l {
                    max_l = lk;
                }
                if ek > max_end {
                    max_end = ek;
                }
            }
            let vf = vld1q_u16(f_arr.as_ptr());
            let vl = vld1q_u16(l_arr.as_ptr());

            let mut pdh = ws.h_row[min_f - 1];
            let mut pdbc = ws.bc_row[min_f - 1];
            let mut pdb = if WITH_SPAN {
                ws.b_row[min_f - 1]
            } else {
                vdupq_n_u16(0)
            };
            let mut lh = v_zero;
            let mut lbc = v_zero;
            let mut lbg = pdb;
            let mut vc = vdupq_n_u16(min_f as u16);

            for c in min_f..=max_l {
                let sh = ws.h_row[c];
                let sbc = ws.bc_row[c];
                let sb = if WITH_SPAN { ws.b_row[c] } else { pdb };

                let s2 = vmaxq_s16(
                    vaddq_s16(lh, vbslq_s16(vceqq_s16(lbc, v_zero), v_ge, v_gs)),
                    v_zero,
                );
                let b = vmovl_s8(vld1_s8(ws.bonus_t[c].as_ptr()));
                let s1 = vaddq_s16(vaddq_s16(pdh, v_sm), vmaxq_s16(b, pdbc));

                let ch = vmovl_u8(vld1_u8(ws.chars_t[c].as_ptr()));
                let eq = vceqq_u16(vorrq_u16(ch, v_mi), v_pi);
                let in_band = vandq_u16(vcgeq_u16(vc, vf), vcleq_u16(vc, vl));
                let tm = vandq_u16(vandq_u16(eq, in_band), vcgeq_s16(s1, s2));

                let rst = vorrq_u16(
                    vceqq_s16(pdbc, v_zero),
                    vandq_u16(vcgeq_s16(b, v_bb), vcgtq_s16(b, pdbc)),
                );
                let bc_m = vbslq_s16(rst, vmaxq_s16(b, v_bc), pdbc);

                if WITH_SPAN {
                    let take_gt = vandq_u16(tm, vcgtq_s16(s1, lh));
                    let take_eq = vandq_u16(tm, vceqq_s16(s1, lh));
                    lbg = vbslq_u16(take_gt, pdb, lbg);
                    ambig = vorrq_u16(ambig, take_eq);
                    ws.b_row[c] = lbg;
                }
                lh = vbslq_s16(tm, s1, s2);
                lbc = vandq_s16(vreinterpretq_s16_u16(tm), bc_m);
                ws.h_row[c] = lh;
                ws.bc_row[c] = lbc;

                pdh = sh;
                pdbc = sbc;
                if WITH_SPAN {
                    pdb = sb;
                }
                vc = vaddq_u16(vc, v_one);
            }

            for c in (max_l + 1)..=max_end {
                lh = vmaxq_s16(
                    vaddq_s16(lh, vbslq_s16(vceqq_s16(lbc, v_zero), v_ge, v_gs)),
                    v_zero,
                );
                lbc = v_zero;
                ws.h_row[c] = lh;
                ws.bc_row[c] = v_zero;
                if WITH_SPAN {
                    ws.b_row[c] = lbg;
                }
            }
        }

        // Final row `m - 1`: zero writes to `h_row` / `bc_row` / `b_row`.
        let pl = pat[m - 1];
        let v_pl = vdupq_n_u16(pl as u16);
        let v_ml = vdupq_n_u16(row_mask(pl, cs) as u16);
        let mut f_arr = [0u16; 8];
        let mut l_arr = [0u16; 8];
        let mut min_f = usize::MAX;
        let mut max_l = 0usize;
        for k in 0..8 {
            let base = k * m;
            let fk = f_bin[base + m - 1] as usize;
            let lk = l_bin[base + m - 1] as usize;
            f_arr[k] = fk as u16;
            l_arr[k] = lk as u16;
            if fk < min_f {
                min_f = fk;
            }
            if lk > max_l {
                max_l = lk;
            }
        }
        let vf = vld1q_u16(f_arr.as_ptr());
        let vl = vld1q_u16(l_arr.as_ptr());

        let mut lh = v_zero;
        let mut lwm = vdupq_n_u16(0);
        let mut ms = vdupq_n_s16(i16::MIN);
        let mut max_end = vdupq_n_u16(0);
        let mut best_beg = vdupq_n_u16(0);
        let mut vc = vdupq_n_u16(min_f as u16);

        for c in min_f..=max_l {
            let s2 = vmaxq_s16(vaddq_s16(lh, vbslq_s16(lwm, v_gs, v_ge)), v_zero);
            let b = vmovl_s8(vld1_s8(ws.bonus_t[c].as_ptr()));
            let s1 = vaddq_s16(
                vaddq_s16(ws.h_row[c - 1], v_sm),
                vmaxq_s16(b, ws.bc_row[c - 1]),
            );
            let ch = vmovl_u8(vld1_u8(ws.chars_t[c].as_ptr()));
            let eq = vceqq_u16(vorrq_u16(ch, v_ml), v_pl);
            let in_band = vandq_u16(vcgeq_u16(vc, vf), vcleq_u16(vc, vl));
            let tm = vandq_u16(vandq_u16(eq, in_band), vcgeq_s16(s1, s2));

            lh = vbslq_s16(tm, s1, s2);
            lwm = tm;
            let cmp_max = if FORWARD {
                vcgtq_s16(s1, ms)
            } else {
                vcgeq_s16(s1, ms)
            };
            let upd = vandq_u16(tm, cmp_max);
            ms = vbslq_s16(upd, s1, ms);
            if WITH_SPAN {
                max_end = vbslq_u16(upd, vc, max_end);
                best_beg = vbslq_u16(upd, ws.b_row[c - 1], best_beg);
            }
            vc = vaddq_u16(vc, v_one);
        }

        let mut sc = [0i16; 8];
        vst1q_s16(sc.as_mut_ptr(), ms);

        let mut out = [TermMatch {
            score: 0,
            begin: 0,
            end: 0,
        }; 8];
        if WITH_SPAN {
            let mut bg = [0u16; 8];
            let mut en = [0u16; 8];
            vst1q_u16(bg.as_mut_ptr(), best_beg);
            vst1q_u16(en.as_mut_ptr(), max_end);
            for k in 0..8 {
                out[k] = TermMatch {
                    score: sc[k] as i32,
                    begin: (batch[k].sidx + bg[k] as usize) as u32,
                    end: (batch[k].sidx + en[k] as usize + 1) as u32,
                };
            }
            if vmaxvq_u16(ambig) != 0 {
                let mut amb = [0u16; 8];
                vst1q_u16(amb.as_mut_ptr(), ambig);
                for k in 0..8 {
                    if amb[k] != 0 {
                        out[k] = exact_matrix_term_ascii(
                            batch[k].text,
                            pat,
                            cs,
                            scheme,
                            FORWARD,
                            scratch,
                        );
                    }
                }
            }
        } else {
            for k in 0..8 {
                out[k] = TermMatch {
                    score: sc[k] as i32,
                    begin: 0,
                    end: 0,
                };
            }
        }
        out
    }

    #[inline]
    #[allow(clippy::too_many_arguments)]
    pub(crate) unsafe fn dispatch_8lane(
        batch: &[Win8Meta; 8],
        bin_idx: usize,
        pat: &[u8],
        cs: bool,
        scheme: ScoreScheme,
        forward: bool,
        needs_span: bool,
        ws: &mut NeonBatchWorkspace,
        scratch: &mut MatcherScratch,
    ) -> [TermMatch; 8] {
        match (needs_span, forward) {
            (false, _) => dp_neon_8lane::<false, false>(batch, bin_idx, pat, cs, scheme, ws, scratch),
            (true, false) => {
                dp_neon_8lane::<true, false>(batch, bin_idx, pat, cs, scheme, ws, scratch)
            }
            (true, true) => {
                dp_neon_8lane::<true, true>(batch, bin_idx, pat, cs, scheme, ws, scratch)
            }
        }
    }
}

#[cfg(all(target_arch = "aarch64", target_endian = "little"))]
pub(super) use kernels::{
    dispatch_16lane, dispatch_8lane, with_neon_ws, BatchSurvivor, NeonBatchWorkspace, Win16,
    Win8Meta, MAX_W8,
};

#[cfg(test)]
#[path = "neon_dp_tests.rs"]
mod tests;
