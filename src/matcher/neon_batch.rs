//! Single-term and multi-clause NEON vertical batch evaluation drivers with portable fallback.
//!
//! Matched lines reserve an in-place slot in `out` in strict arrival order before entering width
//! bins (`<=64`, `65..=255` for 16-lane; `<=64`, `65..=256`, `257..=512` for 8-lane), so `out`
//! always remains strictly ordered by `line_idx_in_batch` for stable downstream ranking.

use crate::domain::{QueryPlan, ScoreScheme, TermMatch};
use crate::matcher::smith_waterman::FzfV2Evaluator;
use crate::ports::{MatcherScratch, PlanEvaluator};

/// Entry point called by [`FzfV2Evaluator::eval_lines_batch`].
#[allow(clippy::too_many_arguments)]
pub(super) fn eval_lines_batch_impl(
    evaluator: &FzfV2Evaluator,
    plan: &QueryPlan,
    slab: &[u8],
    lines: &[(u32, u32, bool)],
    scheme: ScoreScheme,
    needs_span: bool,
    scratch: &mut MatcherScratch,
    out: &mut Vec<(usize, TermMatch)>,
) {
    out.clear();
    if lines.is_empty() {
        return;
    }

    if plan.clauses.is_empty() {
        out.reserve(lines.len());
        for idx in 0..lines.len() {
            out.push((idx, TermMatch { score: 0, begin: 0, end: 0 }));
        }
        return;
    }

    #[cfg(all(target_arch = "aarch64", target_endian = "little"))]
    {
        use crate::domain::TermKind;
        use crate::matcher::neon_dp::MAX_W8;

        // Single positive ASCII fuzzy term (`2 <= m <= MAX_W8`): direct NEON vertical DP.
        if let Some(term) = plan.single_positive_fuzzy() {
            let m = term.raw_pattern.len();
            if term.is_ascii && (2..=MAX_W8).contains(&m) {
                batch_neon::eval_single_fuzzy_batch_neon(
                    evaluator, plan, term, slab, lines, scheme, needs_span, scratch, out,
                );
                return;
            }
        }

        // Multi-clause ASCII plan (`2 <= nc <= 16`) with at least one positive ASCII fuzzy term
        // (`2 <= m <= MAX_W8`): Phase-1 existence prefilter + Phase-2 NEON batch scoring.
        let nc = plan.clauses.len();
        if (2..=16).contains(&nc)
            && plan
                .clauses
                .iter()
                .all(|c| c.terms.iter().all(|t| t.is_ascii))
            && plan.clauses.iter().any(|c| {
                c.terms.iter().any(|t| {
                    !t.inverse
                        && t.kind == TermKind::Fuzzy
                        && (2..=MAX_W8).contains(&t.raw_pattern.len())
                })
            })
        {
            batch_neon::eval_multiclause_batch_neon(
                evaluator, plan, slab, lines, scheme, needs_span, scratch, out,
            );
            return;
        }
    }

    // Fallback for `m == 1`, non-fuzzy plans, pure negation, non-ASCII queries, `m > 512`,
    // `nc > 16`, or non-AArch64 targets.
    for (idx, &(off, len, is_ascii)) in lines.iter().enumerate() {
        let start = off as usize;
        let end = start + len as usize;
        if let Some(tm) = evaluator.eval_plan_hint(
            plan,
            &slab[start..end],
            scheme,
            is_ascii,
            needs_span,
            scratch,
        ) {
            out.push((idx, tm));
        }
    }
}

#[cfg(all(target_arch = "aarch64", target_endian = "little"))]
mod batch_neon {
    use crate::domain::{QueryPlan, ScoreScheme, Term, TermKind, TermMatch};
    use crate::matcher::exact::term_exists_ascii;
    use crate::matcher::neon_dp::{
        dispatch_16lane, dispatch_8lane, with_neon_ws, BatchSurvivor, NeonBatchWorkspace, Win16,
        Win8Meta, MAX_W8,
    };
    use crate::matcher::query::{
        byte_rarity_weight, compute_conjunctive_eval_order, is_ultra_rare_byte,
    };
    use crate::matcher::scoring::score_contiguous_ascii;
    use crate::matcher::simd;
    use crate::matcher::smith_waterman::{match_term_ascii_inner, FzfV2Evaluator};
    use crate::ports::{MatcherScratch, PlanEvaluator};

    #[derive(Copy, Clone)]
    struct TermBatchCtx<'t> {
        term: &'t Term,
        pat: &'t [u8],
        cs: bool,
        scheme: ScoreScheme,
        forward: bool,
        needs_span: bool,
    }

    impl<'t> TermBatchCtx<'t> {
        #[inline(always)]
        fn new(term: &'t Term, scheme: ScoreScheme, forward: bool, needs_span: bool) -> Self {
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
    fn apply_match<const ACCUMULATE: bool>(dst: &mut TermMatch, tm: TermMatch, needs_span: bool) {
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

    /// Inserts a width-binned window into the 2-bin 16-lane state and dispatches when full.
    #[allow(clippy::too_many_arguments)]
    #[inline(always)]
    fn enqueue_bin16<'a, const ACCUMULATE: bool>(
        bins: &mut [[Win16<'a>; 16]; 2],
        cnts: &mut [usize; 2],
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
        bins[b_idx][cnts[b_idx]] = Win16 {
            slot,
            text,
            sidx,
            f_col,
            last_col: span as u8,
        };
        cnts[b_idx] += 1;
        if cnts[b_idx] == 16 {
            // SAFETY: All 16 lanes hold valid ASCII windows with `w <= 255` and `pat.len() in 2..=4`.
            let res = unsafe {
                dispatch_16lane(
                    &bins[b_idx],
                    ctx.pat,
                    ctx.cs,
                    ctx.scheme,
                    ctx.forward,
                    ctx.needs_span,
                    scratch,
                )
            };
            for k in 0..16 {
                apply_match::<ACCUMULATE>(&mut out[bins[b_idx][k].slot].1, res[k], ctx.needs_span);
            }
            cnts[b_idx] = 0;
        }
    }

    /// Inserts a width-binned window into the 3-bin 8-lane state and dispatches when full.
    #[allow(clippy::too_many_arguments)]
    #[inline(always)]
    fn enqueue_bin8<'a, const ACCUMULATE: bool>(
        bins: &mut [[Win8Meta<'a>; 8]; 3],
        cnts: &mut [usize; 3],
        ctx: &TermBatchCtx<'_>,
        slot: usize,
        text: &'a [u8],
        sidx: usize,
        w: usize,
        ws: &mut NeonBatchWorkspace,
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
        let lane = cnts[b_idx];
        bins[b_idx][lane] = Win8Meta {
            slot,
            text,
            sidx,
            w,
        };
        let dst_off = (b_idx * 8 + lane) * m;
        ws.f_bins[dst_off..dst_off + m].copy_from_slice(&ws.f_tmp[..m]);
        ws.l_bins[dst_off..dst_off + m].copy_from_slice(&ws.l_tmp[..m]);
        cnts[b_idx] += 1;
        if cnts[b_idx] == 8 {
            // SAFETY: All 8 lanes hold valid ASCII windows with `m <= w <= MAX_W8`.
            let res = unsafe {
                dispatch_8lane(
                    &bins[b_idx],
                    b_idx,
                    ctx.pat,
                    ctx.cs,
                    ctx.scheme,
                    ctx.forward,
                    ctx.needs_span,
                    ws,
                    scratch,
                )
            };
            for k in 0..8 {
                apply_match::<ACCUMULATE>(&mut out[bins[b_idx][k].slot].1, res[k], ctx.needs_span);
            }
            cnts[b_idx] = 0;
        }
    }

    /// Flushes a 16-lane bin with `cnt in 1..=16` entries, back-patching `out[slot].1` in-place.
    #[inline]
    fn flush_bin16<const ACCUMULATE: bool>(
        bin: &mut [Win16; 16],
        cnt: usize,
        ctx: &TermBatchCtx<'_>,
        scratch: &mut MatcherScratch,
        out: &mut [(usize, TermMatch)],
    ) {
        if cnt == 0 {
            return;
        }
        if cnt < 4 {
            for w in &bin[..cnt] {
                if let Some(tm) = match_term_ascii_inner(
                    ctx.term,
                    w.text,
                    ctx.scheme,
                    ctx.forward,
                    ctx.needs_span,
                    scratch,
                    None,
                ) {
                    apply_match::<ACCUMULATE>(&mut out[w.slot].1, tm, ctx.needs_span);
                }
            }
            return;
        }
        // Pad remaining lanes with lane 0 (same width bin, so `max_last` does not grow).
        let pad = bin[0];
        for lane in &mut bin[cnt..16] {
            *lane = pad;
        }
        // SAFETY: All 16 lanes hold valid ASCII windows with `w <= 255` and `pat.len() in 2..=4`.
        let res = unsafe {
            dispatch_16lane(
                bin,
                ctx.pat,
                ctx.cs,
                ctx.scheme,
                ctx.forward,
                ctx.needs_span,
                scratch,
            )
        };
        for k in 0..cnt {
            apply_match::<ACCUMULATE>(&mut out[bin[k].slot].1, res[k], ctx.needs_span);
        }
    }

    /// Flushes an 8-lane bin with `cnt in 1..=8` entries, back-patching `out[slot].1` in-place.
    #[inline]
    fn flush_bin8<const ACCUMULATE: bool>(
        bin: &mut [Win8Meta; 8],
        bin_idx: usize,
        cnt: usize,
        ctx: &TermBatchCtx<'_>,
        scratch: &mut MatcherScratch,
        ws: &mut NeonBatchWorkspace,
        out: &mut [(usize, TermMatch)],
    ) {
        if cnt == 0 {
            return;
        }
        if cnt < 3 {
            for w in &bin[..cnt] {
                if let Some(tm) = match_term_ascii_inner(
                    ctx.term,
                    w.text,
                    ctx.scheme,
                    ctx.forward,
                    ctx.needs_span,
                    scratch,
                    None,
                ) {
                    apply_match::<ACCUMULATE>(&mut out[w.slot].1, tm, ctx.needs_span);
                }
            }
            return;
        }
        let m = ctx.pat.len();
        let pad = bin[0];
        let bin_base = bin_idx * 8 * m;
        for k in cnt..8 {
            bin[k] = pad;
            let dst_off = bin_base + k * m;
            ws.f_bins.copy_within(bin_base..bin_base + m, dst_off);
            ws.l_bins.copy_within(bin_base..bin_base + m, dst_off);
        }
        // SAFETY: All 8 lanes hold valid ASCII windows with `m <= w <= MAX_W8`.
        let res = unsafe {
            dispatch_8lane(
                bin,
                bin_idx,
                ctx.pat,
                ctx.cs,
                ctx.scheme,
                ctx.forward,
                ctx.needs_span,
                ws,
                scratch,
            )
        };
        for k in 0..cnt {
            apply_match::<ACCUMULATE>(&mut out[bin[k].slot].1, res[k], ctx.needs_span);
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
        let n = text.len();
        if m > n {
            return None;
        }
        let sidx = if cs {
            simd::find_byte(text, pat[0])
        } else {
            simd::find_byte_ci(text, pat[0])
        }?;
        f_scratch.clear();
        f_scratch.reserve(m);
        f_scratch.push(sidx);

        let mut pos = sidx + 1;
        for &pb in &pat[1..] {
            if pos >= n {
                return None;
            }
            let off = if cs {
                simd::find_byte(&text[pos..], pb)
            } else {
                simd::find_byte_ci(&text[pos..], pb)
            }?;
            pos += off;
            f_scratch.push(pos);
            pos += 1;
        }

        let fl = f_scratch[m - 1];
        let eidx = fl
            + if cs {
                simd::rfind_byte(&text[fl..], pat[m - 1])
            } else {
                simd::rfind_byte_ci(&text[fl..], pat[m - 1])
            }
            .unwrap_or(0);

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

    #[allow(clippy::too_many_arguments)]
    pub(super) fn eval_single_fuzzy_batch_neon(
        evaluator: &FzfV2Evaluator,
        plan: &QueryPlan,
        term: &Term,
        slab: &[u8],
        lines: &[(u32, u32, bool)],
        scheme: ScoreScheme,
        needs_span: bool,
        scratch: &mut MatcherScratch,
        out: &mut Vec<(usize, TermMatch)>,
    ) {
        let ctx = TermBatchCtx::new(term, scheme, plan.forward, needs_span);
        let m = ctx.pat.len();
        let use_rarest = term.rarest_idx > 0
            && term.rarest_idx < m
            && is_ultra_rare_byte(ctx.pat[term.rarest_idx], ctx.cs)
            && byte_rarity_weight(ctx.pat[term.rarest_idx], ctx.cs)
                < byte_rarity_weight(ctx.pat[0], ctx.cs);
        let rarest_byte = if use_rarest { ctx.pat[term.rarest_idx] } else { 0 };

        if m <= 4 {
            let mut bins = [[Win16::EMPTY; 16]; 2];
            let mut cnts = [0usize; 2];

            for (idx, &(off, len, is_ascii)) in lines.iter().enumerate() {
                let start = off as usize;
                let text = &slab[start..start + len as usize];
                if !is_ascii {
                    if let Some(tm) = evaluator
                        .eval_plan_hint(plan, text, scheme, false, needs_span, scratch)
                    {
                        out.push((idx, tm));
                    }
                    continue;
                }
                if text.len() < m {
                    continue;
                }
                if use_rarest && text.len() >= 24 {
                    let found = if ctx.cs {
                        simd::find_byte(text, rarest_byte)
                    } else {
                        simd::find_byte_ci(text, rarest_byte)
                    };
                    if found.is_none() {
                        continue;
                    }
                }
                let Some((sidx, f_abs, eidx)) = fwd_pass_m4(text, ctx.pat, ctx.cs) else {
                    continue;
                };
                let span = eidx - sidx;
                if span == m - 1 {
                    let score = score_contiguous_ascii(text, sidx, m, scheme);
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
                    enqueue_bin16::<false>(
                        &mut bins, &mut cnts, &ctx, slot, text, sidx, f_abs, span, scratch, out,
                    );
                } else if let Some(tm) = match_term_ascii_inner(
                    term, text, scheme, plan.forward, needs_span, scratch, None,
                ) {
                    out.push((idx, tm));
                }
            }

            for b_idx in 0..2 {
                flush_bin16::<false>(&mut bins[b_idx], cnts[b_idx], &ctx, scratch, out);
            }
            return;
        }

        with_neon_ws(|ws| {
            ws.ensure_bin_stride(3, m);
            let mut bins = [[Win8Meta::EMPTY; 8]; 3];
            let mut cnts = [0usize; 3];

            for (idx, &(off, len, is_ascii)) in lines.iter().enumerate() {
                let start = off as usize;
                let text = &slab[start..start + len as usize];
                if !is_ascii {
                    if let Some(tm) = evaluator
                        .eval_plan_hint(plan, text, scheme, false, needs_span, scratch)
                    {
                        out.push((idx, tm));
                    }
                    continue;
                }
                if text.len() < m {
                    continue;
                }
                if use_rarest && text.len() >= 24 {
                    let found = if ctx.cs {
                        simd::find_byte(text, rarest_byte)
                    } else {
                        simd::find_byte_ci(text, rarest_byte)
                    };
                    if found.is_none() {
                        continue;
                    }
                }
                let Some(prep) = prep_window_8(
                    text,
                    ctx.pat,
                    ctx.cs,
                    &mut scratch.f_idx,
                    &mut ws.f_tmp[..m],
                    &mut ws.l_tmp[..m],
                ) else {
                    continue;
                };
                match prep {
                    Ok((sidx, w)) => {
                        let slot = out.len();
                        out.push((idx, TermMatch { score: 0, begin: 0, end: 0 }));
                        enqueue_bin8::<false>(
                            &mut bins, &mut cnts, &ctx, slot, text, sidx, w, ws, scratch, out,
                        );
                    }
                    Err((sidx, eidx)) => {
                        let w = eidx - sidx + 1;
                        if w == m {
                            let score = score_contiguous_ascii(text, sidx, m, scheme);
                            out.push((
                                idx,
                                TermMatch {
                                    score,
                                    begin: sidx as u32,
                                    end: (eidx + 1) as u32,
                                },
                            ));
                        } else if let Some(tm) = match_term_ascii_inner(
                            term, text, scheme, plan.forward, needs_span, scratch, None,
                        ) {
                            out.push((idx, tm));
                        }
                    }
                }
            }

            for b_idx in 0..3 {
                flush_bin8::<false>(&mut bins[b_idx], b_idx, cnts[b_idx], &ctx, scratch, ws, out);
            }
        });
    }

    /// Batch-scores a positive ASCII `Fuzzy` term (`2 <= m <= MAX_W8`) across surviving lines
    /// from Phase 1, accumulating `(score, min_begin, max_end)` in-place into `out[slot].1`.
    fn batch_score_survivors_fuzzy(
        ctx: &TermBatchCtx<'_>,
        slab: &[u8],
        survivors: &[BatchSurvivor],
        or_filter: Option<(usize, usize)>,
        scratch: &mut MatcherScratch,
        out: &mut [(usize, TermMatch)],
        ws: &mut NeonBatchWorkspace,
    ) {
        let m = ctx.pat.len();

        if m <= 4 {
            let mut bins = [[Win16::EMPTY; 16]; 2];
            let mut cnts = [0usize; 2];

            for s in survivors {
                if let Some((ci, ti)) = or_filter {
                    if s.winners[ci] != ti {
                        continue;
                    }
                }
                let start = s.off as usize;
                let text = &slab[start..start + s.len as usize];
                let Some((sidx, f_abs, eidx)) = fwd_pass_m4(text, ctx.pat, ctx.cs) else {
                    continue;
                };
                let span = eidx - sidx;
                if span == m - 1 {
                    let score = score_contiguous_ascii(text, sidx, m, ctx.scheme);
                    apply_match::<true>(
                        &mut out[s.slot].1,
                        TermMatch {
                            score,
                            begin: sidx as u32,
                            end: (eidx + 1) as u32,
                        },
                        ctx.needs_span,
                    );
                } else if span < 255 {
                    enqueue_bin16::<true>(
                        &mut bins, &mut cnts, ctx, s.slot, text, sidx, f_abs, span, scratch, out,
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
                    apply_match::<true>(&mut out[s.slot].1, tm, ctx.needs_span);
                }
            }

            for b_idx in 0..2 {
                flush_bin16::<true>(&mut bins[b_idx], cnts[b_idx], ctx, scratch, out);
            }
            return;
        }

        ws.ensure_bin_stride(3, m);
        let mut bins = [[Win8Meta::EMPTY; 8]; 3];
        let mut cnts = [0usize; 3];

        for s in survivors {
            if let Some((ci, ti)) = or_filter {
                if s.winners[ci] != ti {
                    continue;
                }
            }
            let start = s.off as usize;
            let text = &slab[start..start + s.len as usize];
            let Some(prep) = prep_window_8(
                text,
                ctx.pat,
                ctx.cs,
                &mut scratch.f_idx,
                &mut ws.f_tmp[..m],
                &mut ws.l_tmp[..m],
            ) else {
                continue;
            };
            match prep {
                Ok((sidx, w)) => {
                    enqueue_bin8::<true>(
                        &mut bins, &mut cnts, ctx, s.slot, text, sidx, w, ws, scratch, out,
                    );
                }
                Err((sidx, eidx)) => {
                    let w = eidx - sidx + 1;
                    if w == m {
                        let score = score_contiguous_ascii(text, sidx, m, ctx.scheme);
                        apply_match::<true>(
                            &mut out[s.slot].1,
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
                        apply_match::<true>(&mut out[s.slot].1, tm, ctx.needs_span);
                    }
                }
            }
        }

        for b_idx in 0..3 {
            flush_bin8::<true>(&mut bins[b_idx], b_idx, cnts[b_idx], ctx, scratch, ws, out);
        }
    }

    #[inline]
    fn score_survivors_term(
        ctx: &TermBatchCtx<'_>,
        slab: &[u8],
        survivors: &[BatchSurvivor],
        or_filter: Option<(usize, usize)>,
        scratch: &mut MatcherScratch,
        out: &mut [(usize, TermMatch)],
        ws: &mut NeonBatchWorkspace,
    ) {
        if ctx.term.inverse {
            return;
        }
        if ctx.term.kind == TermKind::Fuzzy && (2..=MAX_W8).contains(&ctx.pat.len()) {
            batch_score_survivors_fuzzy(ctx, slab, survivors, or_filter, scratch, out, ws);
        } else {
            for s in survivors {
                if let Some((ci, ti)) = or_filter {
                    if s.winners[ci] != ti {
                        continue;
                    }
                }
                let start = s.off as usize;
                let text = &slab[start..start + s.len as usize];
                if let Some(tm) = match_term_ascii_inner(
                    ctx.term,
                    text,
                    ctx.scheme,
                    ctx.forward,
                    ctx.needs_span,
                    scratch,
                    None,
                ) {
                    apply_match::<true>(&mut out[s.slot].1, tm, ctx.needs_span);
                }
            }
        }
    }

    #[allow(clippy::too_many_arguments)]
    pub(super) fn eval_multiclause_batch_neon(
        evaluator: &FzfV2Evaluator,
        plan: &QueryPlan,
        slab: &[u8],
        lines: &[(u32, u32, bool)],
        scheme: ScoreScheme,
        needs_span: bool,
        scratch: &mut MatcherScratch,
        out: &mut Vec<(usize, TermMatch)>,
    ) {
        let nc = plan.clauses.len();
        let (order_arr, _) = compute_conjunctive_eval_order(plan);
        let order = &order_arr[..nc];

        with_neon_ws(|ws| {
            // Detach survivors buffer temporarily so Phase 2 can borrow `&survivors` alongside `&mut ws`.
            let mut survivors = core::mem::take(&mut ws.survivors);
            survivors.clear();

            for (idx, &(off, len, is_ascii)) in lines.iter().enumerate() {
                let start = off as usize;
                let text = &slab[start..start + len as usize];
                if !is_ascii {
                    if let Some(tm) = evaluator
                        .eval_plan_hint(plan, text, scheme, false, needs_span, scratch)
                    {
                        out.push((idx, tm));
                    }
                    continue;
                }

                let mut winners = [0usize; 16];
                let mut all_ok = true;
                for &ci in order {
                    let clause = &plan.clauses[ci];
                    if clause.terms.len() == 1 {
                        let t = &clause.terms[0];
                        if term_exists_ascii(t, text) == t.inverse {
                            all_ok = false;
                            break;
                        }
                        winners[ci] = 0;
                    } else {
                        let mut found_idx = usize::MAX;
                        for (ti, t) in clause.terms.iter().enumerate() {
                            if term_exists_ascii(t, text) != t.inverse {
                                found_idx = ti;
                                break;
                            }
                        }
                        if found_idx == usize::MAX {
                            all_ok = false;
                            break;
                        }
                        winners[ci] = found_idx;
                    }
                }

                if all_ok {
                    let slot = out.len();
                    out.push((
                        idx,
                        TermMatch {
                            score: 0,
                            begin: if needs_span { u32::MAX } else { 0 },
                            end: 0,
                        },
                    ));
                    survivors.push(BatchSurvivor {
                        slot,
                        off,
                        len,
                        winners,
                    });
                }
            }

            if !survivors.is_empty() {
                for (ci, clause) in plan.clauses.iter().enumerate() {
                    if clause.terms.len() == 1 {
                        let ctx =
                            TermBatchCtx::new(&clause.terms[0], scheme, plan.forward, needs_span);
                        score_survivors_term(&ctx, slab, &survivors, None, scratch, out, ws);
                    } else {
                        for (ti, term) in clause.terms.iter().enumerate() {
                            let ctx = TermBatchCtx::new(term, scheme, plan.forward, needs_span);
                            score_survivors_term(
                                &ctx,
                                slab,
                                &survivors,
                                Some((ci, ti)),
                                scratch,
                                out,
                                ws,
                            );
                        }
                    }
                }

                // Finalize `begin` for any line where every winning OR branch was negated.
                if needs_span {
                    for s in &survivors {
                        if out[s.slot].1.begin == u32::MAX {
                            out[s.slot].1.begin = 0;
                        }
                    }
                }
            }

            survivors.clear();
            ws.survivors = survivors;
        });
    }
}
