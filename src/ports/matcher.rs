use crate::domain::{
    MatchTrace, QueryPlan, RefinementRelation, ScoreScheme, SearchConfig, Term, TermMatch,
};

/// Reusable scratch workspace owned per thread to avoid per-item heap allocations.
#[derive(Debug, Default)]
pub struct MatcherScratch {
    pub bonus: Vec<i16>,
    pub h_row: Vec<i16>,
    pub c_row: Vec<i16>,
    pub h_matrix: Vec<i16>,
    pub c_matrix: Vec<i16>,
    pub f_idx: Vec<usize>,
    pub l_idx: Vec<usize>,
    pub text_chars: Vec<char>,
    pub text_byte_offsets: Vec<usize>,
    pub norm_chars: Vec<char>,
    pub bonus_u: Vec<i16>,
}

impl MatcherScratch {
    pub fn with_capacity(cap: usize) -> Self {
        Self {
            bonus: Vec::with_capacity(cap),
            h_row: Vec::with_capacity(cap),
            c_row: Vec::with_capacity(cap),
            h_matrix: Vec::new(),
            c_matrix: Vec::new(),
            f_idx: Vec::with_capacity(64),
            l_idx: Vec::with_capacity(64),
            text_chars: Vec::new(),
            text_byte_offsets: Vec::new(),
            norm_chars: Vec::new(),
            bonus_u: Vec::new(),
        }
    }
}

/// Compiles query strings into `QueryPlan`s and checks refinement inclusion between plans.
pub trait QueryCompiler: Send + Sync {
    fn compile(&self, query: &str, config: &SearchConfig) -> QueryPlan;

    /// Reports whether `next` is guaranteed to match a subset of `prev` on all inputs.
    fn refinement_relation(&self, prev: &QueryPlan, next: &QueryPlan) -> RefinementRelation;
}

/// Slab slice and per-line `(offset, len, is_ascii)` descriptors passed to
/// `PlanEvaluator::eval_lines_batch`.
#[derive(Debug, Clone, Copy)]
pub struct LineBatch<'a> {
    pub slab: &'a [u8],
    pub lines: &'a [(u32, u32, bool)],
}

/// Evaluates individual terms and compiled query plans against candidate text.
pub trait PlanEvaluator: Send + Sync {
    /// Evaluates a single term without applying `term.inverse` (fast path, no position traceback).
    fn match_term(
        &self,
        term: &Term,
        text: &[u8],
        scheme: ScoreScheme,
        literal: bool,
        scratch: &mut MatcherScratch,
    ) -> Option<TermMatch>;

    /// Evaluates a full `QueryPlan` against `text`, returning combined `(score, begin, end)`.
    fn eval_plan(
        &self,
        plan: &QueryPlan,
        text: &[u8],
        scheme: ScoreScheme,
        scratch: &mut MatcherScratch,
    ) -> Option<TermMatch>;

    /// Evaluates a full `QueryPlan` with caller-supplied `is_ascii_hint` (already verified all
    /// bytes < 0x80) and `needs_span` (whether `begin`/`end` are required by active tiebreaks).
    /// Default implementation delegates to `eval_plan`.
    #[inline]
    fn eval_plan_hint(
        &self,
        plan: &QueryPlan,
        text: &[u8],
        scheme: ScoreScheme,
        _is_ascii_hint: bool,
        _needs_span: bool,
        scratch: &mut MatcherScratch,
    ) -> Option<TermMatch> {
        self.eval_plan(plan, text, scheme, scratch)
    }

    /// Evaluates a batch of lines `(offset, len, is_ascii)` inside `batch.slab`, appending
    /// `(line_idx_in_batch, TermMatch)` to `out` in strictly ascending `line_idx_in_batch` order.
    /// Implementations may score multiple lines concurrently using SIMD batching.
    fn eval_lines_batch(
        &self,
        plan: &QueryPlan,
        batch: LineBatch<'_>,
        scheme: ScoreScheme,
        needs_span: bool,
        scratch: &mut MatcherScratch,
        out: &mut Vec<(usize, TermMatch)>,
    ) {
        out.clear();
        for (idx, &(off, len, is_ascii)) in batch.lines.iter().enumerate() {
            let start = off as usize;
            let end = start + len as usize;
            if let Some(tm) = self.eval_plan_hint(
                plan,
                &batch.slab[start..end],
                scheme,
                is_ascii,
                needs_span,
                scratch,
            ) {
                out.push((idx, tm));
            }
        }
    }

    /// Evaluates a full `QueryPlan` with exact matched byte offsets for UI highlighting.
    fn eval_plan_trace(
        &self,
        plan: &QueryPlan,
        text: &[u8],
        scheme: ScoreScheme,
        scratch: &mut MatcherScratch,
    ) -> Option<MatchTrace>;
}

/// Compact per-directory prefix automaton state propagated down a directory tree.
/// Stored inline (small stack/vec footprint) so directory traversal pays O(|dirname|) per dir.
#[derive(Debug, Clone)]
pub struct PrefixState {
    /// Per-slot state packed for all tracked terms: progress `k(D) in [0..=m]` for fuzzy terms,
    /// `0/1` for exact/prefix/negated terms, or `u16::MAX` when tainted by non-ASCII bytes.
    pub progress: Vec<u16>,
    /// Length of the directory prefix (including trailing `/`) represented by this state.
    pub prefix_len: usize,
}

impl PrefixState {
    pub fn empty() -> Self {
        Self {
            progress: Vec::new(),
            prefix_len: 0,
        }
    }
}

/// Result of advancing a `PrefixPruner` into a subdirectory.
#[derive(Debug, Clone)]
pub enum PrefixDecision {
    /// Guaranteed no false negatives: no descendant under this directory can match.
    PruneSubtree,
    /// Descendants may still match; continue traversal with the updated state.
    Continue(PrefixState),
}

/// Directory-prefix filter evaluated during traversal to prune dead subtrees
/// (`^prefix`, `!negated`) and reject non-matching filenames inside the dirent buffer
/// before path concatenation.
pub trait PrefixPruner: Send + Sync {
    /// True if pruning/in-buffer rejection is active (false for empty queries).
    fn is_active(&self) -> bool;

    /// Computes the initial state for a root prefix (e.g. `b""` for `.` or `b"src/"`).
    fn init_root(&self, root_prefix: &[u8]) -> PrefixDecision;

    /// Advances state across a directory component `dir_name` (without trailing `/`),
    /// producing either `PruneSubtree` or the child directory's `PrefixState` (after appending `/`).
    fn advance_dir(
        &self,
        parent: &PrefixState,
        dir_name: &[u8],
        full_prefix_with_slash: &[u8],
    ) -> PrefixDecision;

    /// Pre-check for a file entry `filename` inside the OS dirent buffer.
    /// Must never return `false` for a matching path (no false negatives).
    fn may_match_file(&self, dir_state: &PrefixState, filename: &[u8]) -> bool;

    /// Fast sound pre-check when emitting a directory itself (`--walker=dir`, trailing `/`).
    fn may_match_dir_self(&self, dir_state: &PrefixState, dirname: &[u8]) -> bool;
}
