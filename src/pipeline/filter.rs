use std::io::{self, Read};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{mpsc, Arc};

use crate::domain::{
    QueryPlan, ScoreScheme, Scored16, Scored24, ScoredItem, SearchConfig, TermMatch,
    TiebreakCriterion, WalkerConfig,
};
use crate::ingest::CorpusArena;
use crate::matcher::simd::{find_byte, trimmed_char_len_ascii_hint};
use crate::matcher::smith_waterman::compute_pathname_len;
use crate::ports::{
    CorpusStore, OsDirReader, PlanEvaluator, PrefixPruner, QueryCompiler, ResultRanker, ResultSink,
};
use crate::walker::ParallelWalker;

use super::emit::emit_ranked_slices;
use super::pipe_stream;
use super::scan::{
    make_scored_item, pick_rare_jump_anchor, scan_slab_parallel, scan_slab_range,
    score_spans_parallel_chunks, RareJumpAnchor,
};

/// Factory that builds a directory `PrefixPruner` from a compiled `QueryPlan`.
pub type PrunerFactory = Arc<dyn Fn(&QueryPlan) -> Arc<dyn PrefixPruner> + Send + Sync>;

/// Summary counts returned by a filter run.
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

        if plan.is_empty() {
            return self.passthrough_corpus(corpus, config, sink);
        }

        let tiebreaks = config.effective_tiebreaks(explicit_tiebreak);
        let threads = resolve_matcher_threads(config).max(1);
        let delim = config.delimiter;
        let scheme = config.scheme;
        let rare_anchor = pick_rare_jump_anchor(&plan, delim);

        // Single-slab corpora under 4 GiB can use compact score records when the ranker supports them.
        if corpus.slab_count() == 1
            && config.sort
            && self.ranker.supports_compact_single_slab()
            && corpus.slab_bytes(0).len() <= u32::MAX as usize
        {
            let slab = corpus.slab_bytes(0);
            if slab.is_empty() {
                return Ok(FilterStats { matched_count: 0 });
            }
            if is_length_only_tiebreak(&tiebreaks) {
                return self.filter_single_slab_compact(
                    slab,
                    &plan,
                    scheme,
                    delim,
                    config.output_delimiter,
                    rare_anchor,
                    false,
                    threads,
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
                return self.filter_single_slab_compact(
                    slab,
                    &plan,
                    scheme,
                    delim,
                    config.output_delimiter,
                    rare_anchor,
                    true,
                    threads,
                    sink,
                    |off, line, is_ascii, tm| Scored24 {
                        score: tm.score,
                        offset: off,
                        item_len: line.len() as u32,
                        sort_len: trimmed_char_len_ascii_hint(line, is_ascii),
                        pathname_key: compute_pathname_key(line, tm.begin),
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

        let mut all_chunks: Vec<Vec<ScoredItem>> = Vec::new();
        let mut global_rank_base: u32 = 0;

        for slab_id in 0..corpus.slab_count() {
            let slab = corpus.slab_bytes(slab_id);
            if slab.is_empty() {
                continue;
            }

            let eval = self.evaluator.as_ref();
            let plan_ref = &plan;
            let slab_id_u32 = slab_id as u32;
            let slot_blocks = scan_slab_parallel::<ScoredItem, _>(
                slab,
                delim,
                threads,
                |start, end, scratch, lines_buf, batch_out, collector| {
                    let mut local_rank: u32 = 0;
                    scan_slab_range(
                        slab,
                        start,
                        end,
                        delim,
                        rare_anchor,
                        plan_ref,
                        scheme,
                        needs_span,
                        eval,
                        scratch,
                        lines_buf,
                        batch_out,
                        collector,
                        |off, line, is_ascii, tm, col| {
                            col.push(make_scored_item(
                                line,
                                is_ascii,
                                tm,
                                needs_pathname,
                                trim_begin,
                                local_rank,
                                slab_id_u32,
                                off,
                            ));
                            local_rank = local_rank.saturating_add(1);
                        },
                    );
                },
            );

            // Assign strictly increasing dense input indices across chunks and slabs.
            for chunk_blocks in slot_blocks {
                let chunk_base = global_rank_base;
                let mut chunk_count: u32 = 0;
                for mut block in chunk_blocks {
                    chunk_count = chunk_count.saturating_add(block.len() as u32);
                    if chunk_base != 0 {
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
            return Ok(FilterStats { matched_count: 0 });
        }

        let ranked = self.ranker.rank_chunks(all_chunks, &tiebreaks, config.sort);
        let matched_count = ranked.len();
        emit_ranked_slices(
            &ranked,
            |it| corpus.get_bytes(it.span()),
            |it| it.item_len as usize,
            config.output_delimiter,
            threads,
            sink,
        )?;

        Ok(FilterStats { matched_count })
    }

    #[allow(clippy::too_many_arguments)]
    fn filter_single_slab_compact<T, FBuild, FRank, FSpan>(
        &self,
        slab: &[u8],
        plan: &QueryPlan,
        scheme: ScoreScheme,
        delim: u8,
        out_delim: u8,
        rare_anchor: Option<RareJumpAnchor>,
        needs_span: bool,
        threads: usize,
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
        let eval = self.evaluator.as_ref();
        let build_ref = &build_item;
        let slot_blocks = scan_slab_parallel::<T, _>(
            slab,
            delim,
            threads,
            |start, end, scratch, lines_buf, batch_out, collector| {
                scan_slab_range(
                    slab,
                    start,
                    end,
                    delim,
                    rare_anchor,
                    plan,
                    scheme,
                    needs_span,
                    eval,
                    scratch,
                    lines_buf,
                    batch_out,
                    collector,
                    |off, line, is_ascii, tm, col| {
                        col.push(build_ref(off, line, is_ascii, tm));
                    },
                );
            },
        );
        let all_chunks: Vec<Vec<T>> = slot_blocks.into_iter().flatten().collect();

        if all_chunks.is_empty() {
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
            out_delim,
            threads,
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

    fn passthrough_corpus(
        &self,
        corpus: &dyn CorpusStore,
        config: &SearchConfig,
        sink: &mut dyn ResultSink,
    ) -> io::Result<FilterStats> {
        if corpus.total_bytes() == 0 {
            return Ok(FilterStats { matched_count: 0 });
        }

        let delim = config.delimiter;
        let out_delim = config.output_delimiter;

        if delim == out_delim {
            let mut last_byte: Option<u8> = None;
            let mut matched = 0usize;
            for slab_id in 0..corpus.slab_count() {
                let slab = corpus.slab_bytes(slab_id);
                if slab.is_empty() {
                    continue;
                }
                sink.write_raw(slab)?;
                matched = 1;
                last_byte = slab.last().copied();
            }
            if let Some(b) = last_byte {
                if b != out_delim {
                    sink.write_raw(&[out_delim])?;
                }
            }
            sink.flush()?;
            return Ok(FilterStats {
                matched_count: matched,
            });
        }

        let mut count = 0usize;
        for slab_id in 0..corpus.slab_count() {
            let slab = corpus.slab_bytes(slab_id);
            let mut pos = 0usize;
            while pos < slab.len() {
                let rem = &slab[pos..];
                let end = match find_byte(rem, delim) {
                    Some(rel) => pos + rel,
                    None => slab.len(),
                };
                sink.write_item(&slab[pos..end], out_delim)?;
                count += 1;
                pos = if end < slab.len() { end + 1 } else { slab.len() };
            }
        }
        sink.flush()?;
        Ok(FilterStats {
            matched_count: count,
        })
    }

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
        let pruner = (self.pruner_factory)(&plan);
        let walker = ParallelWalker::new(os_reader);

        // Empty query: stream formatted batches over a bounded channel to overlap walk and writes.
        if plan.is_empty() {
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

        let batches = walker.walk_collect(walker_config, pruner.as_ref(), None);
        let (arena, spans) = CorpusArena::from_walked_batches(batches);
        if spans.is_empty() {
            return Ok(FilterStats { matched_count: 0 });
        }

        let tiebreaks = config.effective_tiebreaks(explicit_tiebreak);
        let needs_pathname = tiebreaks.contains(&TiebreakCriterion::Pathname);
        let trim_begin = tiebreaks.contains(&TiebreakCriterion::Begin)
            || tiebreaks.contains(&TiebreakCriterion::End);
        let needs_span = needs_match_span(&tiebreaks);
        let scheme = config.scheme;
        let threads = resolve_matcher_threads(config).max(1);

        let chunks = score_spans_parallel_chunks(
            &arena,
            &spans,
            &plan,
            scheme,
            needs_pathname,
            trim_begin,
            needs_span,
            self.evaluator.as_ref(),
            threads,
        );

        if chunks.is_empty() {
            return Ok(FilterStats { matched_count: 0 });
        }

        let ranked = self.ranker.rank_chunks(chunks, &tiebreaks, config.sort);
        let matched_count = ranked.len();
        emit_ranked_slices(
            &ranked,
            |it| arena.get_bytes(it.span()),
            |it| it.item_len as usize,
            config.output_delimiter,
            threads,
            sink,
        )?;

        Ok(FilterStats { matched_count })
    }
}

#[inline]
pub(super) fn resolve_matcher_threads(config: &SearchConfig) -> usize {
    config.matcher_threads.unwrap_or_else(|| {
        std::thread::available_parallelism()
            .map(|n| n.get())
            .unwrap_or(4)
    })
}

#[inline]
fn leading_ascii_ws(line: &[u8]) -> u32 {
    if line.is_empty() || line[0] > b' ' {
        return 0;
    }
    let mut lead = 0usize;
    while lead < line.len() && line[lead].is_ascii_whitespace() {
        lead += 1;
    }
    lead as u32
}

/// Adjust match end for `begin`/`end` tiebreaks to match `fzf`, which subtracts
/// leading ASCII whitespace up to `begin` from `match_end` while keeping raw
/// byte offsets for `pathname`.
#[inline]
pub(super) fn adjust_span_for_tiebreak(
    line: &[u8],
    begin: u32,
    end: u32,
    trim_end: bool,
) -> (u32, u32) {
    if !trim_end || line.is_empty() || line[0] > b' ' {
        return (begin, end);
    }
    let lead = leading_ascii_ws(line).min(begin);
    (begin, end.saturating_sub(lead))
}

#[inline]
pub(super) fn needs_match_span(tiebreaks: &[TiebreakCriterion]) -> bool {
    tiebreaks.iter().any(|t| {
        matches!(
            t,
            TiebreakCriterion::Begin | TiebreakCriterion::End | TiebreakCriterion::Pathname
        )
    })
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
            | [TiebreakCriterion::Pathname, TiebreakCriterion::Length, TiebreakCriterion::Index]
    )
}

#[inline]
fn compute_pathname_key(bytes: &[u8], match_begin: u32) -> u32 {
    let base_len = compute_pathname_len(bytes);
    let base_start = (bytes.len() as u32).saturating_sub(base_len);
    if match_begin >= base_start {
        match_begin - base_start
    } else {
        u32::MAX
    }
}
