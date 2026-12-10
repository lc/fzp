/// Kind of individual query term in `fzf` extended-search syntax.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum TermKind {
    /// Fuzzy subsequence match (default).
    Fuzzy,
    /// Exact contiguous substring match (`'term` or `-e`).
    Exact,
    /// Exact contiguous word-boundary match (`'term'`).
    ExactBoundary,
    /// Exact prefix match (`^term`).
    Prefix,
    /// Exact suffix match (`term$`).
    Suffix,
    /// Exact full-line match (`^term$`).
    Equal,
}

/// A compiled atomic search term.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct Term {
    pub kind: TermKind,
    pub inverse: bool,
    pub case_sensitive: bool,
    pub raw_pattern: Vec<u8>,
    /// Pre-lowercased ASCII pattern bytes (for fast ASCII path).
    pub lower_pattern: Vec<u8>,
    /// Pre-normalized Unicode chars (lowercased unless `case_sensitive`, latin-folded unless `literal`).
    pub norm_chars: Vec<char>,
    /// True iff `raw_pattern` is pure ASCII (all bytes < 0x80).
    pub is_ascii: bool,
    /// Index into `lower_pattern` of the heuristically rarest byte for SIMD pre-filtering.
    pub rarest_idx: usize,
}

/// A disjunction (OR) of terms: matches iff ANY term in `terms` matches.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct OrClause {
    pub terms: Vec<Term>,
}

/// A compiled query plan in Conjunctive Normal Form:
/// Matches iff EVERY `OrClause` in `clauses` matches (AND of ORs).
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct QueryPlan {
    pub clauses: Vec<OrClause>,
    pub literal: bool,
    /// Scan direction matching `fzf`'s `forward` flag (`false` when `pathname`/`end` precedes `begin`).
    pub forward: bool,
}

impl QueryPlan {
    #[inline]
    pub fn is_empty(&self) -> bool {
        self.clauses.is_empty()
    }

    /// True iff the plan is non-empty and every term in every clause is negated (`!term`),
    /// guaranteeing every match has `score == 0` and zero positive match span.
    #[inline]
    pub fn is_pure_negation(&self) -> bool {
        !self.clauses.is_empty()
            && self
                .clauses
                .iter()
                .all(|c| !c.terms.is_empty() && c.terms.iter().all(|t| t.inverse))
    }

    /// True if the query is a single positive non-inverted fuzzy term (the hottest case).
    #[inline]
    pub fn single_positive_fuzzy(&self) -> Option<&Term> {
        if self.clauses.len() == 1 && self.clauses[0].terms.len() == 1 {
            let t = &self.clauses[0].terms[0];
            if !t.inverse && t.kind == TermKind::Fuzzy {
                return Some(t);
            }
        }
        None
    }
}

/// Match-set inclusion relation between `prev` and `next` queries.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RefinementRelation {
    /// `next` matches the same items as `prev` on every input.
    Equivalent,
    /// Every item matching `next` also matches `prev`; safe to filter only previous matches.
    StrictRefinement,
    /// Subset relation does not hold or cannot be established; rescan the full corpus.
    General,
}
