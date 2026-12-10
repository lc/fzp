//! Sound directory-prefix automaton pruner for fused walk+filter traversal.
//!
//! Tracks top-level conjunctive pure-ASCII clauses across directory prefixes in `O(|dirname|)` per
//! directory and rejects non-matching files directly inside the OS dirent buffer prior to path
//! concatenation, never rejecting a matching path.

use crate::domain::{QueryPlan, Term, TermKind};
use crate::matcher::simd;
use crate::ports::{PrefixDecision, PrefixPruner, PrefixState};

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
        if !term.is_ascii || term.raw_pattern.is_empty() || term.raw_pattern.len() > u16::MAX as usize
        {
            return None;
        }
        let pattern = if term.case_sensitive {
            term.raw_pattern.clone()
        } else {
            term.lower_pattern.clone()
        };
        let has_slash = pattern.contains(&b'/');
        let starts_with_ws = pattern[0].is_ascii_whitespace();
        let ends_with_ws = pattern[pattern.len() - 1].is_ascii_whitespace();

        let kind = match (term.inverse, term.kind) {
            (false, TermKind::Fuzzy) => TrackedRuleKind::PosFuzzy,
            (false, TermKind::Exact) => {
                if !has_slash {
                    TrackedRuleKind::PosExactNoSlash
                } else {
                    // Sound over-approximation: every exact match is also a fuzzy subsequence.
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
    while i < bytes.len() && bytes[i].is_ascii_whitespace() {
        i += 1;
    }
    &bytes[i..]
}

#[inline]
fn trim_ascii_end(bytes: &[u8]) -> &[u8] {
    let mut end = bytes.len();
    while end > 0 && bytes[end - 1].is_ascii_whitespace() {
        end -= 1;
    }
    &bytes[..end]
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

        let parent_tainted = parent
            .progress
            .get(self.taint_slot())
            .copied()
            .unwrap_or(1)
            != 0;
        let dir_ascii = simd::is_all_ascii(dir_name);
        let ascii_ok = !parent_tainted && dir_ascii;

        let mut progress = vec![0u16; self.rules.len() + 1];
        progress[self.taint_slot()] = if ascii_ok { 0 } else { 1 };

        for (slot, rule) in self.rules.iter().enumerate() {
            let pat = &rule.pattern;
            let cs = rule.case_sensitive;
            let prev_k = parent.progress.get(slot).copied().unwrap_or(0) as usize;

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
        if self.rules.is_empty() {
            return true;
        }
        let dir_tainted = dir_state
            .progress
            .get(self.taint_slot())
            .copied()
            .unwrap_or(1)
            != 0;
        let file_ascii = simd::is_all_ascii(filename);
        let pos_ascii_ok = !dir_tainted && file_ascii;

        for (slot, rule) in self.rules.iter().enumerate() {
            let pat = &rule.pattern;
            let cs = rule.case_sensitive;
            let k = dir_state.progress.get(slot).copied().unwrap_or(0) as usize;

            match rule.kind {
                TrackedRuleKind::PosFuzzy => {
                    if pos_ascii_ok && k < pat.len() {
                        if simd::subsequence_advance_ascii(filename, pat, cs, k) < pat.len() {
                            return false;
                        }
                    }
                }
                TrackedRuleKind::PosExactNoSlash => {
                    if pos_ascii_ok && k == 0 && simd::find_subslice(filename, pat, cs).is_none() {
                        return false;
                    }
                }
                TrackedRuleKind::PosPrefix => {
                    if pos_ascii_ok && k < pat.len() {
                        let rem_pat = &pat[k..];
                        let eff = if k == 0 && !rule.starts_with_ws {
                            trim_ascii_start(filename)
                        } else {
                            filename
                        };
                        if eff.len() < rem_pat.len()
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
                            trim_ascii_start(filename)
                        } else {
                            filename
                        };
                        if !rule.ends_with_ws {
                            eff = trim_ascii_end(eff);
                        }
                        if eff.len() != rem_pat.len() || !simd::eq_bytes(eff, rem_pat, cs) {
                            return false;
                        }
                    }
                }
                TrackedRuleKind::PosSuffixNoSlash => {
                    if pos_ascii_ok {
                        let eff = if rule.ends_with_ws {
                            filename
                        } else {
                            trim_ascii_end(filename)
                        };
                        if eff.len() < pat.len()
                            || !simd::eq_bytes(&eff[eff.len() - pat.len()..], pat, cs)
                        {
                            return false;
                        }
                    }
                }
                TrackedRuleKind::NegFuzzy => {
                    if simd::subsequence_advance_ascii(filename, pat, cs, k) == pat.len() {
                        return false;
                    }
                }
                TrackedRuleKind::NegExact => {
                    if simd::find_subslice(filename, pat, cs).is_some() {
                        return false;
                    }
                }
                TrackedRuleKind::NegPrefix => {
                    if pos_ascii_ok && dir_state.prefix_len == 0 {
                        let eff = if rule.starts_with_ws {
                            filename
                        } else {
                            trim_ascii_start(filename)
                        };
                        if eff.len() >= pat.len() && simd::eq_bytes(&eff[..pat.len()], pat, cs) {
                            return false;
                        }
                    }
                }
                TrackedRuleKind::NegSuffixNoSlash => {
                    if pos_ascii_ok {
                        let eff = if rule.ends_with_ws {
                            filename
                        } else {
                            trim_ascii_end(filename)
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

    #[inline]
    fn may_match_dir_self(&self, dir_state: &PrefixState, dirname: &[u8]) -> bool {
        if self.rules.is_empty() {
            return true;
        }
        let dir_tainted = dir_state
            .progress
            .get(self.taint_slot())
            .copied()
            .unwrap_or(1)
            != 0;
        let name_ascii = simd::is_all_ascii(dirname);
        let pos_ascii_ok = !dir_tainted && name_ascii;

        for (slot, rule) in self.rules.iter().enumerate() {
            let pat = &rule.pattern;
            let cs = rule.case_sensitive;
            let k = dir_state.progress.get(slot).copied().unwrap_or(0) as usize;

            match rule.kind {
                TrackedRuleKind::PosFuzzy => {
                    if pos_ascii_ok && k < pat.len() {
                        // Sound whether walker emits `prefix/dirname` or `prefix/dirname/`:
                        let k1 = simd::subsequence_advance_ascii(dirname, pat, cs, k);
                        let k2 = simd::subsequence_advance_ascii(b"/", pat, cs, k1);
                        if k2 < pat.len() {
                            return false;
                        }
                    }
                }
                TrackedRuleKind::PosExactNoSlash => {
                    if pos_ascii_ok && k == 0 && simd::find_subslice(dirname, pat, cs).is_none() {
                        return false;
                    }
                }
                TrackedRuleKind::PosPrefix => {
                    if pos_ascii_ok && k < pat.len() {
                        let rem_pat = &pat[k..];
                        let eff = if k == 0 && !rule.starts_with_ws {
                            trim_ascii_start(dirname)
                        } else {
                            dirname
                        };
                        let cmp_len = eff.len().min(rem_pat.len());
                        if !simd::eq_bytes(&eff[..cmp_len], &rem_pat[..cmp_len], cs) {
                            return false;
                        }
                        // Allow at most 1 trailing `/` character beyond `dirname`
                        if eff.len() + 1 < rem_pat.len() {
                            return false;
                        }
                    }
                }
                TrackedRuleKind::PosEqual => {
                    // Conservative for dir self (might have optional trailing `/`)
                    if pos_ascii_ok {
                        let rem_pat = &pat[k..];
                        let eff = if k == 0 && !rule.starts_with_ws {
                            trim_ascii_start(dirname)
                        } else {
                            dirname
                        };
                        if eff.len() > rem_pat.len() {
                            return false;
                        }
                    }
                }
                TrackedRuleKind::PosSuffixNoSlash => {
                    if pos_ascii_ok {
                        let eff = if rule.ends_with_ws {
                            dirname
                        } else {
                            trim_ascii_end(dirname)
                        };
                        if eff.len() < pat.len()
                            || !simd::eq_bytes(&eff[eff.len() - pat.len()..], pat, cs)
                        {
                            return false;
                        }
                    }
                }
                TrackedRuleKind::NegFuzzy => {
                    // Only reject if matched without requiring a trailing `/`.
                    if simd::subsequence_advance_ascii(dirname, pat, cs, k) == pat.len() {
                        return false;
                    }
                }
                TrackedRuleKind::NegExact => {
                    if simd::find_subslice(dirname, pat, cs).is_some() {
                        return false;
                    }
                }
                TrackedRuleKind::NegPrefix => {
                    if pos_ascii_ok && dir_state.prefix_len == 0 {
                        let eff = if rule.starts_with_ws {
                            dirname
                        } else {
                            trim_ascii_start(dirname)
                        };
                        if eff.len() >= pat.len() && simd::eq_bytes(&eff[..pat.len()], pat, cs) {
                            return false;
                        }
                    }
                }
                TrackedRuleKind::NegSuffixNoSlash => {
                    // Conservative for dir self because an emitted trailing `/` prevents
                    // a non-slash suffix from matching.
                }
            }
        }
        true
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::domain::{ScoreScheme, SearchConfig};
    use crate::matcher::query::FzfQueryCompiler;
    use crate::matcher::smith_waterman::FzfV2Evaluator;
    use crate::ports::{MatcherScratch, PlanEvaluator, QueryCompiler};

    fn verify_soundness(query: &str, paths: &[&str]) {
        let cfg = SearchConfig::default();
        let plan = FzfQueryCompiler.compile(query, &cfg);
        let pruner = AutomatonPrefixPruner::new(&plan);
        let mut scratch = MatcherScratch::with_capacity(256);

        for &path in paths {
            let full_match = FzfV2Evaluator
                .eval_plan(&plan, path.as_bytes(), ScoreScheme::Path, &mut scratch)
                .is_some();

            // Simulate walking directory components then testing filename
            let parts: Vec<&str> = path.split('/').collect();
            let mut state = match pruner.init_root(b"") {
                PrefixDecision::Continue(s) => s,
                PrefixDecision::PruneSubtree => {
                    assert!(
                        !full_match,
                        "FALSE NEGATIVE at init_root for query={query:?} path={path:?}"
                    );
                    continue;
                }
            };

            let mut pruned = false;
            let mut prefix_buf = Vec::new();
            for &dir in &parts[..parts.len() - 1] {
                prefix_buf.extend_from_slice(dir.as_bytes());
                prefix_buf.push(b'/');
                match pruner.advance_dir(&state, dir.as_bytes(), &prefix_buf) {
                    PrefixDecision::Continue(next_state) => state = next_state,
                    PrefixDecision::PruneSubtree => {
                        pruned = true;
                        break;
                    }
                }
            }

            if pruned {
                assert!(
                    !full_match,
                    "FALSE NEGATIVE: subtree pruned for matching query={query:?} path={path:?}"
                );
            } else {
                let filename = parts[parts.len() - 1].as_bytes();
                let allowed = pruner.may_match_file(&state, filename);
                if full_match {
                    assert!(
                        allowed,
                        "FALSE NEGATIVE: may_match_file rejected matching query={query:?} path={path:?}"
                    );
                }
            }
        }
    }

    #[test]
    fn exhaustive_zero_false_negatives_across_all_query_kinds() {
        let paths = [
            "src/matcher/smith_waterman.rs",
            "src/matcher/simd.rs",
            "src/ranker/bucket.rs",
            "tests/integration_test.rs",
            "docs/café/résumé.md",
            "café/smith.rs",
            "foo/bar/baz.txt",
            "  leading_space/file.rs",
            "dir/trailing_space.rs  ",
            "Cargo.toml",
            "target/release/fzp",
            "a/b/c/d/e/file.go",
        ];

        let queries = [
            "",
            "swrs",
            "matcher",
            "'smith",
            "'matcher/smith",
            "^src/",
            "^src/matcher",
            "^Cargo.toml$",
            ".rs$",
            "matcher/simd.rs$",
            "!target",
            "!'test",
            "!^docs/",
            "!.toml$",
            "!^Cargo.toml$",
            "cafe",
            "resume",
            "^leading_space",
            "trailing_space.rs$",
            "src .rs$ !target",
            "bucket | simd",
        ];

        for q in queries {
            verify_soundness(q, &paths);
        }
    }

    #[test]
    fn prunes_subtrees_for_prefix_equal_and_negated_terms() {
        let cfg = SearchConfig::default();

        // `^src/` prunes `target/` immediately.
        let p_pre = FzfQueryCompiler.compile("^src/", &cfg);
        let pruner = AutomatonPrefixPruner::new(&p_pre);
        let root = match pruner.init_root(b"") {
            PrefixDecision::Continue(s) => s,
            PrefixDecision::PruneSubtree => panic!("root should not prune"),
        };
        assert!(matches!(
            pruner.advance_dir(&root, b"target", b"target/"),
            PrefixDecision::PruneSubtree
        ));
        assert!(matches!(
            pruner.advance_dir(&root, b"src", b"src/"),
            PrefixDecision::Continue(_)
        ));

        // `!target` prunes `target/` immediately.
        let p_neg = FzfQueryCompiler.compile("!target", &cfg);
        let pruner_neg = AutomatonPrefixPruner::new(&p_neg);
        let root_neg = match pruner_neg.init_root(b"") {
            PrefixDecision::Continue(s) => s,
            PrefixDecision::PruneSubtree => panic!(),
        };
        assert!(matches!(
            pruner_neg.advance_dir(&root_neg, b"target", b"target/"),
            PrefixDecision::PruneSubtree
        ));

        // `!.rs$` must never prune a directory named `foo.rs/` (descendants may end in `.txt`).
        let p_negsuf = FzfQueryCompiler.compile("!.rs$", &cfg);
        let pruner_negsuf = AutomatonPrefixPruner::new(&p_negsuf);
        let root_ns = match pruner_negsuf.init_root(b"") {
            PrefixDecision::Continue(s) => s,
            PrefixDecision::PruneSubtree => panic!(),
        };
        assert!(matches!(
            pruner_negsuf.advance_dir(&root_ns, b"foo.rs", b"foo.rs/"),
            PrefixDecision::Continue(_)
        ));
    }
}
