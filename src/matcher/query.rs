//! `fzf` extended-search query compiler and formal monotonicity (`RefinementRelation`) prover.

use crate::domain::{
    CaseMode, OrClause, QueryPlan, RefinementRelation, SearchConfig, Term, TermKind,
};
use crate::matcher::simd;
use crate::matcher::unicode::normalize_char_for_match;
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
        let norm_chars: Vec<char> = s
            .chars()
            .map(|c| normalize_char_for_match(c, case_sensitive, config.literal))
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
        let mut suffix = false;

        if let Some(rest) = s.strip_prefix('^') {
            prefix = true;
            s = rest;
        }

        if prefix && s == "$" {
            // `^$` matches empty/whitespace lines or is skipped when empty in fzf extended mode
            return None;
        }
        if s.len() > 1 && s.ends_with('$') {
            suffix = true;
            s = &s[..s.len() - 1];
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
            matches!(t.kind, TermKind::Prefix | TermKind::Suffix | TermKind::Equal)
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
        // Tier 3: positive Exact (SIMD find_subslice; rarer & longer first)
        (false, TermKind::Exact) => (3, rarest_w, 1000 - m),
        // Tier 4: negated Exact (`!test`, `!d`): by contrapositive, shorter rejects more.
        (true, TermKind::Exact) => (4, m, 100 - rarest_w.min(100)),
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
        // Skip unescaped separator spaces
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
                // Advance one full UTF-8 char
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
                raw_query: String::new(),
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
                raw_query: query.to_string(),
                clauses,
                literal: config.literal,
                forward,
            };
        }

        let tokens = tokenize_extended(query);
        if tokens.is_empty() {
            return QueryPlan {
                raw_query: query.to_string(),
                clauses: Vec::new(),
                literal: config.literal,
                forward,
            };
        }

        // Single standalone `|` matches literal `|` (matching `fzf`).
        if tokens.len() == 1 && tokens[0].1 {
            let kind = if config.exact_default {
                TermKind::Exact
            } else {
                TermKind::Fuzzy
            };
            let mut clauses = Vec::new();
            if let Some(term) = Self::build_term("|", kind, false, config) {
                clauses.push(OrClause { terms: vec![term] });
            }
            return QueryPlan {
                raw_query: query.to_string(),
                clauses,
                literal: config.literal,
                forward,
            };
        }

        let mut clauses: Vec<OrClause> = Vec::new();
        let mut join_or = false;

        for (tok, is_pipe) in tokens {
            if is_pipe {
                // Only join as OR if a preceding clause exists; consecutive/trailing `|` are harmless.
                if !clauses.is_empty() {
                    join_or = true;
                }
                continue;
            }
            if let Some(term) = Self::parse_extended_token(&tok, config) {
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
            raw_query: query.to_string(),
            clauses,
            literal: config.literal,
            forward,
        }
    }

    fn refinement_relation(&self, prev: &QueryPlan, next: &QueryPlan) -> RefinementRelation {
        if prev == next {
            return RefinementRelation::Equivalent;
        }
        if prev.literal != next.literal {
            return RefinementRelation::General;
        }
        if prev.clauses.is_empty() {
            return if next.clauses.is_empty() {
                RefinementRelation::Equivalent
            } else {
                RefinementRelation::StrictRefinement
            };
        }
        if next.clauses.is_empty() {
            return RefinementRelation::General;
        }

        let next_implies_prev = plan_implies(next, prev);
        if !next_implies_prev {
            return RefinementRelation::General;
        }

        if plan_implies(prev, next) {
            RefinementRelation::Equivalent
        } else {
            RefinementRelation::StrictRefinement
        }
    }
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
    b.clauses
        .iter()
        .all(|cb| a.clauses.iter().any(|ca| clause_implies(ca, cb)))
}

/// Returns `true` if OR-clause `a` implies OR-clause `b`.
///
/// Soundness: Every disjunct `ta` in `a` must imply at least one disjunct `tb` in `b`.
fn clause_implies(a: &OrClause, b: &OrClause) -> bool {
    if a.terms.is_empty() {
        return false;
    }
    a.terms
        .iter()
        .all(|ta| b.terms.iter().any(|tb| term_implies(ta, tb)))
}

/// Returns `true` if atomic term `a` implies atomic term `b` for EVERY possible input string.
fn term_implies(a: &Term, b: &Term) -> bool {
    match (a.inverse, b.inverse) {
        (false, false) => pos_term_implies(a, b),
        // Contrapositive: `!a => !b` iff `b => a`.
        // Example: `!a => !ab` because `ab => a`, while `!ab` does not imply `!a`.
        (true, true) => pos_term_implies(b, a),
        // Cannot prove positive implies negative or vice versa over arbitrary strings.
        _ => false,
    }
}

/// Returns `true` if positive predicate of `a` implies positive predicate of `b`
/// (assuming both plans share the same `literal` setting).
fn pos_term_implies(a: &Term, b: &Term) -> bool {
    // If `b` is case-sensitive, `a` MUST also be case-sensitive (otherwise `a` accepts wrong case).
    if b.case_sensitive && !a.case_sensitive {
        return false;
    }

    let pb: &[char] = &b.norm_chars;
    if pb.is_empty() {
        return true;
    }

    // If `b` is case-insensitive and `a` is case-sensitive, lowercase `a.norm_chars` to compare.
    let lowered_a: Vec<char>;
    let pa: &[char] = if !b.case_sensitive && a.case_sensitive {
        lowered_a = a
            .norm_chars
            .iter()
            .map(|&c| {
                if c.is_ascii() {
                    c.to_ascii_lowercase()
                } else {
                    c.to_lowercase().next().unwrap_or(c)
                }
            })
            .collect();
        &lowered_a
    } else {
        &a.norm_chars
    };

    if pa.len() < pb.len() {
        return false;
    }

    let pa_starts_ws = pa.first().is_some_and(|c| c.is_whitespace());
    let pb_starts_ws = pb.first().is_some_and(|c| c.is_whitespace());
    let pa_ends_ws = pa.last().is_some_and(|c| c.is_whitespace());
    let pb_ends_ws = pb.last().is_some_and(|c| c.is_whitespace());

    match b.kind {
        TermKind::Fuzzy => {
            // Any positive term matching `pa` guarantees `pa` appears as a subsequence;
            // if `pb` is a subsequence of `pa`, `pb` must appear as a subsequence of text.
            is_char_subsequence(pa, pb)
        }
        TermKind::Exact => {
            // Exact/Prefix/Suffix/Equal all guarantee contiguous occurrence of `pa`.
            matches!(
                a.kind,
                TermKind::Exact | TermKind::Prefix | TermKind::Suffix | TermKind::Equal
            ) && is_char_subslice(pa, pb)
        }
        TermKind::Prefix => {
            // Prefix/Equal guarantee text starts with `pa` (with matching leading-ws trimming).
            matches!(a.kind, TermKind::Prefix | TermKind::Equal)
                && pa_starts_ws == pb_starts_ws
                && pa.starts_with(pb)
        }
        TermKind::Suffix => {
            // Suffix/Equal guarantee text ends with `pa` (with matching trailing-ws trimming).
            matches!(a.kind, TermKind::Suffix | TermKind::Equal)
                && pa_ends_ws == pb_ends_ws
                && pa.ends_with(pb)
        }
        TermKind::Equal => {
            a.kind == TermKind::Equal
                && pa_starts_ws == pb_starts_ws
                && pa_ends_ws == pb_ends_ws
                && pa == pb
        }
    }
}

#[inline]
fn is_char_subsequence(haystack: &[char], needle: &[char]) -> bool {
    let mut j = 0;
    for &c in haystack {
        if j < needle.len() && c == needle[j] {
            j += 1;
            if j == needle.len() {
                return true;
            }
        }
    }
    j == needle.len()
}

#[inline]
fn is_char_subslice(haystack: &[char], needle: &[char]) -> bool {
    if needle.is_empty() {
        return true;
    }
    if needle.len() > haystack.len() {
        return false;
    }
    haystack.windows(needle.len()).any(|w| w == needle)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn compile(q: &str) -> QueryPlan {
        FzfQueryCompiler.compile(q, &SearchConfig::default())
    }

    #[test]
    fn parses_all_extended_search_constructs() {
        let p = compile("'exact ^pre suf$ ^eq$ !inv !'invf !^invp !invs$ !^inve$ ''lit a\\ b");
        assert_eq!(p.clauses.len(), 11);

        let kinds: Vec<(TermKind, bool, &str)> = p
            .clauses
            .iter()
            .map(|c| {
                let t = &c.terms[0];
                (t.kind, t.inverse, std::str::from_utf8(&t.raw_pattern).unwrap())
            })
            .collect();

        assert_eq!(
            kinds,
            vec![
                (TermKind::Exact, false, "exact"),
                (TermKind::Prefix, false, "pre"),
                (TermKind::Suffix, false, "suf"),
                (TermKind::Equal, false, "eq"),
                (TermKind::Exact, true, "inv"),
                (TermKind::Fuzzy, true, "invf"),
                (TermKind::Prefix, true, "invp"),
                (TermKind::Suffix, true, "invs"),
                (TermKind::Equal, true, "inve"),
                (TermKind::Exact, false, "'lit"),
                (TermKind::Fuzzy, false, "a b"),
            ]
        );
    }

    #[test]
    fn parses_or_clauses_and_pipe_edge_cases() {
        let p = compile("^core go$ | rb$ | py$");
        assert_eq!(p.clauses.len(), 2);
        assert_eq!(p.clauses[0].terms.len(), 1);
        assert_eq!(p.clauses[1].terms.len(), 3);

        // No spaces around `|` -> literal fuzzy `a|b`
        let p2 = compile("a|b");
        assert_eq!(p2.clauses.len(), 1);
        assert_eq!(p2.clauses[0].terms.len(), 1);
        assert_eq!(p2.clauses[0].terms[0].raw_pattern, b"a|b");

        // Trailing `|` is harmless while typing
        let p3 = compile("foo |");
        assert_eq!(p3.clauses.len(), 1);
        assert_eq!(p3.clauses[0].terms[0].raw_pattern, b"foo");

        // Lone `|` matches literal `|`
        let p4 = compile("|");
        assert_eq!(p4.clauses.len(), 1);
        assert_eq!(p4.clauses[0].terms[0].raw_pattern, b"|");
    }

    #[test]
    fn smart_case_and_rarest_byte() {
        let p_ci = compile("hello");
        assert!(!p_ci.clauses[0].terms[0].case_sensitive);

        let p_cs = compile("Hello");
        assert!(p_cs.clauses[0].terms[0].case_sensitive);
        // Case-sensitive uppercase 'H' has weight 5 (rarest).
        assert_eq!(p_cs.clauses[0].terms[0].rarest_idx, 0);

        let p_camel = compile("fooBar");
        assert!(p_camel.clauses[0].terms[0].case_sensitive);
        assert_eq!(p_camel.clauses[0].terms[0].rarest_idx, 3);

        let p_cargo = compile("Cargo.toml");
        assert!(p_cargo.clauses[0].terms[0].case_sensitive);
        assert_eq!(p_cargo.clauses[0].terms[0].rarest_idx, 0);

        // 'q' is much rarer than 'e', 'a', 'r', 't'
        let p_rare = compile("eartq");
        assert_eq!(p_rare.clauses[0].terms[0].rarest_idx, 4);

        // Ultra-rare threshold check (`<= 30`)
        assert!(is_ultra_rare_byte(b'A', true));
        assert!(!is_ultra_rare_byte(b'A', false));
        assert!(is_ultra_rare_byte(b'q', false));
        assert!(is_ultra_rare_byte(b'7', false));
        assert!(is_ultra_rare_byte(b'k', false));
        assert!(is_ultra_rare_byte(b'@', false));
        assert!(!is_ultra_rare_byte(b'.', false));
        assert!(!is_ultra_rare_byte(b'm', false));
        assert!(!is_ultra_rare_byte(b'e', false));
    }

    #[test]
    fn smith_rule_conjunctive_eval_order_and_or_preservation() {
        // `src .rs !test`: !test (Tier 4) -> .rs (Tier 5, '.'=45) -> src (Tier 5, 'c'=75)
        let p = compile("src .rs !test");
        let (order, len) = compute_conjunctive_eval_order(&p);
        assert_eq!(len, 3);
        assert_eq!(&order[..len], &[2, 1, 0]);

        // Anchored prefix/suffix/equal beat fuzzy and negated exact.
        let p2 = compile("src !test ^core .rs$ ^eq$");
        let (o2, l2) = compute_conjunctive_eval_order(&p2);
        assert_eq!(l2, 5);
        assert_eq!(o2[0], 4); // ^eq$ (Tier 0)
        assert!(o2[1] == 2 || o2[1] == 3); // ^core / .rs$ (Tier 1)
        assert_eq!(o2[3], 1); // !test (Tier 4)
        assert_eq!(o2[4], 0); // src (Tier 5)

        // Multi-term OR clause internal order is never mutated.
        let p3 = compile("src .py | .rs !test");
        let (o3, l3) = compute_conjunctive_eval_order(&p3);
        assert_eq!(l3, 3);
        assert_eq!(&o3[..l3], &[2, 0, 1]); // !test, src, (.py | .rs)
        assert_eq!(p3.clauses[1].terms[0].raw_pattern, b".py");
        assert_eq!(p3.clauses[1].terms[1].raw_pattern, b".rs");

        // > 16 clauses uses Vec variant cleanly and matches stack order on <= 16
        let q20 = (0..20).map(|i| format!("t{i}")).collect::<Vec<_>>().join(" ");
        let p20 = compile(&q20);
        let ov = compute_conjunctive_eval_order_vec(&p20);
        assert_eq!(ov.len(), 20);
        let mut sorted_ov = ov.clone();
        sorted_ov.sort_unstable();
        assert_eq!(sorted_ov, (0..20).collect::<Vec<_>>());
    }

    #[test]
    fn refinement_relation_soundness_and_contrapositive() {
        let c = FzfQueryCompiler;

        // Empty -> anything is StrictRefinement
        assert_eq!(
            c.refinement_relation(&compile(""), &compile("a")),
            RefinementRelation::StrictRefinement
        );
        // Anything -> empty is General
        assert_eq!(
            c.refinement_relation(&compile("a"), &compile("")),
            RefinementRelation::General
        );
        // Fuzzy extension: "fo" -> "foo" is StrictRefinement
        assert_eq!(
            c.refinement_relation(&compile("fo"), &compile("foo")),
            RefinementRelation::StrictRefinement
        );
        // Smart-case tightening: "foo" (CI) -> "fooB" (CS) is StrictRefinement.
        assert_eq!(
            c.refinement_relation(&compile("foo"), &compile("fooB")),
            RefinementRelation::StrictRefinement
        );
        // Smart-case loosening: "Foo" (CS) -> "foo" (CI) is General.
        assert_eq!(
            c.refinement_relation(&compile("Foo"), &compile("foo")),
            RefinementRelation::General
        );
        // Exact implies Fuzzy: "ab" -> "'abc" is StrictRefinement
        assert_eq!(
            c.refinement_relation(&compile("ab"), &compile("'abc")),
            RefinementRelation::StrictRefinement
        );
        // Prefix -> longer Prefix is StrictRefinement
        assert_eq!(
            c.refinement_relation(&compile("^src"), &compile("^src/m")),
            RefinementRelation::StrictRefinement
        );
        // Suffix -> longer Suffix is StrictRefinement
        assert_eq!(
            c.refinement_relation(&compile(".rs$"), &compile("mod.rs$")),
            RefinementRelation::StrictRefinement
        );
        // Adding AND clause is StrictRefinement
        assert_eq!(
            c.refinement_relation(&compile("foo"), &compile("foo bar")),
            RefinementRelation::StrictRefinement
        );
        // Adding OR branch widens match set -> General.
        assert_eq!(
            c.refinement_relation(&compile("foo"), &compile("foo | bar")),
            RefinementRelation::General
        );
        // Narrowing OR branch: "a | b" -> "ab | bc" is StrictRefinement.
        assert_eq!(
            c.refinement_relation(&compile("a | b"), &compile("ab | bc")),
            RefinementRelation::StrictRefinement
        );
        // Contrapositive for negation:
        // "!ab" -> "!a" is StrictRefinement (rejecting 'a' rejects strictly more than rejecting 'ab').
        assert_eq!(
            c.refinement_relation(&compile("!ab"), &compile("!a")),
            RefinementRelation::StrictRefinement
        );
        // "!a" -> "!ab" is General (appending chars after `!` admits additional matches).
        assert_eq!(
            c.refinement_relation(&compile("!a"), &compile("!ab")),
            RefinementRelation::General
        );
        // Equivalent reorder of AND clauses
        assert_eq!(
            c.refinement_relation(&compile("foo bar"), &compile("bar foo")),
            RefinementRelation::Equivalent
        );
    }
}
