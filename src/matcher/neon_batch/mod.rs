//! Single-term and multi-clause NEON vertical batch evaluation drivers with portable fallback.
//!
//! Matched lines reserve an in-place slot in `out` in strict arrival order before entering width
//! bins (`<=64`, `65..=255` for 16-lane; `<=64`, `65..=256`, `257..=512` for 8-lane), so `out`
//! always remains strictly ordered by `line_idx_in_batch` for stable downstream ranking.

#[cfg(all(target_arch = "aarch64", target_endian = "little"))]
mod bins;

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
            out.push((idx, TermMatch::ZERO));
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
        // (`2 <= m <= MAX_W8`): existence prefilter pass + NEON batch scoring pass.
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
        with_neon_ws, BatchSurvivor, NeonBatchWorkspace, MAX_W8,
    };
    use crate::matcher::query::{
        byte_rarity_weight, compute_conjunctive_eval_order, is_ultra_rare_byte,
    };
    use crate::matcher::simd;
    use crate::matcher::smith_waterman::{match_term_ascii_inner, FzfV2Evaluator};
    use crate::ports::{MatcherScratch, PlanEvaluator};

    use super::bins::{apply_match, Bin16Driver, Bin8Driver, LaneDriver, TermBatchCtx};

    #[allow(clippy::too_many_arguments)]
    #[inline(always)]
    fn drive_single_fuzzy<'a, D: LaneDriver<'a>>(
        driver: &mut D,
        evaluator: &FzfV2Evaluator,
        plan: &QueryPlan,
        ctx: &TermBatchCtx<'_>,
        use_rarest: bool,
        rarest_byte: u8,
        slab: &'a [u8],
        lines: &[(u32, u32, bool)],
        scratch: &mut MatcherScratch,
        out: &mut Vec<(usize, TermMatch)>,
    ) {
        let m = ctx.pat.len();
        for (idx, &(off, len, is_ascii)) in lines.iter().enumerate() {
            let start = off as usize;
            let text = &slab[start..start + len as usize];
            debug_assert!(
                !is_ascii || simd::is_all_ascii(text),
                "eval_lines_batch called with is_ascii=true on non-ASCII line"
            );
            if !is_ascii {
                if let Some(tm) = evaluator.eval_plan_hint(
                    plan,
                    text,
                    ctx.scheme,
                    false,
                    ctx.needs_span,
                    scratch,
                ) {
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
            driver.feed_single(idx, text, ctx, scratch, out);
        }
        driver.flush::<false>(ctx, scratch, out);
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
        let rarest_byte = if use_rarest {
            ctx.pat[term.rarest_idx]
        } else {
            0
        };

        if m <= 4 {
            let mut driver = Bin16Driver::new();
            drive_single_fuzzy(
                &mut driver,
                evaluator,
                plan,
                &ctx,
                use_rarest,
                rarest_byte,
                slab,
                lines,
                scratch,
                out,
            );
            return;
        }

        with_neon_ws(|ws| {
            let mut driver = Bin8Driver::new(ws, m);
            drive_single_fuzzy(
                &mut driver,
                evaluator,
                plan,
                &ctx,
                use_rarest,
                rarest_byte,
                slab,
                lines,
                scratch,
                out,
            );
        });
    }

    #[inline(always)]
    fn drive_survivors_fuzzy<'a, D: LaneDriver<'a>>(
        driver: &mut D,
        ctx: &TermBatchCtx<'_>,
        slab: &'a [u8],
        survivors: &[BatchSurvivor],
        or_filter: Option<(usize, usize)>,
        scratch: &mut MatcherScratch,
        out: &mut [(usize, TermMatch)],
    ) {
        for s in survivors {
            if let Some((ci, ti)) = or_filter {
                if s.winners[ci] != ti {
                    continue;
                }
            }
            let start = s.off as usize;
            let text = &slab[start..start + s.len as usize];
            driver.feed_survivor(s.slot, text, ctx, scratch, out);
        }
        driver.flush::<true>(ctx, scratch, out);
    }

    /// Batch-scores a positive ASCII `Fuzzy` term (`2 <= m <= MAX_W8`) across surviving lines
    /// from the prefilter pass, accumulating `(score, min_begin, max_end)` in-place into `out[slot].1`.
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
            let mut driver = Bin16Driver::new();
            drive_survivors_fuzzy(&mut driver, ctx, slab, survivors, or_filter, scratch, out);
        } else {
            let mut driver = Bin8Driver::new(ws, m);
            drive_survivors_fuzzy(&mut driver, ctx, slab, survivors, or_filter, scratch, out);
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
            // Detach survivors buffer temporarily so the scoring pass can borrow `&survivors`
            // alongside `&mut ws`.
            let mut survivors = core::mem::take(&mut ws.survivors);
            survivors.clear();

            for (idx, &(off, len, is_ascii)) in lines.iter().enumerate() {
                let start = off as usize;
                let text = &slab[start..start + len as usize];
                debug_assert!(
                    !is_ascii || simd::is_all_ascii(text),
                    "eval_multiclause_batch_neon called with is_ascii=true on non-ASCII line"
                );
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
                            min_end: if needs_span { u32::MAX } else { 0 },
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

                // Finalize `begin` and `min_end` for any line where every winning OR branch was negated.
                if needs_span {
                    for s in &survivors {
                        if out[s.slot].1.begin == u32::MAX {
                            out[s.slot].1.begin = 0;
                        }
                        if out[s.slot].1.min_end == u32::MAX {
                            out[s.slot].1.min_end = 0;
                        }
                    }
                }
            }

            survivors.clear();
            ws.survivors = survivors;
        });
    }
}
