//! `fzf` extended-search query compiler and formal monotonicity (`RefinementRelation`) prover.

use crate::domain::{
    CaseMode, OrClause, QueryPlan, RefinementRelation, SearchConfig, Term, TermKind,
};
use crate::matcher::simd;
use crate::matcher::unicode::{case_fold_char, lowercase_char, normalize_rune};
use crate::ports::QueryCompiler;

/// Compiles `fzf` extended-search query strings into CNF `QueryPlan`s and proves
/// set-inclusion refinement relations across all possible corpora.
#[derive(Debug, Default, Clone, Copy)]
pub struct FzfQueryCompiler;

impl FzfQueryCompiler {
    /// Picks the index of the heuristically rarest ASCII byte in `pattern`
    /// for fast SIMD pre-rejection (lower weight = rarer in typical file paths/text).
    /// Respects `case_sensitive` uppercase characters (weight 5).
    fn pick_rarest_idx(pattern: &[u8], case_sensitive: bool) -> usize {
        if pattern.is_empty() {
            return 0;
        }
        let mut best_idx = 0usize;
        let mut best_weight = u8::MAX;
        for (i, &b) in pattern.iter().enumerate() {
            let w = byte_rarity_weight(b, case_sensitive);
            if w < best_weight {
                best_weight = w;
                best_idx = i;
            }
        }
        best_idx
    }

    fn build_term(s: &str, kind: TermKind, inverse: bool, config: &SearchConfig) -> Option<Term> {
        if s.is_empty() {
            return None;
        }
        let case_sensitive = match config.case_mode {
            CaseMode::Respect => true,
            CaseMode::Ignore => false,
            CaseMode::Smart => s.chars().any(|c| c.is_uppercase()),
        };
        let raw_pattern = s.as_bytes().to_vec();
        let is_ascii = simd::is_all_ascii(&raw_pattern);
        let lower_pattern: Vec<u8> = raw_pattern
            .iter()
            .map(|&b| b.to_ascii_lowercase())
            .collect();
        // Asymmetric Unicode normalization (`fzf 0.70.0`): pattern characters are only
        // case-folded, never accent-folded, so `'á'` does not match `'a'` or `'à'`.
        let norm_chars: Vec<char> = s
            .chars()
            .map(|c| case_fold_char(c, case_sensitive))
            .collect();
        let rarest_pat = if case_sensitive {
            &raw_pattern
        } else {
            &lower_pattern
        };
        let rarest_idx = Self::pick_rarest_idx(rarest_pat, case_sensitive);

        Some(Term {
            kind,
            inverse,
            case_sensitive,
            raw_pattern,
            lower_pattern,
            norm_chars,
            is_ascii,
            rarest_idx,
        })
    }

    fn parse_extended_token(token: &str, config: &SearchConfig) -> Option<Term> {
        let mut s = token;
        if s.is_empty() {
            return None;
        }

        let mut inverse = false;
        let mut exact = config.exact_default;

        if let Some(rest) = s.strip_prefix('!') {
            inverse = true;
            // In `fzf`, negated terms perform exact match by default (and `!'` toggles to fuzzy).
            exact = true;
            s = rest;
            if s.is_empty() {
                return None;
            }
        }

        let mut suffix = false;
        if s != "$" && s.ends_with('$') {
            suffix = true;
            s = &s[..s.len() - 1];
        }

        // `'word'` / `!'word'` exact word-boundary match (takes precedence even under `-e`).
        if s.len() > 2 && s.starts_with('\'') && s.ends_with('\'') {
            let inner = &s[1..s.len() - 1];
            return Self::build_term(inner, TermKind::ExactBoundary, inverse, config);
        }

        if let Some(rest) = s.strip_prefix('\'') {
            exact = !exact;
            s = rest;
            if s.is_empty() {
                return None;
            }
            let kind = if exact {
                TermKind::Exact
            } else {
                TermKind::Fuzzy
            };
            return Self::build_term(s, kind, inverse, config);
        }

        let mut prefix = false;
        if let Some(rest) = s.strip_prefix('^') {
            prefix = true;
            s = rest;
        }

        if s.is_empty() {
            return None;
        }

        let kind = match (prefix, suffix) {
            (true, true) => TermKind::Equal,
            (true, false) => TermKind::Prefix,
            (false, true) => TermKind::Suffix,
            (false, false) => {
                if exact {
                    TermKind::Exact
                } else {
                    TermKind::Fuzzy
                }
            }
        };

        Self::build_term(s, kind, inverse, config)
    }
}

/// Heuristic byte rarity ranking for file paths & source code (smaller = rarer = stronger filter).
///
/// Respects case-sensitive uppercase bytes (`5`), ultra-rare letters `z/q/x/j` (`10`),
/// rare symbols (`15`), digits (`25`), `k/v/w` (`30`), extension dot `.` (`45`),
/// and common path/English letters (`55..=90`).
#[inline]
pub const fn byte_rarity_weight(b: u8, case_sensitive: bool) -> u8 {
    if case_sensitive && b.is_ascii_uppercase() {
        return 5;
    }
    let lo = b.to_ascii_lowercase();
    match lo {
        b'z' | b'q' | b'x' | b'j' => 10,
        b'0'..=b'9' => 25,
        b'k' | b'v' | b'w' => 30,
        b'.' => 45,
        b'b' | b'f' | b'g' | b'h' | b'm' | b'p' | b'y' => 55,
        b'c' | b'd' | b'l' | b'u' | b'_' | b'-' | b' ' => 75,
        b'a' | b'e' | b'i' | b'n' | b'o' | b'r' | b's' | b't' | b'/' => 90,
        // Rare punctuation & symbols
        _ => 15,
    }
}

/// Returns `true` iff `b` is rare enough (`byte_rarity_weight <= 30`) to justify an extra
/// rarest-byte SIMD precheck before the forward subsequence scan.
#[inline]
pub const fn is_ultra_rare_byte(b: u8, case_sensitive: bool) -> bool {
    byte_rarity_weight(b, case_sensitive) <= 30
}

/// Smith's Rule priority key `cost / (1 - p_pass)` for ordering top-level conjunctive `OrClause`s.
/// Smaller key = evaluate EARLIER. Never reorders terms inside an `OrClause`.
#[inline]
fn clause_smith_key(clause: &OrClause) -> (u8, u16, u16) {
    if clause.terms.len() != 1 {
        let all_anchored = clause.terms.iter().all(|t| {
            matches!(
                t.kind,
                TermKind::Prefix | TermKind::Suffix | TermKind::Equal
            )
        });
        let tier = if all_anchored { 2 } else { 7 };
        return (tier, clause.terms.len().min(u16::MAX as usize) as u16, 0);
    }
    let t = &clause.terms[0];
    let pat = if t.case_sensitive {
        &t.raw_pattern
    } else {
        &t.lower_pattern
    };
    let m = pat.len().min(1000) as u16;
    let rarest_w = if t.rarest_idx < pat.len() {
        byte_rarity_weight(pat[t.rarest_idx], t.case_sensitive) as u16
    } else {
        100
    };
    match (t.inverse, t.kind) {
        // Tier 0: O(1) positive Equal
        (false, TermKind::Equal) => (0, 0, 0),
        // Tier 1: O(m) positive Prefix / Suffix (longer & rarer first)
        (false, TermKind::Prefix | TermKind::Suffix) => (1, 1000 - m, rarest_w),
        // Tier 2: O(m) negated anchored checks (shorter rejects more)
        (true, TermKind::Prefix | TermKind::Suffix | TermKind::Equal) => (2, m, 0),
        // Tier 3: positive Exact / ExactBoundary (SIMD find_subslice; rarer & longer first)
        (false, TermKind::Exact | TermKind::ExactBoundary) => (3, rarest_w, 1000 - m),
        // Tier 4: negated Exact / ExactBoundary (`!test`, `!'test'`): shorter rejects more.
        (true, TermKind::Exact | TermKind::ExactBoundary) => (4, m, 100 - rarest_w.min(100)),
        // Tier 5: positive Fuzzy: rarer byte, case-sensitive, longer pattern first.
        (false, TermKind::Fuzzy) => {
            let cs_bonus = if t.case_sensitive { 0 } else { 15 };
            (5, rarest_w + cs_bonus, 1000 - m)
        }
        // Tier 6: negated Fuzzy (`!'foo`): shorter rejects more.
        (true, TermKind::Fuzzy) => (6, m, 0),
    }
}

/// Computes a stack-allocated Smith's Rule evaluation permutation over top-level conjunctive
/// `OrClause`s for plans with up to 16 clauses (zero heap allocation).
///
/// Returns `(order, len)` where `len = plan.clauses.len().min(16)` and `order[..len]` holds
/// the clause indices in priority order (stable on ties). Never reorders terms inside any `OrClause`.
/// For plans with `plan.clauses.len() > 16`, use [`compute_conjunctive_eval_order_vec`].
#[inline]
pub fn compute_conjunctive_eval_order(plan: &QueryPlan) -> ([usize; 16], usize) {
    let mut order = [0usize; 16];
    let nc = plan.clauses.len().min(16);
    if nc <= 1 {
        return (order, nc);
    }

    let mut keys = [(0u8, 0u16, 0u16); 16];
    let mut i = 0usize;
    while i < nc {
        order[i] = i;
        keys[i] = clause_smith_key(&plan.clauses[i]);
        i += 1;
    }

    // Stable insertion sort on `<= 16` elements (zero heap allocation).
    let mut j = 1usize;
    while j < nc {
        let cur_idx = order[j];
        let cur_key = keys[j];
        let mut k = j;
        while k > 0 && cur_key < keys[k - 1] {
            order[k] = order[k - 1];
            keys[k] = keys[k - 1];
            k -= 1;
        }
        order[k] = cur_idx;
        keys[k] = cur_key;
        j += 1;
    }

    (order, nc)
}

/// Computes a Smith's Rule evaluation permutation over top-level conjunctive `OrClause`s
/// for plans of arbitrary size (including `plan.clauses.len() > 16`).
/// Never reorders terms inside any `OrClause`.
pub fn compute_conjunctive_eval_order_vec(plan: &QueryPlan) -> Vec<usize> {
    let mut order: Vec<usize> = (0..plan.clauses.len()).collect();
    order.sort_by_key(|&idx| (clause_smith_key(&plan.clauses[idx]), idx));
    order
}

/// Tokenizes `query` splitting on unescaped ASCII spaces `' '`, unescaping `\ ` to literal `' '`.
/// Returns `(token_string, is_standalone_pipe)` pairs.
fn tokenize_extended(query: &str) -> Vec<(String, bool)> {
    let mut tokens = Vec::new();
    let bytes = query.as_bytes();
    let n = bytes.len();
    let mut i = 0;

    while i < n {
        while i < n && bytes[i] == b' ' {
            i += 1;
        }
        if i >= n {
            break;
        }

        let start = i;
        let mut had_escape = false;
        let mut tok = String::new();

        while i < n {
            if bytes[i] == b'\\' && i + 1 < n && bytes[i + 1] == b' ' {
                had_escape = true;
                tok.push(' ');
                i += 2;
            } else if bytes[i] == b' ' {
                break;
            } else {
                let ch = query[i..].chars().next().unwrap();
                tok.push(ch);
                i += ch.len_utf8();
            }
        }

        let is_pipe = !had_escape && tok == "|" && (i - start == 1);
        tokens.push((tok, is_pipe));
    }

    tokens
}

impl QueryCompiler for FzfQueryCompiler {
    fn compile(&self, query: &str, config: &SearchConfig) -> QueryPlan {
        let forward = config.is_forward();
        if query.is_empty() {
            return QueryPlan {
                clauses: Vec::new(),
                literal: config.literal,
                forward,
            };
        }

        if !config.extended {
            let kind = if config.exact_default {
                TermKind::Exact
            } else {
                TermKind::Fuzzy
            };
            let mut clauses = Vec::new();
            if let Some(term) = Self::build_term(query, kind, false, config) {
                clauses.push(OrClause { terms: vec![term] });
            }
            return QueryPlan {
                clauses,
                literal: config.literal,
                forward,
            };
        }

        let tokens = tokenize_extended(query);
        if tokens.is_empty() {
            return QueryPlan {
                clauses: Vec::new(),
                literal: config.literal,
                forward,
            };
        }

        let mut clauses: Vec<OrClause> = Vec::new();
        let mut join_or = false;
        let mut prev_was_or_pipe = false;

        for (tok, is_pipe) in tokens {
            // A standalone `|` acts as an OR operator only when it follows at least one compiled
            // clause and does not immediately follow another OR `|`. Leading `|` and consecutive
            // `|` (e.g. `| |`, `| foo`, `foo | | bar`) are compiled as literal `|` terms, while
            // empty modifiers such as bare `!` between `|` and a term keep `join_or` active.
            if is_pipe && !clauses.is_empty() && !prev_was_or_pipe {
                join_or = true;
                prev_was_or_pipe = true;
                continue;
            }
            prev_was_or_pipe = false;

            let parsed = if is_pipe {
                let kind = if config.exact_default {
                    TermKind::Exact
                } else {
                    TermKind::Fuzzy
                };
                Self::build_term("|", kind, false, config)
            } else {
                Self::parse_extended_token(&tok, config)
            };

            if let Some(term) = parsed {
                if join_or {
                    if let Some(last) = clauses.last_mut() {
                        last.terms.push(term);
                    } else {
                        clauses.push(OrClause { terms: vec![term] });
                    }
                    join_or = false;
                } else {
                    clauses.push(OrClause { terms: vec![term] });
                }
            }
        }

        QueryPlan {
            clauses,
            literal: config.literal,
            forward,
        }
    }

    fn refinement_relation(&self, prev: &QueryPlan, next: &QueryPlan) -> RefinementRelation {
        if prev == next || (prev.clauses.is_empty() && next.clauses.is_empty()) {
            return RefinementRelation::Equivalent;
        }
        if prev.literal != next.literal {
            return RefinementRelation::General;
        }
        if prev.clauses.is_empty() {
            return RefinementRelation::StrictRefinement;
        }
        if next.clauses.is_empty() {
            return RefinementRelation::General;
        }
        // Interactive mode skips rescoring on `Equivalent`, so only return `Equivalent` when
        // scores and spans are guaranteed identical on every input (same `forward`, `literal`,
        // and multiset of top-level clauses preserving each OR clause's internal order).
        if prev.forward == next.forward && clauses_same_multiset(&prev.clauses, &next.clauses) {
            return RefinementRelation::Equivalent;
        }

        if plan_implies(next, prev) {
            RefinementRelation::StrictRefinement
        } else {
            RefinementRelation::General
        }
    }
}

/// Checks whether two CNF clause lists are equal as multisets, preserving each `OrClause`'s
/// internal term order and multiplicity.
fn clauses_same_multiset(a: &[OrClause], b: &[OrClause]) -> bool {
    if a.len() != b.len() {
        return false;
    }
    if a == b {
        return true;
    }
    let mut matched = vec![false; b.len()];
    for ca in a {
        let Some(pos) = b
            .iter()
            .enumerate()
            .position(|(j, cb)| !matched[j] && ca == cb)
        else {
            return false;
        };
        matched[pos] = true;
    }
    true
}

/// Returns `true` if `a => b` (every string matching CNF plan `a` must match CNF plan `b`).
///
/// Soundness: for every clause `C` in `b`, there must exist a clause `D` in `a` such that `D => C`.
fn plan_implies(a: &QueryPlan, b: &QueryPlan) -> bool {
    if b.clauses.is_empty() {
        return true;
    }
    if a.clauses.is_empty() {
        return false;
    }
    debug_assert_eq!(a.literal, b.literal);
    let literal = a.literal;
    b.clauses
        .iter()
        .all(|cb| a.clauses.iter().any(|ca| clause_implies(ca, cb, literal)))
}

/// Returns `true` if OR-clause `a` implies OR-clause `b`.
///
/// Soundness: Every disjunct `ta` in `a` must imply at least one disjunct `tb` in `b`.
fn clause_implies(a: &OrClause, b: &OrClause, literal: bool) -> bool {
    if a.terms.is_empty() {
        return false;
    }
    a.terms
        .iter()
        .all(|ta| b.terms.iter().any(|tb| term_implies(ta, tb, literal)))
}

/// Returns `true` if atomic term `a` implies atomic term `b` for EVERY possible input string.
fn term_implies(a: &Term, b: &Term, literal: bool) -> bool {
    match (a.inverse, b.inverse) {
        (false, false) => pos_term_implies(a, b, literal),
        // Contrapositive: `!a => !b` iff `b => a`.
        // Example: `!a => !ab` because `ab => a`, while `!ab` does not imply `!a`.
        (true, true) => pos_term_implies(b, a, literal),
        // Cannot prove positive implies negative or vice versa over arbitrary strings.
        _ => false,
    }
}

/// Returns `true` iff every text character matching `ca` (under `a_cs`, `literal`) also matches
/// `cb` (under `b_cs`, `literal`), assuming `!(b_cs && !a_cs)`.
///
/// Sound under asymmetric normalization: a non-ASCII pattern char `ca` only matches itself
/// (up to case), so it implies an ASCII `cb` iff `normalize_rune(ca_eff) == cb`, whereas an
/// ASCII `ca` never implies a non-ASCII `cb`.
#[inline]
fn pattern_char_implies(ca: char, a_cs: bool, cb: char, b_cs: bool, literal: bool) -> bool {
    let ca_eff = if !b_cs && a_cs {
        lowercase_char(ca)
    } else {
        ca
    };
    if ca_eff == cb {
        return true;
    }
    !literal && cb.is_ascii() && !ca.is_ascii() && normalize_rune(ca_eff) == cb
}

/// Returns `true` if positive predicate of `a` implies positive predicate of `b`
/// (assuming both plans share the same `literal` setting).
fn pos_term_implies(a: &Term, b: &Term, literal: bool) -> bool {
    // If `b` is case-sensitive, `a` MUST also be case-sensitive (otherwise `a` accepts wrong case).
    if b.case_sensitive && !a.case_sensitive {
        return false;
    }

    let pa: &[char] = &a.norm_chars;
    let pb: &[char] = &b.norm_chars;
    if pb.is_empty() {
        return true;
    }
    if pa.len() < pb.len() {
        return false;
    }

    let char_imp = |ca: char, cb: char| {
        pattern_char_implies(ca, a.case_sensitive, cb, b.case_sensitive, literal)
    };

    let pa_starts_ws = pa.first().is_some_and(|c| c.is_whitespace());
    let pb_starts_ws = pb.first().is_some_and(|c| c.is_whitespace());
    let pa_ends_ws = pa.last().is_some_and(|c| c.is_whitespace());
    let pb_ends_ws = pb.last().is_some_and(|c| c.is_whitespace());

    match b.kind {
        TermKind::Fuzzy => is_char_subsequence(pa, pb, char_imp),
        TermKind::Exact => {
            matches!(
                a.kind,
                TermKind::Exact
                    | TermKind::ExactBoundary
                    | TermKind::Prefix
                    | TermKind::Suffix
                    | TermKind::Equal
            ) && is_char_subslice(pa, pb, char_imp)
        }
        TermKind::ExactBoundary => {
            matches!(a.kind, TermKind::ExactBoundary | TermKind::Equal)
                && pa.len() == pb.len()
                && chars_imply_slice(pa, pb, char_imp)
        }
        TermKind::Prefix => {
            matches!(a.kind, TermKind::Prefix | TermKind::Equal)
                && pa_starts_ws == pb_starts_ws
                && chars_imply_slice(&pa[..pb.len()], pb, char_imp)
        }
        TermKind::Suffix => {
            matches!(a.kind, TermKind::Suffix | TermKind::Equal)
                && pa_ends_ws == pb_ends_ws
                && chars_imply_slice(&pa[pa.len() - pb.len()..], pb, char_imp)
        }
        TermKind::Equal => {
            a.kind == TermKind::Equal
                && pa_starts_ws == pb_starts_ws
                && pa_ends_ws == pb_ends_ws
                && pa.len() == pb.len()
                && chars_imply_slice(pa, pb, char_imp)
        }
    }
}

#[inline]
fn chars_imply_slice(a: &[char], b: &[char], char_imp: impl Fn(char, char) -> bool) -> bool {
    a.len() == b.len() && a.iter().zip(b.iter()).all(|(&ca, &cb)| char_imp(ca, cb))
}

#[inline]
fn is_char_subsequence(
    haystack: &[char],
    needle: &[char],
    char_imp: impl Fn(char, char) -> bool,
) -> bool {
    let mut j = 0;
    for &c in haystack {
        if j < needle.len() && char_imp(c, needle[j]) {
            j += 1;
            if j == needle.len() {
                return true;
            }
        }
    }
    j == needle.len()
}

#[inline]
fn is_char_subslice(
    haystack: &[char],
    needle: &[char],
    char_imp: impl Fn(char, char) -> bool,
) -> bool {
    if needle.is_empty() {
        return true;
    }
    if needle.len() > haystack.len() {
        return false;
    }
    haystack.windows(needle.len()).any(|w| {
        w.iter()
            .zip(needle.iter())
            .all(|(&ca, &cb)| char_imp(ca, cb))
    })
}

#[cfg(test)]
#[path = "query_tests.rs"]
mod tests;
