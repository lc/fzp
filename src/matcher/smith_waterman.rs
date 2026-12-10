//! `fzf` V2 Smith-Waterman evaluator (`FzfV2Evaluator`) implementing `PlanEvaluator`.
//!
//! Coordinates ASCII and Unicode term matchers, Smith-ordered single-phase and two-phase
//! multi-clause evaluation, vertical SIMD batching, and exact highlight position tracing.

use crate::domain::{MatchTrace, QueryPlan, ScoreScheme, Term, TermKind, TermMatch};
use crate::matcher::query::{compute_conjunctive_eval_order, compute_conjunctive_eval_order_vec};
use crate::matcher::simd;
use crate::ports::{MatcherScratch, PlanEvaluator};

use super::dp_ascii::fuzzy_match_v2_ascii;
use super::dp_unicode::match_term_unicode;
use super::exact::{
    equal_match_ascii, exact_match_ascii, prefix_match_ascii, suffix_match_ascii, term_exists_ascii,
};

pub use super::scoring::{
    compute_pathname_len, BONUS_BOUNDARY, BONUS_CAMEL_123, BONUS_CONSECUTIVE,
    BONUS_FIRST_CHAR_MULTIPLIER, BONUS_NON_WORD, SCORE_GAP_EXTENSION, SCORE_GAP_START, SCORE_MATCH,
};

/// ASCII-only term dispatcher (caller guarantees `term.is_ascii && is_all_ascii(text)`).
#[allow(clippy::too_many_arguments)]
#[inline]
pub(super) fn match_term_ascii_inner(
    term: &Term,
    text: &[u8],
    scheme: ScoreScheme,
    forward: bool,
    needs_span: bool,
    scratch: &mut MatcherScratch,
    out_positions: Option<&mut Vec<usize>>,
) -> Option<TermMatch> {
    match term.kind {
        TermKind::Fuzzy => fuzzy_match_v2_ascii(
            term,
            text,
            scheme,
            forward,
            needs_span,
            scratch,
            out_positions,
        ),
        TermKind::Exact => exact_match_ascii(term, text, scheme, out_positions),
        TermKind::Prefix => prefix_match_ascii(term, text, scheme, out_positions),
        TermKind::Suffix => suffix_match_ascii(term, text, scheme, out_positions),
        TermKind::Equal => equal_match_ascii(term, text, scheme, out_positions),
    }
}

/// Evaluates a single term using a caller-supplied `is_ascii_hint` to avoid rescanning `text`.
#[allow(clippy::too_many_arguments)]
#[inline]
fn match_term_hint(
    term: &Term,
    text: &[u8],
    scheme: ScoreScheme,
    literal: bool,
    forward: bool,
    is_ascii_hint: bool,
    needs_span: bool,
    scratch: &mut MatcherScratch,
    out_positions: Option<&mut Vec<usize>>,
) -> Option<TermMatch> {
    if term.is_ascii && is_ascii_hint {
        match_term_ascii_inner(
            term,
            text,
            scheme,
            forward,
            needs_span,
            scratch,
            out_positions,
        )
    } else {
        match_term_unicode(term, text, scheme, literal, forward, scratch, out_positions)
    }
}

/// Single-phase Smith-ordered clause evaluation with boolean negation and one ASCII check per line.
#[inline]
fn eval_plan_single_phase(
    plan: &QueryPlan,
    order: &[usize],
    text: &[u8],
    scheme: ScoreScheme,
    is_ascii_hint: bool,
    needs_span: bool,
    scratch: &mut MatcherScratch,
) -> Option<TermMatch> {
    let mut total_score: i32 = 0;
    let mut min_begin: u32 = u32::MAX;
    let mut max_end: u32 = 0;
    let mut any_positive = false;

    for &ci in order {
        let clause = &plan.clauses[ci];
        let mut clause_matched = false;
        // `fzf` OR semantics: evaluate left-to-right and short-circuit on the first match.
        for term in &clause.terms {
            if term.inverse {
                let exists = if is_ascii_hint && term.is_ascii {
                    term_exists_ascii(term, text)
                } else {
                    match_term_unicode(
                        term,
                        text,
                        scheme,
                        plan.literal,
                        plan.forward,
                        scratch,
                        None,
                    )
                    .is_some()
                };
                if !exists {
                    clause_matched = true;
                    break;
                }
            } else if let Some(tm) = match_term_hint(
                term,
                text,
                scheme,
                plan.literal,
                plan.forward,
                is_ascii_hint,
                needs_span,
                scratch,
                None,
            ) {
                total_score = total_score.saturating_add(tm.score);
                if needs_span {
                    if tm.begin < min_begin {
                        min_begin = tm.begin;
                    }
                    if tm.end > max_end {
                        max_end = tm.end;
                    }
                }
                any_positive = true;
                clause_matched = true;
                break;
            }
        }
        if !clause_matched {
            return None;
        }
    }

    Some(TermMatch {
        score: total_score,
        begin: if any_positive && needs_span { min_begin } else { 0 },
        end: if any_positive && needs_span { max_end } else { 0 },
    })
}

/// `fzf` V2 Smith-Waterman evaluator implementing `PlanEvaluator`.
#[derive(Debug, Default, Clone, Copy)]
pub struct FzfV2Evaluator;

impl FzfV2Evaluator {
    /// Unified term matcher supporting fast scoring (`out_positions = None`)
    /// and exact position traceback (`out_positions = Some(...)`).
    #[inline]
    pub fn match_term_inner(
        &self,
        term: &Term,
        text: &[u8],
        scheme: ScoreScheme,
        literal: bool,
        scratch: &mut MatcherScratch,
        out_positions: Option<&mut Vec<usize>>,
    ) -> Option<TermMatch> {
        self.match_term_dir(term, text, scheme, literal, true, scratch, out_positions)
    }

    #[allow(clippy::too_many_arguments)]
    #[inline]
    pub fn match_term_dir(
        &self,
        term: &Term,
        text: &[u8],
        scheme: ScoreScheme,
        literal: bool,
        forward: bool,
        scratch: &mut MatcherScratch,
        out_positions: Option<&mut Vec<usize>>,
    ) -> Option<TermMatch> {
        let is_ascii = term.is_ascii && simd::is_all_ascii(text);
        match_term_hint(
            term,
            text,
            scheme,
            literal,
            forward,
            is_ascii,
            true,
            scratch,
            out_positions,
        )
    }

    /// Evaluates a full `QueryPlan` against `text`, returning combined `(score, begin, end)`.
    #[inline]
    pub fn eval_plan_with_begin_end(
        &self,
        plan: &QueryPlan,
        text: &[u8],
        scheme: ScoreScheme,
        scratch: &mut MatcherScratch,
    ) -> Option<TermMatch> {
        self.eval_plan(plan, text, scheme, scratch)
    }
}

impl PlanEvaluator for FzfV2Evaluator {
    #[inline]
    fn match_term(
        &self,
        term: &Term,
        text: &[u8],
        scheme: ScoreScheme,
        literal: bool,
        scratch: &mut MatcherScratch,
    ) -> Option<TermMatch> {
        self.match_term_inner(term, text, scheme, literal, scratch, None)
    }

    #[inline]
    fn eval_plan(
        &self,
        plan: &QueryPlan,
        text: &[u8],
        scheme: ScoreScheme,
        scratch: &mut MatcherScratch,
    ) -> Option<TermMatch> {
        if plan.clauses.is_empty() {
            return Some(TermMatch {
                score: 0,
                begin: 0,
                end: 0,
            });
        }
        // Check `is_all_ascii` once per line (skip when the sole term is non-ASCII).
        if plan.clauses.len() == 1
            && plan.clauses[0].terms.len() == 1
            && !plan.clauses[0].terms[0].is_ascii
        {
            return self.eval_plan_hint(plan, text, scheme, false, true, scratch);
        }
        let is_ascii = simd::is_all_ascii(text);
        self.eval_plan_hint(plan, text, scheme, is_ascii, true, scratch)
    }

    #[inline]
    fn eval_plan_hint(
        &self,
        plan: &QueryPlan,
        text: &[u8],
        scheme: ScoreScheme,
        is_ascii_hint: bool,
        needs_span: bool,
        scratch: &mut MatcherScratch,
    ) -> Option<TermMatch> {
        let nc = plan.clauses.len();
        if nc == 0 {
            return Some(TermMatch {
                score: 0,
                begin: 0,
                end: 0,
            });
        }

        if nc == 1 {
            let clause = &plan.clauses[0];
            if clause.terms.len() == 1 {
                let term = &clause.terms[0];
                if !term.inverse {
                    return match_term_hint(
                        term,
                        text,
                        scheme,
                        plan.literal,
                        plan.forward,
                        is_ascii_hint,
                        needs_span,
                        scratch,
                        None,
                    );
                }
                let exists = if is_ascii_hint && term.is_ascii {
                    term_exists_ascii(term, text)
                } else {
                    match_term_unicode(
                        term,
                        text,
                        scheme,
                        plan.literal,
                        plan.forward,
                        scratch,
                        None,
                    )
                    .is_some()
                };
                return if !exists {
                    Some(TermMatch {
                        score: 0,
                        begin: 0,
                        end: 0,
                    })
                } else {
                    None
                };
            }
            let order_one = [0usize];
            return eval_plan_single_phase(
                plan,
                &order_one,
                text,
                scheme,
                is_ascii_hint,
                needs_span,
                scratch,
            );
        }

        if nc > 16 {
            let order_vec = compute_conjunctive_eval_order_vec(plan);
            return eval_plan_single_phase(
                plan,
                &order_vec,
                text,
                scheme,
                is_ascii_hint,
                needs_span,
                scratch,
            );
        }

        let (order_arr, _) = compute_conjunctive_eval_order(plan);
        let order = &order_arr[..nc];

        // Engage two-phase existence prefiltering only when `2 <= nc <= 16`, text and all terms
        // are ASCII, and at least one positive `m >= 2` Fuzzy or Exact term exists. Single-char
        // or anchored-only queries stay on single-phase evaluation to avoid redundant rescans.
        let use_two_phase = is_ascii_hint
            && plan
                .clauses
                .iter()
                .all(|c| c.terms.iter().all(|t| t.is_ascii))
            && plan.clauses.iter().any(|c| {
                c.terms.iter().any(|t| {
                    !t.inverse
                        && matches!(t.kind, TermKind::Fuzzy | TermKind::Exact)
                        && t.raw_pattern.len() >= 2
                })
            });

        if !use_two_phase {
            return eval_plan_single_phase(
                plan,
                order,
                text,
                scheme,
                is_ascii_hint,
                needs_span,
                scratch,
            );
        }

        // Phase 1: O(n) existence prefilter in Smith's Rule order so rejected lines run zero DP.
        // Fuse the last single-positive clause into Phase 2 so it verifies and scores in one pass.
        let mut winners = [0usize; 16];
        let last_pos = nc - 1;
        let last_ci = order[last_pos];
        let last_is_single_pos = plan.clauses[last_ci].terms.len() == 1
            && !plan.clauses[last_ci].terms[0].inverse;
        let phase1_limit = if last_is_single_pos { last_pos } else { nc };

        for &ci in &order[..phase1_limit] {
            let clause = &plan.clauses[ci];
            if clause.terms.len() == 1 {
                let t = &clause.terms[0];
                if term_exists_ascii(t, text) == t.inverse {
                    return None;
                }
                winners[ci] = 0;
            } else {
                // Left-to-right OR short-circuiting with `usize` index (unbounded branch count).
                let mut found_idx = usize::MAX;
                for (ti, t) in clause.terms.iter().enumerate() {
                    if term_exists_ascii(t, text) != t.inverse {
                        found_idx = ti;
                        break;
                    }
                }
                if found_idx == usize::MAX {
                    return None;
                }
                winners[ci] = found_idx;
            }
        }

        let mut total_score: i32 = 0;
        let mut min_begin: u32 = u32::MAX;
        let mut max_end: u32 = 0;
        let mut any_positive = false;

        if last_is_single_pos {
            let t = &plan.clauses[last_ci].terms[0];
            let tm = match_term_ascii_inner(
                t,
                text,
                scheme,
                plan.forward,
                needs_span,
                scratch,
                None,
            )?;
            total_score = tm.score;
            if needs_span {
                min_begin = tm.begin;
                max_end = tm.end;
            }
            any_positive = true;
        }

        for &ci in &order[..phase1_limit] {
            let t = &plan.clauses[ci].terms[winners[ci]];
            if t.inverse {
                continue;
            }
            let tm = match_term_ascii_inner(
                t,
                text,
                scheme,
                plan.forward,
                needs_span,
                scratch,
                None,
            )?;
            total_score = total_score.saturating_add(tm.score);
            if needs_span {
                if tm.begin < min_begin {
                    min_begin = tm.begin;
                }
                if tm.end > max_end {
                    max_end = tm.end;
                }
            }
            any_positive = true;
        }

        Some(TermMatch {
            score: total_score,
            begin: if any_positive && needs_span { min_begin } else { 0 },
            end: if any_positive && needs_span { max_end } else { 0 },
        })
    }

    #[inline]
    fn eval_lines_batch(
        &self,
        plan: &QueryPlan,
        slab: &[u8],
        lines: &[(u32, u32, bool)],
        scheme: ScoreScheme,
        needs_span: bool,
        scratch: &mut MatcherScratch,
        out: &mut Vec<(usize, TermMatch)>,
    ) {
        super::neon_batch::eval_lines_batch_impl(
            self, plan, slab, lines, scheme, needs_span, scratch, out,
        );
    }

    fn eval_plan_trace(
        &self,
        plan: &QueryPlan,
        text: &[u8],
        scheme: ScoreScheme,
        scratch: &mut MatcherScratch,
    ) -> Option<MatchTrace> {
        if plan.clauses.is_empty() {
            return Some(MatchTrace {
                score: 0,
                begin: 0,
                end: 0,
                positions: Vec::new(),
            });
        }

        let mut total_score: i32 = 0;
        let mut min_begin: usize = usize::MAX;
        let mut max_end: usize = 0;
        let mut any_positive = false;
        let mut positions = Vec::new();

        for clause in &plan.clauses {
            let mut clause_matched = false;
            for term in &clause.terms {
                if term.inverse {
                    if self
                        .match_term_dir(
                            term,
                            text,
                            scheme,
                            plan.literal,
                            plan.forward,
                            scratch,
                            None,
                        )
                        .is_none()
                    {
                        clause_matched = true;
                        break;
                    }
                } else {
                    let prev_len = positions.len();
                    if let Some(tm) = self.match_term_dir(
                        term,
                        text,
                        scheme,
                        plan.literal,
                        plan.forward,
                        scratch,
                        Some(&mut positions),
                    ) {
                        total_score = total_score.saturating_add(tm.score);
                        let b = tm.begin as usize;
                        let e = tm.end as usize;
                        if b < min_begin {
                            min_begin = b;
                        }
                        if e > max_end {
                            max_end = e;
                        }
                        any_positive = true;
                        clause_matched = true;
                        break;
                    } else {
                        positions.truncate(prev_len);
                    }
                }
            }
            if !clause_matched {
                return None;
            }
        }

        positions.sort_unstable();
        positions.dedup();

        Some(MatchTrace {
            score: total_score,
            begin: if any_positive { min_begin } else { 0 },
            end: if any_positive { max_end } else { 0 },
            positions,
        })
    }
}

#[cfg(test)]
#[path = "smith_waterman_tests.rs"]
mod tests;
