//! Width-binned 16-lane and 8-lane NEON vertical batch drivers.

use crate::domain::{ScoreScheme, Term, TermMatch};
use crate::matcher::dp_ascii::find_forward_ascii;
use crate::matcher::neon_dp::{
    dispatch_16lane, dispatch_8lane, NeonBatchWorkspace, Win16, Win8Meta, MAX_W8,
};
use crate::matcher::scoring::score_contiguous_ascii;
use crate::matcher::simd;
use crate::matcher::smith_waterman::match_term_ascii_inner;
use crate::ports::MatcherScratch;

#[derive(Copy, Clone)]
pub(super) struct TermBatchCtx<'t> {
    pub(super) term: &'t Term,
    pub(super) pat: &'t [u8],
    pub(super) cs: bool,
    pub(super) scheme: ScoreScheme,
    pub(super) forward: bool,
    pub(super) needs_span: bool,
}

impl<'t> TermBatchCtx<'t> {
    #[inline(always)]
    pub(super) fn new(term: &'t Term, scheme: ScoreScheme, forward: bool, needs_span: bool) -> Self {
        let cs = term.case_sensitive;
        let pat = if cs {
            &term.raw_pattern
        } else {
            &term.lower_pattern
        };
        Self {
            term,
            pat,
            cs,
            scheme,
            forward,
            needs_span,
        }
    }
}

#[inline(always)]
pub(super) fn apply_match<const ACCUMULATE: bool>(
    dst: &mut TermMatch,
    tm: TermMatch,
    needs_span: bool,
) {
    if ACCUMULATE {
        dst.score = dst.score.saturating_add(tm.score);
        if needs_span {
            if tm.begin < dst.begin {
                dst.begin = tm.begin;
            }
            if tm.end > dst.end {
                dst.end = tm.end;
            }
        }
    } else {
        *dst = tm;
    }
}

trait BinLane<'a>: Copy {
    fn slot(&self) -> usize;
    fn text(&self) -> &'a [u8];
}

impl<'a> BinLane<'a> for Win16<'a> {
    #[inline(always)]
    fn slot(&self) -> usize {
        self.slot
    }

    #[inline(always)]
    fn text(&self) -> &'a [u8] {
        self.text
    }
}

impl<'a> BinLane<'a> for Win8Meta<'a> {
    #[inline(always)]
    fn slot(&self) -> usize {
        self.slot
    }

    #[inline(always)]
    fn text(&self) -> &'a [u8] {
        self.text
    }
}

#[inline(always)]
fn flush_scalar_tail<'a, L: BinLane<'a>, const ACCUMULATE: bool>(
    lanes: &[L],
    ctx: &TermBatchCtx<'_>,
    scratch: &mut MatcherScratch,
    out: &mut [(usize, TermMatch)],
) {
    for lane in lanes {
        if let Some(tm) = match_term_ascii_inner(
            ctx.term,
            lane.text(),
            ctx.scheme,
            ctx.forward,
            ctx.needs_span,
            scratch,
            None,
        ) {
            apply_match::<ACCUMULATE>(&mut out[lane.slot()].1, tm, ctx.needs_span);
        }
    }
}

/// Forward pass for `m in 2..=4`: returns `(sidx, f_abs, eidx)` if `pat` is a subsequence of `text`.
#[inline(always)]
fn fwd_pass_m4(text: &[u8], pat: &[u8], cs: bool) -> Option<(usize, [usize; 4], usize)> {
    let m = pat.len();
    let n = text.len();
    if m > n {
        return None;
    }
    let sidx = if cs {
        simd::find_byte(text, pat[0])
    } else {
        simd::find_byte_ci(text, pat[0])
    }?;
    let mut f_abs = [0usize; 4];
    f_abs[0] = sidx;
    let mut pos = sidx + 1;
    for i in 1..m {
        if pos >= n {
            return None;
        }
        let off = if cs {
            simd::find_byte(&text[pos..], pat[i])
        } else {
            simd::find_byte_ci(&text[pos..], pat[i])
        }?;
        pos += off;
        f_abs[i] = pos;
        pos += 1;
    }
    let fl = f_abs[m - 1];
    let eidx = fl
        + if cs {
            simd::rfind_byte(&text[fl..], pat[m - 1])
        } else {
            simd::rfind_byte_ci(&text[fl..], pat[m - 1])
        }
        .unwrap_or(0);
    Some((sidx, f_abs, eidx))
}

/// Forward and backward `[F[i]..=L[i]]` window builder for `m in 2..=MAX_W8`.
///
/// Returns:
/// - `None` if `text` does not contain `pat` as a subsequence.
/// - `Some(Ok((sidx, w)))` when `m < w <= MAX_W8` and `f_dst`/`l_dst` are populated.
/// - `Some(Err((sidx, eidx)))` when `w == m` (unique contiguous) or `w > MAX_W8` (scalar fallback).
#[inline]
fn prep_window_8(
    text: &[u8],
    pat: &[u8],
    cs: bool,
    f_scratch: &mut Vec<usize>,
    f_dst: &mut [u16],
    l_dst: &mut [u16],
) -> Option<Result<(usize, usize), (usize, usize)>> {
    let m = pat.len();
    if m > text.len() {
        return None;
    }
    let (sidx, eidx) = find_forward_ascii(text, pat, cs, f_scratch)?;

    let w = eidx - sidx + 1;
    if w == m || w > MAX_W8 {
        return Some(Err((sidx, eidx)));
    }

    l_dst[m - 1] = (eidx - sidx) as u16;
    let mut rpos = eidx;
    for i in (0..m - 1).rev() {
        let fi = f_scratch[i];
        let off = if cs {
            simd::rfind_byte(&text[fi..rpos], pat[i])
        } else {
            simd::rfind_byte_ci(&text[fi..rpos], pat[i])
        }
        .unwrap_or(0);
        rpos = fi + off;
        l_dst[i] = (rpos - sidx) as u16;
    }
    for i in 0..m {
        f_dst[i] = (f_scratch[i] - sidx) as u16;
    }
    Some(Ok((sidx, w)))
}

/// Lane driver unifying 16-lane (`m <= 4`) and 8-lane (`m <= 512`) batch loops.
pub(super) trait LaneDriver<'a> {
    fn feed_single(
        &mut self,
        idx: usize,
        text: &'a [u8],
        ctx: &TermBatchCtx<'_>,
        scratch: &mut MatcherScratch,
        out: &mut Vec<(usize, TermMatch)>,
    );

    fn feed_survivor(
        &mut self,
        slot: usize,
        text: &'a [u8],
        ctx: &TermBatchCtx<'_>,
        scratch: &mut MatcherScratch,
        out: &mut [(usize, TermMatch)],
    );

    fn flush<const ACCUMULATE: bool>(
        &mut self,
        ctx: &TermBatchCtx<'_>,
        scratch: &mut MatcherScratch,
        out: &mut [(usize, TermMatch)],
    );
}

pub(super) struct Bin16Driver<'a> {
    bins: [[Win16<'a>; 16]; 2],
    cnts: [usize; 2],
}

impl<'a> Bin16Driver<'a> {
    #[inline(always)]
    pub(super) fn new() -> Self {
        Self {
            bins: [[Win16::EMPTY; 16]; 2],
            cnts: [0; 2],
        }
    }

    #[allow(clippy::too_many_arguments)]
    #[inline(always)]
    fn enqueue<const ACCUMULATE: bool>(
        &mut self,
        ctx: &TermBatchCtx<'_>,
        slot: usize,
        text: &'a [u8],
        sidx: usize,
        f_abs: [usize; 4],
        span: usize,
        scratch: &mut MatcherScratch,
        out: &mut [(usize, TermMatch)],
    ) {
        let b_idx = usize::from(span >= 64);
        let mut f_col = [0u8; 4];
        for i in 1..ctx.pat.len() {
            f_col[i] = (f_abs[i] - sidx) as u8;
        }
        self.bins[b_idx][self.cnts[b_idx]] = Win16 {
            slot,
            text,
            sidx,
            f_col,
            last_col: span as u8,
        };
        self.cnts[b_idx] += 1;
        if self.cnts[b_idx] == 16 {
            let res = dispatch_16lane(
                &self.bins[b_idx],
                ctx.pat,
                ctx.cs,
                ctx.scheme,
                ctx.forward,
                ctx.needs_span,
                scratch,
            );
            for k in 0..16 {
                apply_match::<ACCUMULATE>(
                    &mut out[self.bins[b_idx][k].slot].1,
                    res[k],
                    ctx.needs_span,
                );
            }
            self.cnts[b_idx] = 0;
        }
    }
}

impl<'a> LaneDriver<'a> for Bin16Driver<'a> {
    #[inline(always)]
    fn feed_single(
        &mut self,
        idx: usize,
        text: &'a [u8],
        ctx: &TermBatchCtx<'_>,
        scratch: &mut MatcherScratch,
        out: &mut Vec<(usize, TermMatch)>,
    ) {
        let m = ctx.pat.len();
        let Some((sidx, f_abs, eidx)) = fwd_pass_m4(text, ctx.pat, ctx.cs) else {
            return;
        };
        let span = eidx - sidx;
        if span == m - 1 {
            let score = score_contiguous_ascii(text, sidx, m, ctx.scheme);
            out.push((
                idx,
                TermMatch {
                    score,
                    begin: sidx as u32,
                    end: (eidx + 1) as u32,
                },
            ));
        } else if span < 255 {
            let slot = out.len();
            out.push((idx, TermMatch { score: 0, begin: 0, end: 0 }));
            self.enqueue::<false>(ctx, slot, text, sidx, f_abs, span, scratch, out);
        } else if let Some(tm) = match_term_ascii_inner(
            ctx.term,
            text,
            ctx.scheme,
            ctx.forward,
            ctx.needs_span,
            scratch,
            None,
        ) {
            out.push((idx, tm));
        }
    }

    #[inline(always)]
    fn feed_survivor(
        &mut self,
        slot: usize,
        text: &'a [u8],
        ctx: &TermBatchCtx<'_>,
        scratch: &mut MatcherScratch,
        out: &mut [(usize, TermMatch)],
    ) {
        let m = ctx.pat.len();
        let Some((sidx, f_abs, eidx)) = fwd_pass_m4(text, ctx.pat, ctx.cs) else {
            return;
        };
        let span = eidx - sidx;
        if span == m - 1 {
            let score = score_contiguous_ascii(text, sidx, m, ctx.scheme);
            apply_match::<true>(
                &mut out[slot].1,
                TermMatch {
                    score,
                    begin: sidx as u32,
                    end: (eidx + 1) as u32,
                },
                ctx.needs_span,
            );
        } else if span < 255 {
            self.enqueue::<true>(ctx, slot, text, sidx, f_abs, span, scratch, out);
        } else if let Some(tm) = match_term_ascii_inner(
            ctx.term,
            text,
            ctx.scheme,
            ctx.forward,
            ctx.needs_span,
            scratch,
            None,
        ) {
            apply_match::<true>(&mut out[slot].1, tm, ctx.needs_span);
        }
    }

    #[inline]
    fn flush<const ACCUMULATE: bool>(
        &mut self,
        ctx: &TermBatchCtx<'_>,
        scratch: &mut MatcherScratch,
        out: &mut [(usize, TermMatch)],
    ) {
        for b_idx in 0..2 {
            let cnt = self.cnts[b_idx];
            if cnt == 0 {
                continue;
            }
            let bin = &mut self.bins[b_idx];
            if cnt < 4 {
                flush_scalar_tail::<_, ACCUMULATE>(&bin[..cnt], ctx, scratch, out);
                continue;
            }
            // Pad remaining lanes with lane 0 (same width bin, so `max_last` does not grow).
            let pad = bin[0];
            for lane in &mut bin[cnt..16] {
                *lane = pad;
            }
            let res = dispatch_16lane(
                bin,
                ctx.pat,
                ctx.cs,
                ctx.scheme,
                ctx.forward,
                ctx.needs_span,
                scratch,
            );
            for k in 0..cnt {
                apply_match::<ACCUMULATE>(&mut out[bin[k].slot].1, res[k], ctx.needs_span);
            }
        }
    }
}

pub(super) struct Bin8Driver<'a, 'w> {
    bins: [[Win8Meta<'a>; 8]; 3],
    cnts: [usize; 3],
    ws: &'w mut NeonBatchWorkspace,
}

impl<'a, 'w> Bin8Driver<'a, 'w> {
    #[inline(always)]
    pub(super) fn new(ws: &'w mut NeonBatchWorkspace, m: usize) -> Self {
        ws.ensure_bin_stride(3, m);
        Self {
            bins: [[Win8Meta::EMPTY; 8]; 3],
            cnts: [0; 3],
            ws,
        }
    }

    #[allow(clippy::too_many_arguments)]
    #[inline(always)]
    fn enqueue<const ACCUMULATE: bool>(
        &mut self,
        ctx: &TermBatchCtx<'_>,
        slot: usize,
        text: &'a [u8],
        sidx: usize,
        w: usize,
        scratch: &mut MatcherScratch,
        out: &mut [(usize, TermMatch)],
    ) {
        let m = ctx.pat.len();
        let b_idx = if w <= 64 {
            0
        } else if w <= 256 {
            1
        } else {
            2
        };
        let lane = self.cnts[b_idx];
        self.bins[b_idx][lane] = Win8Meta {
            slot,
            text,
            sidx,
            w,
        };
        let dst_off = (b_idx * 8 + lane) * m;
        self.ws.f_bins[dst_off..dst_off + m].copy_from_slice(&self.ws.f_tmp[..m]);
        self.ws.l_bins[dst_off..dst_off + m].copy_from_slice(&self.ws.l_tmp[..m]);
        self.cnts[b_idx] += 1;
        if self.cnts[b_idx] == 8 {
            let res = dispatch_8lane(
                &self.bins[b_idx],
                b_idx,
                ctx.pat,
                ctx.cs,
                ctx.scheme,
                ctx.forward,
                ctx.needs_span,
                self.ws,
                scratch,
            );
            for k in 0..8 {
                apply_match::<ACCUMULATE>(
                    &mut out[self.bins[b_idx][k].slot].1,
                    res[k],
                    ctx.needs_span,
                );
            }
            self.cnts[b_idx] = 0;
        }
    }
}

impl<'a> LaneDriver<'a> for Bin8Driver<'a, '_> {
    #[inline(always)]
    fn feed_single(
        &mut self,
        idx: usize,
        text: &'a [u8],
        ctx: &TermBatchCtx<'_>,
        scratch: &mut MatcherScratch,
        out: &mut Vec<(usize, TermMatch)>,
    ) {
        let m = ctx.pat.len();
        let Some(prep) = prep_window_8(
            text,
            ctx.pat,
            ctx.cs,
            &mut scratch.f_idx,
            &mut self.ws.f_tmp[..m],
            &mut self.ws.l_tmp[..m],
        ) else {
            return;
        };
        match prep {
            Ok((sidx, w)) => {
                let slot = out.len();
                out.push((idx, TermMatch { score: 0, begin: 0, end: 0 }));
                self.enqueue::<false>(ctx, slot, text, sidx, w, scratch, out);
            }
            Err((sidx, eidx)) => {
                let w = eidx - sidx + 1;
                if w == m {
                    let score = score_contiguous_ascii(text, sidx, m, ctx.scheme);
                    out.push((
                        idx,
                        TermMatch {
                            score,
                            begin: sidx as u32,
                            end: (eidx + 1) as u32,
                        },
                    ));
                } else if let Some(tm) = match_term_ascii_inner(
                    ctx.term,
                    text,
                    ctx.scheme,
                    ctx.forward,
                    ctx.needs_span,
                    scratch,
                    None,
                ) {
                    out.push((idx, tm));
                }
            }
        }
    }

    #[inline(always)]
    fn feed_survivor(
        &mut self,
        slot: usize,
        text: &'a [u8],
        ctx: &TermBatchCtx<'_>,
        scratch: &mut MatcherScratch,
        out: &mut [(usize, TermMatch)],
    ) {
        let m = ctx.pat.len();
        let Some(prep) = prep_window_8(
            text,
            ctx.pat,
            ctx.cs,
            &mut scratch.f_idx,
            &mut self.ws.f_tmp[..m],
            &mut self.ws.l_tmp[..m],
        ) else {
            return;
        };
        match prep {
            Ok((sidx, w)) => {
                self.enqueue::<true>(ctx, slot, text, sidx, w, scratch, out);
            }
            Err((sidx, eidx)) => {
                let w = eidx - sidx + 1;
                if w == m {
                    let score = score_contiguous_ascii(text, sidx, m, ctx.scheme);
                    apply_match::<true>(
                        &mut out[slot].1,
                        TermMatch {
                            score,
                            begin: sidx as u32,
                            end: (eidx + 1) as u32,
                        },
                        ctx.needs_span,
                    );
                } else if let Some(tm) = match_term_ascii_inner(
                    ctx.term,
                    text,
                    ctx.scheme,
                    ctx.forward,
                    ctx.needs_span,
                    scratch,
                    None,
                ) {
                    apply_match::<true>(&mut out[slot].1, tm, ctx.needs_span);
                }
            }
        }
    }

    #[inline]
    fn flush<const ACCUMULATE: bool>(
        &mut self,
        ctx: &TermBatchCtx<'_>,
        scratch: &mut MatcherScratch,
        out: &mut [(usize, TermMatch)],
    ) {
        let m = ctx.pat.len();
        for b_idx in 0..3 {
            let cnt = self.cnts[b_idx];
            if cnt == 0 {
                continue;
            }
            let bin = &mut self.bins[b_idx];
            if cnt < 3 {
                flush_scalar_tail::<_, ACCUMULATE>(&bin[..cnt], ctx, scratch, out);
                continue;
            }
            let pad = bin[0];
            let bin_base = b_idx * 8 * m;
            for (k, lane) in bin.iter_mut().enumerate().skip(cnt) {
                *lane = pad;
                let dst_off = bin_base + k * m;
                self.ws.f_bins.copy_within(bin_base..bin_base + m, dst_off);
                self.ws.l_bins.copy_within(bin_base..bin_base + m, dst_off);
            }
            let res = dispatch_8lane(
                bin,
                b_idx,
                ctx.pat,
                ctx.cs,
                ctx.scheme,
                ctx.forward,
                ctx.needs_span,
                self.ws,
                scratch,
            );
            for k in 0..cnt {
                apply_match::<ACCUMULATE>(&mut out[bin[k].slot].1, res[k], ctx.needs_span);
            }
        }
    }
}
