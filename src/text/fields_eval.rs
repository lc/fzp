//! `--nth` multi-range query evaluation and position tracing over tokenized fields.

use crate::domain::{
    FieldTransform, MatchTrace, OrClause, QueryPlan, ScoreScheme, Term, TermMatch,
};
use crate::matcher::simd;
use crate::ports::{MatcherScratch, PlanEvaluator};

use super::fields::{nth_ranges_into, TokenSpan};

/// Builds a single-term positive `QueryPlan` for multi-range evaluation when `plan.forward` is
/// `false` or position traceback is required.
fn single_positive_plan(term: &Term, literal: bool, forward: bool) -> QueryPlan {
    let mut pos = term.clone();
    pos.inverse = false;
    QueryPlan {
        clauses: vec![OrClause { terms: vec![pos] }],
        literal,
        forward,
    }
}

#[inline]
pub fn rune_offset(text: &[u8], byte_off: usize) -> usize {
    if byte_off == 0 {
        return 0;
    }
    let prefix = &text[..byte_off];
    if simd::is_all_ascii(prefix) {
        byte_off
    } else {
        crate::text::count_lossy_runes(prefix)
    }
}

#[inline]
fn shift_term_match(mut tm: TermMatch, rune_lo: usize) -> TermMatch {
    if tm.begin < tm.end {
        let off = rune_lo.min(u32::MAX as usize) as u32;
        tm.begin = tm.begin.saturating_add(off);
        tm.end = tm.end.saturating_add(off);
        tm.min_end = tm.min_end.saturating_add(off);
    }
    tm
}

#[inline]
fn term_match_as_trace(tm: TermMatch) -> MatchTrace {
    MatchTrace {
        score: tm.score,
        begin: tm.begin as usize,
        end: tm.end as usize,
        positions: Vec::new(),
    }
}

struct NthEvalCtx<'a> {
    plan: &'a QueryPlan,
    text: &'a [u8],
    scheme: ScoreScheme,
    evaluator: &'a dyn PlanEvaluator,
}

fn best_positive_term<const TRACE: bool>(
    ctx: &NthEvalCtx<'_>,
    term: &Term,
    ranges: &[(usize, usize)],
    scratch: &mut MatcherScratch,
) -> Option<(usize, MatchTrace)> {
    let single = (TRACE || !ctx.plan.forward)
        .then(|| single_positive_plan(term, ctx.plan.literal, ctx.plan.forward));
    let mut best: Option<(usize, MatchTrace)> = None;

    for &(lo, hi) in ranges {
        let slice = &ctx.text[lo..hi];
        let candidate = match (&single, TRACE) {
            (Some(p), true) => ctx.evaluator.eval_plan_trace(p, slice, ctx.scheme, scratch),
            (Some(p), false) => ctx
                .evaluator
                .eval_plan(p, slice, ctx.scheme, scratch)
                .map(term_match_as_trace),
            (None, _) => ctx
                .evaluator
                .match_term(term, slice, ctx.scheme, ctx.plan.literal, scratch)
                .map(term_match_as_trace),
        };
        if let Some(tr) = candidate {
            if best.as_ref().is_none_or(|(_, b)| tr.score > b.score) {
                best = Some((lo, tr));
            }
        }
    }
    best
}

fn eval_nth_impl<const TRACE: bool>(
    ctx: &NthEvalCtx<'_>,
    transform: &FieldTransform,
    scratch: &mut MatcherScratch,
    tokens: &mut Vec<TokenSpan>,
    ranges: &mut Vec<(usize, usize)>,
) -> Option<(MatchTrace, usize)> {
    if ctx.plan.is_empty() {
        return Some((
            MatchTrace {
                score: 0,
                begin: 0,
                end: 0,
                positions: Vec::new(),
            },
            0,
        ));
    }

    nth_ranges_into(ctx.text, transform, tokens, ranges);
    eval_nth_ranges_impl::<TRACE>(ctx, ranges, scratch)
}

fn eval_nth_ranges_impl<const TRACE: bool>(
    ctx: &NthEvalCtx<'_>,
    ranges: &[(usize, usize)],
    scratch: &mut MatcherScratch,
) -> Option<(MatchTrace, usize)> {
    if ctx.plan.is_empty() {
        return Some((
            MatchTrace {
                score: 0,
                begin: 0,
                end: 0,
                positions: Vec::new(),
            },
            0,
        ));
    }

    if ranges.is_empty() {
        // With zero slices, negated terms hold vacuously and positive terms fail.
        let all_clauses_satisfied = ctx
            .plan
            .clauses
            .iter()
            .all(|c| c.terms.iter().any(|t| t.inverse));
        return if all_clauses_satisfied {
            Some((
                MatchTrace {
                    score: 0,
                    begin: 0,
                    end: 0,
                    positions: Vec::new(),
                },
                0,
            ))
        } else {
            None
        };
    }

    if ranges.len() == 1 {
        let (lo, hi) = ranges[0];
        let slice = &ctx.text[lo..hi];
        if TRACE {
            let mut tr = ctx
                .evaluator
                .eval_plan_trace(ctx.plan, slice, ctx.scheme, scratch)?;
            if lo != 0 && (!tr.positions.is_empty() || tr.begin < tr.end) {
                let rune_lo = rune_offset(ctx.text, lo);
                tr.begin += rune_lo;
                tr.end += rune_lo;
                for p in &mut tr.positions {
                    *p += lo;
                }
            }
            let end = tr.end;
            return Some((tr, end));
        }
        let tm = ctx
            .evaluator
            .eval_plan(ctx.plan, slice, ctx.scheme, scratch)?;
        let shifted = if lo != 0 {
            shift_term_match(tm, rune_offset(ctx.text, lo))
        } else {
            tm
        };
        return Some((term_match_as_trace(shifted), shifted.min_end as usize));
    }

    let mut total_score: i32 = 0;
    let mut min_begin: usize = usize::MAX;
    let mut min_end: usize = usize::MAX;
    let mut max_end: usize = 0;
    let mut any_positive = false;
    let mut positions: Vec<usize> = Vec::new();

    for clause in &ctx.plan.clauses {
        let mut clause_matched = false;
        for term in &clause.terms {
            if term.inverse {
                let matched_any = ranges.iter().any(|&(lo, hi)| {
                    ctx.evaluator
                        .match_term(
                            term,
                            &ctx.text[lo..hi],
                            ctx.scheme,
                            ctx.plan.literal,
                            scratch,
                        )
                        .is_some()
                });
                if !matched_any {
                    clause_matched = true;
                    break;
                }
            } else if let Some((best_lo, tr)) =
                best_positive_term::<TRACE>(ctx, term, ranges, scratch)
            {
                total_score = total_score.saturating_add(tr.score);
                let has_span = if TRACE {
                    !tr.positions.is_empty() || tr.begin < tr.end
                } else {
                    tr.begin < tr.end
                };
                if has_span {
                    let rune_lo = rune_offset(ctx.text, best_lo);
                    let b = tr.begin.saturating_add(rune_lo);
                    let e = tr.end.saturating_add(rune_lo);
                    if b < min_begin {
                        min_begin = b;
                    }
                    if e < min_end {
                        min_end = e;
                    }
                    if e > max_end {
                        max_end = e;
                    }
                    if TRACE {
                        for p in tr.positions {
                            positions.push(p + best_lo);
                        }
                    }
                    any_positive = true;
                }
                clause_matched = true;
                break;
            }
        }
        if !clause_matched {
            return None;
        }
    }

    if TRACE {
        positions.sort_unstable();
        positions.dedup();
    }

    Some((
        MatchTrace {
            score: total_score,
            begin: if any_positive { min_begin } else { 0 },
            end: if any_positive { max_end } else { 0 },
            positions,
        },
        if any_positive { min_end } else { 0 },
    ))
}

/// Evaluates `plan` against the `--nth` field slices of `text` with `fzf` multi-range semantics.
///
/// Positive terms match the highest-scoring slice across `ranges`; negated terms (`!t`) succeed
/// iff `t` matches none of the slices. Within an `OrClause`, the leftmost matching term wins.
#[allow(clippy::too_many_arguments)]
pub fn eval_plan_on_nth(
    plan: &QueryPlan,
    text: &[u8],
    transform: &FieldTransform,
    scheme: ScoreScheme,
    evaluator: &dyn PlanEvaluator,
    scratch: &mut MatcherScratch,
    tokens: &mut Vec<TokenSpan>,
    ranges: &mut Vec<(usize, usize)>,
) -> Option<TermMatch> {
    let ctx = NthEvalCtx {
        plan,
        text,
        scheme,
        evaluator,
    };
    eval_nth_impl::<false>(&ctx, transform, scratch, tokens, ranges).map(|(tr, min_end)| {
        TermMatch {
            score: tr.score,
            begin: tr.begin.min(u32::MAX as usize) as u32,
            end: tr.end.min(u32::MAX as usize) as u32,
            min_end: min_end.min(u32::MAX as usize) as u32,
        }
    })
}

/// Evaluates `plan` against precomputed `--nth` field slices `(lo, hi)` in `text` without
/// re-tokenizing (used by `ChunkProjection`'s `NthIndex::Multi`).
pub fn eval_plan_on_precomputed_ranges(
    plan: &QueryPlan,
    text: &[u8],
    ranges: &[(u32, u32)],
    scheme: ScoreScheme,
    evaluator: &dyn PlanEvaluator,
    scratch: &mut MatcherScratch,
    ranges_buf: &mut Vec<(usize, usize)>,
) -> Option<TermMatch> {
    ranges_buf.clear();
    ranges_buf.extend(ranges.iter().map(|&(lo, hi)| (lo as usize, hi as usize)));
    let ctx = NthEvalCtx {
        plan,
        text,
        scheme,
        evaluator,
    };
    eval_nth_ranges_impl::<false>(&ctx, ranges_buf, scratch).map(|(tr, min_end)| TermMatch {
        score: tr.score,
        begin: tr.begin.min(u32::MAX as usize) as u32,
        end: tr.end.min(u32::MAX as usize) as u32,
        min_end: min_end.min(u32::MAX as usize) as u32,
    })
}

/// Evaluates `plan` against the `--nth` field slices of `text` and collects sorted, deduplicated
/// byte positions in `text` for TUI match highlighting.
#[allow(clippy::too_many_arguments)]
pub fn trace_plan_on_nth(
    plan: &QueryPlan,
    text: &[u8],
    transform: &FieldTransform,
    scheme: ScoreScheme,
    evaluator: &dyn PlanEvaluator,
    scratch: &mut MatcherScratch,
    tokens: &mut Vec<TokenSpan>,
    ranges: &mut Vec<(usize, usize)>,
) -> Option<MatchTrace> {
    let ctx = NthEvalCtx {
        plan,
        text,
        scheme,
        evaluator,
    };
    eval_nth_impl::<true>(&ctx, transform, scratch, tokens, ranges).map(|(tr, _)| tr)
}
