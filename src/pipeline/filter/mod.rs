mod filesystem;
#[cfg(test)]
mod filter_tests;
mod passthrough;

use std::io::{self, Read};
use std::sync::Arc;

use crate::domain::{QueryPlan, ScoredItem, SearchConfig, TiebreakCriterion};
use crate::ingest::CorpusArena;
use crate::ports::{
    CorpusStore, PlanEvaluator, PrefixPruner, QueryCompiler, ResultRanker, ResultSink,
};

use super::emit::emit_scored_results;
use super::pipe_stream;
use super::scan::{
    make_scored_item, needs_match_span, pick_rare_jump_anchor, scan_slab_parallel,
    scan_slab_parallel_transformed, scan_slab_range, EvalCtx, ItemLoc, SlabScanSpec,
};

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

        if config.print_query {
            sink.write_item(query.as_bytes(), config.output_delimiter)?;
        }

        if plan.is_empty() {
            return passthrough::passthrough_corpus(corpus, config, sink);
        }

        let tiebreaks = config.effective_tiebreaks(explicit_tiebreak);
        let threads = config.resolve_matcher_threads();
        let delim = config.delimiter;
        let scheme = config.scheme;
        let has_transforms = config.has_line_transforms();
        let rare_anchor = if has_transforms {
            None
        } else {
            pick_rare_jump_anchor(&plan, delim)
        };

        let needs_pathname = tiebreaks.contains(&TiebreakCriterion::Pathname);
        let trim_begin = tiebreaks.contains(&TiebreakCriterion::Begin)
            || tiebreaks.contains(&TiebreakCriterion::End);
        let needs_span = needs_match_span(&tiebreaks);
        let eval_ctx = EvalCtx {
            plan: &plan,
            scheme,
            needs_pathname,
            trim_begin,
            needs_span,
            evaluator: self.evaluator.as_ref(),
        };
        let scan_spec = SlabScanSpec {
            delim,
            rare_anchor,
            plan: &plan,
            scheme,
            needs_span,
            evaluator: self.evaluator.as_ref(),
        };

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

            let slot_blocks = if has_transforms {
                scan_slab_parallel_transformed(
                    active_slab,
                    base_off,
                    slab_id_u32,
                    &eval_ctx,
                    config,
                    threads,
                )
            } else {
                scan_slab_parallel::<ScoredItem, _>(
                    active_slab,
                    delim,
                    threads,
                    |start, end, bufs, collector| {
                        let mut local_rank: u32 = 0;
                        scan_slab_range(
                            active_slab,
                            start,
                            end,
                            &scan_spec,
                            bufs,
                            collector,
                            |off, line, is_ascii, tm, col| {
                                col.push(make_scored_item(
                                    line,
                                    is_ascii,
                                    tm,
                                    needs_pathname,
                                    trim_begin,
                                    ItemLoc {
                                        item_index: local_rank,
                                        slab_id: slab_id_u32,
                                        offset: base_off.saturating_add(off),
                                    },
                                ));
                                local_rank = local_rank.saturating_add(1);
                            },
                        );
                    },
                )
            };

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
        if !config.is_fast_filter_eligible() {
            let arena = CorpusArena::from_reader(reader, config.delimiter)?;
            return self.filter_corpus(&arena, query, config, explicit_tiebreak, sink);
        }

        pipe_stream::filter_reader_streaming(
            self.compiler.as_ref(),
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
