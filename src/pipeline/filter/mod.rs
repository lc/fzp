mod filesystem;
#[cfg(test)]
mod filter_tests;
mod passthrough;

use std::io::{self, Read};
use std::sync::Arc;

use crate::domain::{QueryPlan, ScoredItem, SearchConfig};
use crate::ingest::CorpusArena;
use crate::ports::{
    CorpusStore, PlanEvaluator, PrefixPruner, QueryCompiler, ResultRanker, ResultSink,
};

use super::emit::emit_scored_results;
use super::pipe_stream;
use super::scan::{scan_slab_parallel, SlabScanSpec};

use passthrough::skip_lines_in_slab;

/// Factory that builds a directory `PrefixPruner` from a compiled `QueryPlan`.
pub type PrunerFactory = Arc<dyn Fn(&QueryPlan) -> Arc<dyn PrefixPruner> + Send + Sync>;

/// Summary counts returned by a filter run.
///
/// On the zero-copy same-delimiter empty-query passthrough path, `matched_count` is a
/// non-zero indicator (`1`) when any input bytes were emitted rather than an exact line count.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct FilterStats {
    pub matched_count: usize,
}

/// Non-interactive filter pipeline (`-f` / `--filter`).
pub struct FilterPipeline {
    compiler: Arc<dyn QueryCompiler>,
    evaluator: Arc<dyn PlanEvaluator>,
    ranker: Arc<dyn ResultRanker>,
    pruner_factory: PrunerFactory,
}

impl FilterPipeline {
    pub fn new(
        compiler: Arc<dyn QueryCompiler>,
        evaluator: Arc<dyn PlanEvaluator>,
        ranker: Arc<dyn ResultRanker>,
        pruner_factory: PrunerFactory,
    ) -> Self {
        Self {
            compiler,
            evaluator,
            ranker,
            pruner_factory,
        }
    }

    /// Filter an ingested `CorpusStore` and write ranked results to `sink`.
    pub fn filter_corpus(
        &self,
        corpus: &dyn CorpusStore,
        query: &str,
        config: &SearchConfig,
        explicit_tiebreak: bool,
        sink: &mut dyn ResultSink,
    ) -> io::Result<FilterStats> {
        let plan = self.compiler.compile(query, config);
        self.filter_compiled_corpus(corpus, query, plan, config, explicit_tiebreak, sink)
    }

    fn filter_compiled_corpus(
        &self,
        corpus: &dyn CorpusStore,
        query: &str,
        plan: QueryPlan,
        config: &SearchConfig,
        explicit_tiebreak: bool,
        sink: &mut dyn ResultSink,
    ) -> io::Result<FilterStats> {
        if config.print_query {
            sink.write_item(query.as_bytes(), config.output_delimiter)?;
        }

        if plan.is_empty() {
            return passthrough::passthrough_corpus(corpus, config, sink);
        }

        let tiebreaks = config.effective_tiebreaks(explicit_tiebreak);
        let threads = config.resolve_matcher_threads();
        let delim = config.delimiter;
        let scan_spec = SlabScanSpec::new(&plan, config, self.evaluator.as_ref(), &tiebreaks);

        let mut all_chunks: Vec<Vec<ScoredItem>> = Vec::new();
        let mut global_rank_base: u32 = 0;
        let mut remaining_skip = config.header_lines;

        for slab_id in 0..corpus.slab_count() {
            let slab = corpus.slab_bytes(slab_id);
            if slab.is_empty() {
                continue;
            }

            let start_off = if remaining_skip > 0 {
                skip_lines_in_slab(slab, delim, &mut remaining_skip)
            } else {
                0
            };
            if start_off >= slab.len() {
                continue;
            }
            let active_slab = &slab[start_off..];
            let base_off = start_off as u32;
            let slab_id_u32 = slab_id as u32;

            let slot_blocks =
                scan_slab_parallel(active_slab, base_off, slab_id_u32, scan_spec, threads);

            // Stamp dense input indices (reversed under --tac so later lines win index tiebreaks).
            for chunk_blocks in slot_blocks {
                let chunk_base = global_rank_base;
                let mut chunk_count: u32 = 0;
                for mut block in chunk_blocks {
                    chunk_count = chunk_count.saturating_add(block.len() as u32);
                    if config.tac {
                        for item in &mut block {
                            let rank = item.item_index.saturating_add(chunk_base);
                            item.item_index = u32::MAX - rank;
                        }
                    } else if chunk_base != 0 {
                        for item in &mut block {
                            item.item_index = item.item_index.saturating_add(chunk_base);
                        }
                    }
                    all_chunks.push(block);
                }
                global_rank_base = global_rank_base.saturating_add(chunk_count);
            }
        }

        if all_chunks.is_empty() {
            if config.print_query {
                sink.flush()?;
            }
            return Ok(FilterStats { matched_count: 0 });
        }

        let ranked = self.ranker.rank_chunks(all_chunks, &tiebreaks, config.sort);
        let matched_count = ranked.len();
        emit_scored_results(corpus, &ranked, config, sink)?;

        Ok(FilterStats { matched_count })
    }

    /// Stream input from `reader` through a persistent worker pool, then rank and emit matches.
    pub fn filter_reader_streaming<R: Read>(
        &self,
        reader: R,
        query: &str,
        config: &SearchConfig,
        explicit_tiebreak: bool,
        sink: &mut dyn ResultSink,
    ) -> io::Result<FilterStats> {
        let plan = self.compiler.compile(query, config);
        // Headers require a global skip. Empty plans (including bare modifiers) need
        // corpus passthrough for ANSI stripping or reverse emission.
        if config.header_lines > 0 || (plan.is_empty() && !config.is_fast_filter_eligible()) {
            let arena = CorpusArena::from_reader(reader, config.delimiter)?;
            return self.filter_compiled_corpus(
                &arena,
                query,
                plan,
                config,
                explicit_tiebreak,
                sink,
            );
        }

        pipe_stream::filter_reader_streaming(
            &plan,
            self.evaluator.as_ref(),
            self.ranker.as_ref(),
            reader,
            query,
            config,
            explicit_tiebreak,
            sink,
        )
    }
}
