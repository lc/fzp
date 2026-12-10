//! 16-lane `int8x16_t` register-resident column-major Smith-Waterman NEON kernel (`m in 2..=4`).

use core::arch::aarch64::*;

use crate::domain::{ScoreScheme, TermMatch};
use crate::matcher::dp_ascii::exact_matrix_term_ascii;
use crate::matcher::scoring::{
    ascii_class_table, bonus_lut_u8, initial_class, BONUS_BOUNDARY, BONUS_CONSECUTIVE,
    SCORE_GAP_EXTENSION, SCORE_GAP_START, SCORE_MATCH,
};
use crate::ports::MatcherScratch;

use super::shared::{load8_safe, load_tbl64, row_mask, transpose_8x8, Win16};

#[derive(Copy, Clone)]
struct Consts16 {
    zero: int8x16_t,
    sm: int8x16_t,
    gs: int8x16_t,
    ge: int8x16_t,
    bb: int8x16_t,
    bc: int8x16_t,
}

/// Advances one interior DP row (`i in 1..m-1`) across 16 parallel lanes in registers.
///
/// # Safety
/// Pure NEON register intrinsics; caller must run on AArch64.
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
fn dp_neon_16lane_reg<const M: usize, const WITH_SPAN: bool, const FORWARD: bool>(
    batch: &[Win16; 16],
    pat: &[u8],
    cs: bool,
    scheme: ScoreScheme,
    scratch: &mut MatcherScratch,
) -> [TermMatch; 16] {
    assert!((2..=4).contains(&M) && pat.len() == M);

    let cls_tbl = ascii_class_table(scheme);
    let blut = bonus_lut_u8(scheme);
    let icls = initial_class(scheme);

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

    let p0 = pat[0];
    let p1 = pat[1];
    let p2 = if M >= 3 { pat[2] } else { 0 };
    let p3 = if M >= 4 { pat[3] } else { 0 };

    let mut sc = [0i8; 16];
    let mut bg = [0u8; 16];
    let mut en = [0u8; 16];
    let mut amb = [0u8; 16];
    let mut has_ambig = false;

    // SAFETY: `cls_tbl` is 128 bytes (`load_tbl64` at offsets 0 and 64), `blut` is 64 bytes,
    // all lane metadata/output arrays are 16 bytes, `load8_safe` bounds-checks every text load,
    // and all remaining operations are pure register NEON intrinsics on little-endian AArch64.
    unsafe {
        let t_cls_lo = load_tbl64(cls_tbl.as_ptr());
        let t_cls_hi = load_tbl64(cls_tbl.as_ptr().add(64));
        let t_bonus = load_tbl64(blut.as_ptr());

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

        let v_p0 = vdupq_n_u8(p0);
        let v_m0 = vdupq_n_u8(row_mask(p0, cs));
        let v_p1 = vdupq_n_u8(p1);
        let v_m1 = vdupq_n_u8(row_mask(p1, cs));
        let v_p2 = vdupq_n_u8(p2);
        let v_m2 = vdupq_n_u8(row_mask(p2, cs));
        let v_p3 = vdupq_n_u8(p3);
        let v_m3 = vdupq_n_u8(row_mask(p3, cs));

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

        vst1q_s8(sc.as_mut_ptr(), max_score);
        if WITH_SPAN {
            vst1q_u8(bg.as_mut_ptr(), best_beg);
            vst1q_u8(en.as_mut_ptr(), max_end);
            if vmaxvq_u8(ambig) != 0 {
                vst1q_u8(amb.as_mut_ptr(), ambig);
                has_ambig = true;
            }
        }
    }

    let mut out = [TermMatch {
        score: 0,
        begin: 0,
        end: 0,
    }; 16];
    if WITH_SPAN {
        for k in 0..16 {
            out[k] = TermMatch {
                score: sc[k] as i32,
                begin: (batch[k].sidx + bg[k] as usize) as u32,
                end: (batch[k].sidx + en[k] as usize + 1) as u32,
            };
        }
        // Fall back to full matrix backtrace only on lanes where `s1 == left_h` occurred.
        if has_ambig {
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
pub(crate) fn dispatch_16lane(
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
        (2, true, false) => dp_neon_16lane_reg::<2, true, false>(batch, pat, cs, scheme, scratch),
        (2, true, true) => dp_neon_16lane_reg::<2, true, true>(batch, pat, cs, scheme, scratch),
        (3, false, _) => dp_neon_16lane_reg::<3, false, false>(batch, pat, cs, scheme, scratch),
        (3, true, false) => dp_neon_16lane_reg::<3, true, false>(batch, pat, cs, scheme, scratch),
        (3, true, true) => dp_neon_16lane_reg::<3, true, true>(batch, pat, cs, scheme, scratch),
        (4, false, _) => dp_neon_16lane_reg::<4, false, false>(batch, pat, cs, scheme, scratch),
        (4, true, false) => dp_neon_16lane_reg::<4, true, false>(batch, pat, cs, scheme, scratch),
        (4, true, true) => dp_neon_16lane_reg::<4, true, true>(batch, pat, cs, scheme, scratch),
        _ => unreachable!("16-lane NEON DP only dispatched for m in 2..=4"),
    }
}
