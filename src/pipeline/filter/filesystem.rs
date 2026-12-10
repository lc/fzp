use std::io;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{mpsc, Arc};

use crate::domain::{SearchConfig, TiebreakCriterion, WalkerConfig};
use crate::ingest::CorpusArena;
use crate::ports::{
    CorpusStore, OsDirReader, PrefixDecision, PrefixPruner, PrefixState, ResultSink,
};
use crate::text::ansi::strip_ansi_into;
use crate::walker::ParallelWalker;

use super::super::emit::emit_scored_results;
use super::super::scan::{
    needs_match_span, score_spans_parallel_chunks, score_spans_parallel_chunks_transformed,
    EvalCtx,
};
use super::{FilterPipeline, FilterStats};

/// Pass-through pruner used when line transforms (`--ansi`, `--nth`, `--with-nth`),
/// empty queries, or `--header-lines` are active so raw path-prefix pruning cannot
/// drop candidates before field projection or header skipping.
struct NoopPrefixPruner;

impl PrefixPruner for NoopPrefixPruner {
    fn is_active(&self) -> bool {
        false
    }

    fn init_root(&self, _root_prefix: &[u8]) -> PrefixDecision {
        PrefixDecision::Continue(PrefixState::empty())
    }

    fn advance_dir(
        &self,
        _parent: &PrefixState,
        _dir_name: &[u8],
        _full_prefix_with_slash: &[u8],
    ) -> PrefixDecision {
        PrefixDecision::Continue(PrefixState::empty())
    }

    fn may_match_file(&self, _dir_state: &PrefixState, _filename: &[u8]) -> bool {
        true
    }

    fn may_match_dir_self(&self, _dir_state: &PrefixState, _dirname: &[u8]) -> bool {
        true
    }
}

impl FilterPipeline {
    /// Walk a directory tree with prefix pruning, then score, rank, and emit matches.
    pub fn filter_filesystem(
        &self,
        os_reader: Arc<dyn OsDirReader>,
        walker_config: &WalkerConfig,
        query: &str,
        config: &SearchConfig,
        explicit_tiebreak: bool,
        sink: &mut dyn ResultSink,
    ) -> io::Result<FilterStats> {
        let plan = self.compiler.compile(query, config);

        if config.print_query {
            sink.write_item(query.as_bytes(), config.output_delimiter)?;
        }

        let walker = ParallelWalker::new(os_reader);

        // Empty query on the fast path streams formatted batches directly to `sink`.
        if plan.is_empty() && config.is_fast_filter_eligible() {
            let pruner = (self.pruner_factory)(&plan);
            let out_delim = config.output_delimiter;
            let cancel = AtomicBool::new(false);
            let (tx, rx) = mpsc::sync_channel::<(Vec<u8>, usize)>(16);

            let mut matched_count = 0usize;
            let mut write_result: io::Result<()> = Ok(());

            std::thread::scope(|s| {
                let pruner_ref = pruner.as_ref();
                let cancel_ref = &cancel;
                s.spawn(move || {
                    let tx_inner = tx;
                    walker.walk_streaming(walker_config, pruner_ref, cancel_ref, 4096, |batch| {
                        if batch.is_empty() {
                            return;
                        }
                        let approx_bytes = batch.slab.len() + batch.spans.len();
                        let mut formatted = Vec::with_capacity(approx_bytes);
                        for &(off, len) in &batch.spans {
                            let st = off as usize;
                            let en = st + len as usize;
                            formatted.extend_from_slice(&batch.slab[st..en]);
                            formatted.push(out_delim);
                        }
                        let n = batch.spans.len();
                        if tx_inner.send((formatted, n)).is_err() {
                            cancel_ref.store(true, Ordering::Relaxed);
                        }
                    });
                });

                for (formatted, n) in rx {
                    if let Err(e) = sink.write_raw(&formatted) {
                        cancel.store(true, Ordering::Relaxed);
                        write_result = Err(e);
                        break;
                    }
                    matched_count += n;
                }
            });

            write_result?;
            sink.flush()?;
            return Ok(FilterStats { matched_count });
        }

        // Disable prefix pruning when line transforms, empty queries, or `--header-lines` are
        // active so `--nth`/`--with-nth` cannot false-negative and header lines are skipped
        // from the unfiltered walk order.
        let pruner: Arc<dyn PrefixPruner> =
            if config.has_line_transforms() || plan.is_empty() || config.header_lines > 0 {
                Arc::new(NoopPrefixPruner)
            } else {
                (self.pruner_factory)(&plan)
            };

        let batches = walker.walk_collect(walker_config, pruner.as_ref(), None);
        let (arena, spans) = CorpusArena::from_walked_batches(batches);
        let match_spans = if config.header_lines >= spans.len() {
            &[][..]
        } else {
            &spans[config.header_lines..]
        };
        if match_spans.is_empty() {
            if config.print_query {
                sink.flush()?;
            }
            return Ok(FilterStats { matched_count: 0 });
        }

        if plan.is_empty() {
            let mut ansi_scratch = Vec::new();
            let out_delim = config.output_delimiter;
            let emit_span =
                |sp, ansi_scratch: &mut Vec<u8>, sink: &mut dyn ResultSink| -> io::Result<()> {
                    let raw = arena.get_bytes(sp);
                    let line = if config.ansi {
                        strip_ansi_into(raw, ansi_scratch)
                    } else {
                        raw
                    };
                    sink.write_item(line, out_delim)
                };
            if config.tac {
                for &sp in match_spans.iter().rev() {
                    emit_span(sp, &mut ansi_scratch, sink)?;
                }
            } else {
                for &sp in match_spans {
                    emit_span(sp, &mut ansi_scratch, sink)?;
                }
            }
            sink.flush()?;
            return Ok(FilterStats {
                matched_count: match_spans.len(),
            });
        }

        let tiebreaks = config.effective_tiebreaks(explicit_tiebreak);
        let needs_pathname = tiebreaks.contains(&TiebreakCriterion::Pathname);
        let trim_begin = tiebreaks.contains(&TiebreakCriterion::Begin)
            || tiebreaks.contains(&TiebreakCriterion::End);
        let needs_span = needs_match_span(&tiebreaks);
        let threads = config.resolve_matcher_threads();
        let eval_ctx = EvalCtx {
            plan: &plan,
            scheme: config.scheme,
            needs_pathname,
            trim_begin,
            needs_span,
            evaluator: self.evaluator.as_ref(),
        };

        let mut chunks = if config.has_line_transforms() {
            score_spans_parallel_chunks_transformed(&arena, match_spans, &eval_ctx, config, threads)
        } else {
            score_spans_parallel_chunks(&arena, match_spans, &eval_ctx, threads)
        };

        if chunks.is_empty() {
            if config.print_query {
                sink.flush()?;
            }
            return Ok(FilterStats { matched_count: 0 });
        }

        if config.tac {
            for block in &mut chunks {
                for item in block {
                    item.item_index = u32::MAX - item.item_index;
                }
            }
        }

        let ranked = self.ranker.rank_chunks(chunks, &tiebreaks, config.sort);
        let matched_count = ranked.len();
        emit_scored_results(&arena, &ranked, config, threads, sink)?;

        Ok(FilterStats { matched_count })
    }
}
