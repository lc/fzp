//! 8-lane `int16x8_t` banded vertical Smith-Waterman NEON kernel (`m in 2..=512`, `w <= 512`).

use core::arch::aarch64::*;

use crate::domain::{ScoreScheme, TermMatch};
use crate::matcher::dp_ascii::exact_matrix_term_ascii;
use crate::matcher::scoring::{
    ascii_class_table, bonus_lut_u8, initial_class, BONUS_BOUNDARY, BONUS_CONSECUTIVE,
    SCORE_GAP_EXTENSION, SCORE_GAP_START, SCORE_MATCH,
};
use crate::ports::MatcherScratch;

use super::shared::{
    load8_safe, load_tbl64, row_mask, transpose_8x8, NeonBatchWorkspace, Win8Meta, MAX_W8,
};

#[inline]
#[allow(clippy::too_many_arguments)]
fn dp_neon_8lane<const WITH_SPAN: bool, const FORWARD: bool>(
    batch: &[Win8Meta; 8],
    bin_idx: usize,
    pat: &[u8],
    cs: bool,
    scheme: ScoreScheme,
    ws: &mut NeonBatchWorkspace,
    scratch: &mut MatcherScratch,
) -> [TermMatch; 8] {
    let m = pat.len();
    assert!((2..=MAX_W8).contains(&m));

    let cls_tbl = ascii_class_table(scheme);
    let blut = bonus_lut_u8(scheme);
    let icls = initial_class(scheme);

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
    assert!(max_w <= MAX_W8);

    let bin_base = bin_idx * 8 * m;
    assert!(bin_base + 8 * m <= ws.f_bins.len() && bin_base + 8 * m <= ws.l_bins.len());

    let mut sc = [0i16; 8];
    let mut bg = [0u16; 8];
    let mut en = [0u16; 8];
    let mut amb = [0u16; 8];
    let mut has_ambig = false;

    // SAFETY: `cls_tbl` (128B) and `blut` (64B) cover all `vqtbl4q` indices, `max_w <= MAX_W8`
    // bounds `chars_t`/`bonus_t` writes, and `load8_safe` + Rust slices bounds-check all reads.
    unsafe {
        let t_cls_lo = load_tbl64(cls_tbl.as_ptr());
        let t_cls_hi = load_tbl64(cls_tbl.as_ptr().add(64));
        let t_bonus = load_tbl64(blut.as_ptr());
        let v64q = vdupq_n_u8(64);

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

        vst1q_s16(sc.as_mut_ptr(), ms);
        if WITH_SPAN {
            vst1q_u16(bg.as_mut_ptr(), best_beg);
            vst1q_u16(en.as_mut_ptr(), max_end);
            if vmaxvq_u16(ambig) != 0 {
                vst1q_u16(amb.as_mut_ptr(), ambig);
                has_ambig = true;
            }
        }
    }

    let mut out = [TermMatch {
        score: 0,
        begin: 0,
        end: 0,
    }; 8];
    if WITH_SPAN {
        for k in 0..8 {
            out[k] = TermMatch {
                score: sc[k] as i32,
                begin: (batch[k].sidx + bg[k] as usize) as u32,
                end: (batch[k].sidx + en[k] as usize + 1) as u32,
            };
        }
        if has_ambig {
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
pub(crate) fn dispatch_8lane(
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
        (true, false) => dp_neon_8lane::<true, false>(batch, bin_idx, pat, cs, scheme, ws, scratch),
        (true, true) => dp_neon_8lane::<true, true>(batch, bin_idx, pat, cs, scheme, ws, scratch),
    }
}
