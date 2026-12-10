mod filesystem;
#[cfg(test)]
mod filter_tests;
mod passthrough;

use std::io::{self, Read};
use std::sync::Arc;

use crate::domain::{
    QueryPlan, ScoreScheme, Scored16, Scored24, ScoredItem, SearchConfig, TermMatch,
    TiebreakCriterion,
};
use crate::ingest::CorpusArena;
use crate::matcher::simd::trimmed_char_len_ascii_hint;
use crate::ports::{
    CorpusStore, PlanEvaluator, PrefixPruner, QueryCompiler, ResultRanker, ResultSink,
};
use crate::text::pathname_base_start_runes;

use super::emit::{emit_ranked_slices, emit_scored_results};
use super::pipe_stream;
use super::scan::{
    make_scored_item, needs_match_span, pick_rare_jump_anchor, scan_slab_parallel,
    scan_slab_parallel_transformed, scan_slab_range, EvalCtx, ItemLoc, RareJumpAnchor,
    SlabScanSpec,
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

struct CompactSlabOptions<'a> {
    plan: &'a QueryPlan,
    scheme: ScoreScheme,
    delim: u8,
    out_delim: u8,
    flush_on_empty: bool,
    rare_anchor: Option<RareJumpAnchor>,
    needs_span: bool,
    threads: usize,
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
        let fast_eligible = config.is_fast_filter_eligible();
        let has_transforms = config.has_line_transforms();
        let rare_anchor = if has_transforms {
            None
        } else {
            pick_rare_jump_anchor(&plan, delim)
        };

        // Single-slab corpora under 4 GiB use compact score records on the fast path.
        if fast_eligible
            && corpus.slab_count() == 1
            && config.sort
            && self.ranker.supports_compact_single_slab()
            && corpus.slab_bytes(0).len() <= u32::MAX as usize
        {
            let slab = corpus.slab_bytes(0);
            if slab.is_empty() {
                if config.print_query {
                    sink.flush()?;
                }
                return Ok(FilterStats { matched_count: 0 });
            }
            if is_length_only_tiebreak(&tiebreaks) {
                let opts = CompactSlabOptions {
                    plan: &plan,
                    scheme,
                    delim,
                    out_delim: config.output_delimiter,
                    flush_on_empty: config.print_query,
                    rare_anchor,
                    needs_span: false,
                    threads,
                };
                return self.filter_single_slab_compact(
                    slab,
                    &opts,
                    sink,
                    |off, line, is_ascii, tm| Scored16 {
                        score: tm.score,
                        offset: off,
                        item_len: line.len() as u32,
                        sort_len: trimmed_char_len_ascii_hint(line, is_ascii),
                    },
                    |chunks| self.ranker.rank_chunks_scored16(chunks, true),
                    |it: &Scored16| (it.offset, it.item_len),
                );
            }
            if is_pathname_length_tiebreak(&tiebreaks) {
                let opts = CompactSlabOptions {
                    plan: &plan,
                    scheme,
                    delim,
                    out_delim: config.output_delimiter,
                    flush_on_empty: config.print_query,
                    rare_anchor,
                    needs_span: true,
                    threads,
                };
                return self.filter_single_slab_compact(
                    slab,
                    &opts,
                    sink,
                    |off, line, is_ascii, tm| Scored24 {
                        score: tm.score,
                        offset: off,
                        item_len: line.len() as u32,
                        sort_len: trimmed_char_len_ascii_hint(line, is_ascii),
                        pathname_key: compute_pathname_key(line, is_ascii, tm.begin),
                        item_index: off,
                    },
                    |chunks| self.ranker.rank_chunks_scored24_path(chunks, true),
                    |it: &Scored24| (it.offset, it.item_len),
                );
            }
        }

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
        emit_scored_results(corpus, &ranked, config, threads, sink)?;

        Ok(FilterStats { matched_count })
    }

    fn filter_single_slab_compact<T, FBuild, FRank, FSpan>(
        &self,
        slab: &[u8],
        opts: &CompactSlabOptions<'_>,
        sink: &mut dyn ResultSink,
        build_item: FBuild,
        rank: FRank,
        item_span: FSpan,
    ) -> io::Result<FilterStats>
    where
        T: Send + Sync,
        FBuild: Fn(u32, &[u8], bool, TermMatch) -> T + Sync,
        FRank: FnOnce(Vec<Vec<T>>) -> Vec<T>,
        FSpan: Fn(&T) -> (u32, u32) + Sync,
    {
        let scan_spec = SlabScanSpec {
            delim: opts.delim,
            rare_anchor: opts.rare_anchor,
            plan: opts.plan,
            scheme: opts.scheme,
            needs_span: opts.needs_span,
            evaluator: self.evaluator.as_ref(),
        };
        let build_ref = &build_item;
        let slot_blocks = scan_slab_parallel::<T, _>(
            slab,
            opts.delim,
            opts.threads,
            |start, end, bufs, collector| {
                scan_slab_range(
                    slab,
                    start,
                    end,
                    &scan_spec,
                    bufs,
                    collector,
                    |off, line, is_ascii, tm, col| {
                        col.push(build_ref(off, line, is_ascii, tm));
                    },
                );
            },
        );
        let all_chunks: Vec<Vec<T>> = slot_blocks.into_iter().flatten().collect();

        if all_chunks.is_empty() {
            if opts.flush_on_empty {
                sink.flush()?;
            }
            return Ok(FilterStats { matched_count: 0 });
        }

        let ranked = rank(all_chunks);
        let matched_count = ranked.len();
        emit_ranked_slices(
            &ranked,
            |it| {
                let (off, len) = item_span(it);
                let s = off as usize;
                &slab[s..s + len as usize]
            },
            |it| item_span(it).1 as usize,
            opts.out_delim,
            opts.threads,
            sink,
        )?;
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

#[inline]
fn is_length_only_tiebreak(tiebreaks: &[TiebreakCriterion]) -> bool {
    matches!(
        tiebreaks,
        [TiebreakCriterion::Length] | [TiebreakCriterion::Length, TiebreakCriterion::Index]
    )
}

#[inline]
fn is_pathname_length_tiebreak(tiebreaks: &[TiebreakCriterion]) -> bool {
    matches!(
        tiebreaks,
        [TiebreakCriterion::Pathname, TiebreakCriterion::Length]
            | [
                TiebreakCriterion::Pathname,
                TiebreakCriterion::Length,
                TiebreakCriterion::Index
            ]
    )
}

#[inline]
fn compute_pathname_key(bytes: &[u8], is_ascii: bool, match_begin: u32) -> u32 {
    let base_start = pathname_base_start_runes(bytes, is_ascii);
    if match_begin >= base_start {
        match_begin - base_start
    } else {
        u32::MAX
    }
}
