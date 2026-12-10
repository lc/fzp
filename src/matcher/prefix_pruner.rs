//! Sound directory-prefix automaton pruner for fused walk+filter traversal.
//!
//! Tracks top-level conjunctive pure-ASCII clauses across directory prefixes in `O(|dirname|)` per
//! directory and rejects non-matching files directly inside the OS dirent buffer prior to path
//! concatenation, never rejecting a matching path.

use crate::domain::{QueryPlan, Term, TermKind};
use crate::matcher::exact::has_ascii_word_boundaries;
use crate::matcher::simd;
use crate::ports::{PrefixDecision, PrefixPruner, PrefixState};
use crate::text::is_fzf_ascii_whitespace;

#[derive(Debug, Clone)]
enum TrackedRuleKind {
    /// Positive ASCII fuzzy subsequence: `progress[slot]` stores `k(D) in 0..=pat.len()`.
    PosFuzzy,
    /// Positive ASCII exact substring WITHOUT `/`: `progress[slot]` stores `0` or `1` (seen in prefix).
    PosExactNoSlash,
    /// Positive ASCII prefix: `progress[slot]` stores `matched_len in 0..=pat.len()`.
    PosPrefix,
    /// Positive ASCII equal: `progress[slot]` stores `matched_len in 0..=pat.len()`.
    PosEqual,
    /// Positive ASCII suffix WITHOUT `/`: checked directly against filename tail.
    PosSuffixNoSlash,
    /// Negated ASCII fuzzy subsequence: `progress[slot]` stores `k(D) in 0..=pat.len()`.
    /// Reaching `pat.len()` in prefix prunes the entire subtree.
    NegFuzzy,
    /// Negated ASCII exact substring: if matched anywhere in prefix, prunes entire subtree.
    NegExact,
    /// Negated ASCII word-boundary exact match: prunes only when a pure-ASCII boundary match
    /// has both delimiters settled strictly inside the prefix (or inside a pure-ASCII filename).
    NegExactBoundary,
    /// Negated ASCII prefix: if prefix starts with `pat`, prunes entire subtree.
    NegPrefix,
    /// Negated ASCII suffix WITHOUT `/`: never prunes subtree, rejects matching filenames.
    NegSuffixNoSlash,
}

#[derive(Debug, Clone)]
struct TrackedRule {
    kind: TrackedRuleKind,
    pattern: Vec<u8>, // raw_pattern if case_sensitive else lower_pattern
    case_sensitive: bool,
    has_slash: bool,
    starts_with_ws: bool,
    ends_with_ws: bool,
}

/// Sound prefix-automaton pruner implementing `PrefixPruner`.
///
/// Layout of `PrefixState.progress`:
/// - `progress[0..rules.len()]`: per-rule progress (`u16`).
/// - `progress[rules.len()]`: `non_ascii_taint` flag (`0` = pure ASCII prefix so far, `1` = saw non-ASCII byte).
///   When tainted (or when `filename` contains any non-ASCII byte), positive rules conservatively
///   abstain so Unicode normalization and case folding never suffer a false negative.
#[derive(Debug, Clone)]
pub struct AutomatonPrefixPruner {
    rules: Vec<TrackedRule>,
}

impl AutomatonPrefixPruner {
    pub fn new(plan: &QueryPlan) -> Self {
        let mut rules = Vec::new();

        for clause in &plan.clauses {
            // Only single-term conjunctive clauses are tracked directly.
            if clause.terms.len() != 1 {
                continue;
            }
            let term = &clause.terms[0];
            if let Some(rule) = Self::compile_rule(term) {
                rules.push(rule);
            }
        }

        Self { rules }
    }

    fn compile_rule(term: &Term) -> Option<TrackedRule> {
        if !term.is_ascii
            || term.raw_pattern.is_empty()
            || term.raw_pattern.len() > u16::MAX as usize
        {
            return None;
        }
        let pattern = if term.case_sensitive {
            term.raw_pattern.clone()
        } else {
            term.lower_pattern.clone()
        };
        let has_slash = pattern.contains(&b'/');
        let starts_with_ws = is_fzf_ascii_whitespace(pattern[0]);
        let ends_with_ws = is_fzf_ascii_whitespace(pattern[pattern.len() - 1]);

        let kind = match (term.inverse, term.kind) {
            (false, TermKind::Fuzzy) => TrackedRuleKind::PosFuzzy,
            (false, TermKind::Exact | TermKind::ExactBoundary) => {
                if !has_slash {
                    TrackedRuleKind::PosExactNoSlash
                } else {
                    // Sound over-approximation: every exact or boundary match is a subsequence.
                    TrackedRuleKind::PosFuzzy
                }
            }
            (false, TermKind::Prefix) => TrackedRuleKind::PosPrefix,
            (false, TermKind::Equal) => TrackedRuleKind::PosEqual,
            (false, TermKind::Suffix) => {
                if !has_slash {
                    TrackedRuleKind::PosSuffixNoSlash
                } else {
                    // Sound over-approximation: every suffix match is also a fuzzy subsequence.
                    TrackedRuleKind::PosFuzzy
                }
            }
            (true, TermKind::Fuzzy) => TrackedRuleKind::NegFuzzy,
            (true, TermKind::Exact) => TrackedRuleKind::NegExact,
            (true, TermKind::ExactBoundary) => TrackedRuleKind::NegExactBoundary,
            (true, TermKind::Prefix) => TrackedRuleKind::NegPrefix,
            (true, TermKind::Suffix) => {
                if !has_slash {
                    TrackedRuleKind::NegSuffixNoSlash
                } else {
                    return None;
                }
            }
            // Negated Equal (`!^pat$`) can never safely prune a subtree or reject without full path.
            (true, TermKind::Equal) => return None,
        };

        Some(TrackedRule {
            kind,
            pattern,
            case_sensitive: term.case_sensitive,
            has_slash,
            starts_with_ws,
            ends_with_ws,
        })
    }

    #[inline]
    fn taint_slot(&self) -> usize {
        self.rules.len()
    }
}

#[inline]
fn trim_ascii_start(bytes: &[u8]) -> &[u8] {
    let mut i = 0;
    while i < bytes.len() && is_fzf_ascii_whitespace(bytes[i]) {
        i += 1;
    }
    &bytes[i..]
}

#[inline]
fn trim_ascii_end(bytes: &[u8]) -> &[u8] {
    let mut end = bytes.len();
    while end > 0 && is_fzf_ascii_whitespace(bytes[end - 1]) {
        end -= 1;
    }
    &bytes[..end]
}

/// Returns `true` iff pure-ASCII `haystack` contains a word-boundary match for `pat` whose
/// right-boundary delimiter byte lies strictly inside `haystack` (`end < haystack.len()`),
/// so appending any descendant path cannot invalidate either boundary.
#[inline]
fn contains_settled_boundary_match(haystack: &[u8], pat: &[u8], cs: bool) -> bool {
    let m = pat.len();
    if m == 0 || m >= haystack.len() {
        return false;
    }
    let mut pos = 0usize;
    while pos + m < haystack.len() {
        let Some(off) = simd::find_subslice(&haystack[pos..haystack.len() - 1], pat, cs) else {
            return false;
        };
        let idx = pos + off;
        let left_ok = idx == 0 || !haystack[idx - 1].is_ascii_alphanumeric();
        let right_ok = !haystack[idx + m].is_ascii_alphanumeric();
        if left_ok && right_ok {
            return true;
        }
        pos = idx + 1;
    }
    false
}

/// Returns `true` iff pure-ASCII leaf `name` (preceded by BOS or `/`, followed by EOS or `/`)
/// contains a complete word-boundary match for `pat`.
#[inline]
fn contains_leaf_boundary_match(name: &[u8], pat: &[u8], cs: bool) -> bool {
    let m = pat.len();
    let mut pos = 0usize;
    while pos + m <= name.len() {
        let Some(off) = simd::find_subslice(&name[pos..], pat, cs) else {
            return false;
        };
        let idx = pos + off;
        if has_ascii_word_boundaries(name, idx, idx + m) {
            return true;
        }
        pos = idx + 1;
    }
    false
}

impl PrefixPruner for AutomatonPrefixPruner {
    #[inline]
    fn is_active(&self) -> bool {
        !self.rules.is_empty()
    }

    fn init_root(&self, root_prefix: &[u8]) -> PrefixDecision {
        if self.rules.is_empty() {
            return PrefixDecision::Continue(PrefixState {
                progress: Vec::new(),
                prefix_len: root_prefix.len(),
            });
        }

        let ascii_ok = simd::is_all_ascii(root_prefix);
        let mut progress = vec![0u16; self.rules.len() + 1];
        progress[self.taint_slot()] = if ascii_ok { 0 } else { 1 };

        for (slot, rule) in self.rules.iter().enumerate() {
            let pat = &rule.pattern;
            let cs = rule.case_sensitive;
            match rule.kind {
                TrackedRuleKind::PosFuzzy => {
                    if ascii_ok {
                        let k = simd::subsequence_advance_ascii(root_prefix, pat, cs, 0);
                        progress[slot] = k as u16;
                    }
                }
                TrackedRuleKind::PosExactNoSlash => {
                    if ascii_ok && simd::find_subslice(root_prefix, pat, cs).is_some() {
                        progress[slot] = 1;
                    }
                }
                TrackedRuleKind::PosPrefix => {
                    if ascii_ok {
                        let eff = if rule.starts_with_ws {
                            root_prefix
                        } else {
                            trim_ascii_start(root_prefix)
                        };
                        let cmp_len = eff.len().min(pat.len());
                        if !simd::eq_bytes(&eff[..cmp_len], &pat[..cmp_len], cs) {
                            return PrefixDecision::PruneSubtree;
                        }
                        progress[slot] = cmp_len as u16;
                    }
                }
                TrackedRuleKind::PosEqual => {
                    if ascii_ok {
                        let eff = if rule.starts_with_ws {
                            root_prefix
                        } else {
                            trim_ascii_start(root_prefix)
                        };
                        if eff.len() > pat.len() {
                            return PrefixDecision::PruneSubtree;
                        }
                        if !simd::eq_bytes(eff, &pat[..eff.len()], cs) {
                            return PrefixDecision::PruneSubtree;
                        }
                        progress[slot] = eff.len() as u16;
                    }
                }
                TrackedRuleKind::PosSuffixNoSlash | TrackedRuleKind::NegSuffixNoSlash => {}
                TrackedRuleKind::NegFuzzy => {
                    // Sound even when `root_prefix` contains non-ASCII bytes: raw UTF-8 continuation/
                    // leading bytes are all `>= 0x80` and can never collide with ASCII `< 0x80`.
                    let k = simd::subsequence_advance_ascii(root_prefix, pat, cs, 0);
                    if k == pat.len() {
                        return PrefixDecision::PruneSubtree;
                    }
                    progress[slot] = k as u16;
                }
                TrackedRuleKind::NegExact => {
                    if simd::find_subslice(root_prefix, pat, cs).is_some() {
                        return PrefixDecision::PruneSubtree;
                    }
                }
                TrackedRuleKind::NegExactBoundary => {
                    // Only safe on pure-ASCII prefix: a multi-byte UTF-8 letter adjacent to `pat`
                    // has raw bytes `>= 0x80` that are non-alnum in ASCII but word chars in Unicode.
                    if ascii_ok && contains_settled_boundary_match(root_prefix, pat, cs) {
                        return PrefixDecision::PruneSubtree;
                    }
                }
                TrackedRuleKind::NegPrefix => {
                    // Only safe when leading bytes before `pat` are ASCII (non-ASCII whitespace could trim).
                    if ascii_ok {
                        let eff = if rule.starts_with_ws {
                            root_prefix
                        } else {
                            trim_ascii_start(root_prefix)
                        };
                        if eff.len() >= pat.len() && simd::eq_bytes(&eff[..pat.len()], pat, cs) {
                            return PrefixDecision::PruneSubtree;
                        }
                    }
                }
            }
        }

        PrefixDecision::Continue(PrefixState {
            progress,
            prefix_len: root_prefix.len(),
        })
    }

    fn advance_dir(
        &self,
        parent: &PrefixState,
        dir_name: &[u8],
        full_prefix_with_slash: &[u8],
    ) -> PrefixDecision {
        if self.rules.is_empty() {
            return PrefixDecision::Continue(PrefixState {
                progress: Vec::new(),
                prefix_len: full_prefix_with_slash.len(),
            });
        }

        let has_state = parent.progress.len() > self.taint_slot();
        let parent_tainted = !has_state || parent.progress[self.taint_slot()] != 0;
        let dir_ascii = simd::is_all_ascii(dir_name);
        let ascii_ok = !parent_tainted && dir_ascii;

        let mut progress = vec![0u16; self.rules.len() + 1];
        progress[self.taint_slot()] = if ascii_ok { 0 } else { 1 };

        for (slot, rule) in self.rules.iter().enumerate() {
            let pat = &rule.pattern;
            let cs = rule.case_sensitive;
            let prev_k = if has_state {
                parent.progress[slot] as usize
            } else {
                0
            };

            match rule.kind {
                TrackedRuleKind::PosFuzzy => {
                    if ascii_ok {
                        let k1 = simd::subsequence_advance_ascii(dir_name, pat, cs, prev_k);
                        let k2 = simd::subsequence_advance_ascii(b"/", pat, cs, k1);
                        progress[slot] = k2 as u16;
                    }
                }
                TrackedRuleKind::PosExactNoSlash => {
                    if ascii_ok {
                        let seen = prev_k != 0 || simd::find_subslice(dir_name, pat, cs).is_some();
                        progress[slot] = if seen { 1 } else { 0 };
                    }
                }
                TrackedRuleKind::PosPrefix => {
                    if ascii_ok {
                        if prev_k == pat.len() {
                            progress[slot] = prev_k as u16;
                        } else {
                            let eff = if rule.starts_with_ws {
                                full_prefix_with_slash
                            } else {
                                trim_ascii_start(full_prefix_with_slash)
                            };
                            let cmp_len = eff.len().min(pat.len());
                            if !simd::eq_bytes(&eff[..cmp_len], &pat[..cmp_len], cs) {
                                return PrefixDecision::PruneSubtree;
                            }
                            progress[slot] = cmp_len as u16;
                        }
                    }
                }
                TrackedRuleKind::PosEqual => {
                    if ascii_ok {
                        let eff = if rule.starts_with_ws {
                            full_prefix_with_slash
                        } else {
                            trim_ascii_start(full_prefix_with_slash)
                        };
                        if eff.len() > pat.len() {
                            return PrefixDecision::PruneSubtree;
                        }
                        if !simd::eq_bytes(eff, &pat[..eff.len()], cs) {
                            return PrefixDecision::PruneSubtree;
                        }
                        progress[slot] = eff.len() as u16;
                    }
                }
                TrackedRuleKind::PosSuffixNoSlash | TrackedRuleKind::NegSuffixNoSlash => {}
                TrackedRuleKind::NegFuzzy => {
                    let k1 = simd::subsequence_advance_ascii(dir_name, pat, cs, prev_k);
                    let k2 = simd::subsequence_advance_ascii(b"/", pat, cs, k1);
                    if k2 == pat.len() {
                        return PrefixDecision::PruneSubtree;
                    }
                    progress[slot] = k2 as u16;
                }
                TrackedRuleKind::NegExact => {
                    // Check `full_prefix_with_slash` so patterns containing `/` across dir boundaries also prune.
                    if simd::find_subslice(full_prefix_with_slash, pat, cs).is_some() {
                        return PrefixDecision::PruneSubtree;
                    }
                }
                TrackedRuleKind::NegExactBoundary => {
                    if ascii_ok && contains_settled_boundary_match(full_prefix_with_slash, pat, cs)
                    {
                        return PrefixDecision::PruneSubtree;
                    }
                }
                TrackedRuleKind::NegPrefix => {
                    if ascii_ok {
                        let eff = if rule.starts_with_ws {
                            full_prefix_with_slash
                        } else {
                            trim_ascii_start(full_prefix_with_slash)
                        };
                        if eff.len() >= pat.len() && simd::eq_bytes(&eff[..pat.len()], pat, cs) {
                            return PrefixDecision::PruneSubtree;
                        }
                    }
                }
            }
        }

        PrefixDecision::Continue(PrefixState {
            progress,
            prefix_len: full_prefix_with_slash.len(),
        })
    }

    #[inline]
    fn may_match_file(&self, dir_state: &PrefixState, filename: &[u8]) -> bool {
        self.may_match_entry::<false>(dir_state, filename)
    }

    #[inline]
    fn may_match_dir_self(&self, dir_state: &PrefixState, dirname: &[u8]) -> bool {
        self.may_match_entry::<true>(dir_state, dirname)
    }
}

impl AutomatonPrefixPruner {
    #[inline(always)]
    fn may_match_entry<const IS_DIR: bool>(&self, dir_state: &PrefixState, name: &[u8]) -> bool {
        if self.rules.is_empty() {
            return true;
        }
        let has_state = dir_state.progress.len() > self.taint_slot();
        let dir_tainted = !has_state || dir_state.progress[self.taint_slot()] != 0;
        let pos_ascii_ok = !dir_tainted && simd::is_all_ascii(name);

        for (slot, rule) in self.rules.iter().enumerate() {
            let pat = &rule.pattern;
            let cs = rule.case_sensitive;
            let k = if has_state {
                dir_state.progress[slot] as usize
            } else {
                0
            };

            match rule.kind {
                TrackedRuleKind::PosFuzzy => {
                    if pos_ascii_ok && k < pat.len() {
                        let k1 = simd::subsequence_advance_ascii(name, pat, cs, k);
                        let k_final = if IS_DIR {
                            // Sound whether walker emits `prefix/dirname` or `prefix/dirname/`.
                            simd::subsequence_advance_ascii(b"/", pat, cs, k1)
                        } else {
                            k1
                        };
                        if k_final < pat.len() {
                            return false;
                        }
                    }
                }
                TrackedRuleKind::PosExactNoSlash => {
                    if pos_ascii_ok && k == 0 && simd::find_subslice(name, pat, cs).is_none() {
                        return false;
                    }
                }
                TrackedRuleKind::PosPrefix => {
                    if pos_ascii_ok && k < pat.len() {
                        let rem_pat = &pat[k..];
                        let eff = if k == 0 && !rule.starts_with_ws {
                            trim_ascii_start(name)
                        } else {
                            name
                        };
                        if IS_DIR {
                            let cmp_len = eff.len().min(rem_pat.len());
                            if !simd::eq_bytes(&eff[..cmp_len], &rem_pat[..cmp_len], cs) {
                                return false;
                            }
                            // Allow at most 1 trailing `/` character beyond `dirname`.
                            if eff.len() + 1 < rem_pat.len() {
                                return false;
                            }
                        } else if eff.len() < rem_pat.len()
                            || !simd::eq_bytes(&eff[..rem_pat.len()], rem_pat, cs)
                        {
                            return false;
                        }
                    }
                }
                TrackedRuleKind::PosEqual => {
                    if pos_ascii_ok {
                        let rem_pat = &pat[k..];
                        let mut eff = if k == 0 && !rule.starts_with_ws {
                            trim_ascii_start(name)
                        } else {
                            name
                        };
                        if !rule.ends_with_ws {
                            eff = trim_ascii_end(eff);
                        }
                        if IS_DIR {
                            // Conservative for dir self (walker emits a trailing `/`).
                            if eff.len() > rem_pat.len() {
                                return false;
                            }
                        } else if eff.len() != rem_pat.len() || !simd::eq_bytes(eff, rem_pat, cs) {
                            return false;
                        }
                    }
                }
                TrackedRuleKind::PosSuffixNoSlash => {
                    if pos_ascii_ok {
                        let eff = if rule.ends_with_ws {
                            name
                        } else {
                            trim_ascii_end(name)
                        };
                        if eff.len() < pat.len()
                            || !simd::eq_bytes(&eff[eff.len() - pat.len()..], pat, cs)
                        {
                            return false;
                        }
                    }
                }
                TrackedRuleKind::NegFuzzy => {
                    // For dirs, only reject if matched without requiring a trailing `/`.
                    if simd::subsequence_advance_ascii(name, pat, cs, k) == pat.len() {
                        return false;
                    }
                }
                TrackedRuleKind::NegExact => {
                    if simd::find_subslice(name, pat, cs).is_some() {
                        return false;
                    }
                }
                TrackedRuleKind::NegExactBoundary => {
                    if pos_ascii_ok
                        && !rule.has_slash
                        && contains_leaf_boundary_match(name, pat, cs)
                    {
                        return false;
                    }
                }
                TrackedRuleKind::NegPrefix => {
                    if pos_ascii_ok && dir_state.prefix_len == 0 {
                        let eff = if rule.starts_with_ws {
                            name
                        } else {
                            trim_ascii_start(name)
                        };
                        if eff.len() >= pat.len() && simd::eq_bytes(&eff[..pat.len()], pat, cs) {
                            return false;
                        }
                    }
                }
                TrackedRuleKind::NegSuffixNoSlash => {
                    // Conservative for dir self because an emitted trailing `/` prevents
                    // a non-slash suffix from matching.
                    if !IS_DIR && pos_ascii_ok {
                        let eff = if rule.ends_with_ws {
                            name
                        } else {
                            trim_ascii_end(name)
                        };
                        if eff.len() >= pat.len()
                            && simd::eq_bytes(&eff[eff.len() - pat.len()..], pat, cs)
                        {
                            return false;
                        }
                    }
                }
            }
        }

        true
    }
}

#[cfg(test)]
#[path = "prefix_pruner_tests.rs"]
mod tests;
