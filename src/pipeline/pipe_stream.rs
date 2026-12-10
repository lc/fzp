use std::io::{self, Read};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{mpsc, Mutex};

use crate::domain::{ScoredItem, SearchConfig, TiebreakCriterion};
use crate::ingest::{read_delimited_slab, stream_reader_passthrough, CorpusArena};
use crate::ports::{CorpusStore, PlanEvaluator, QueryCompiler, ResultRanker, ResultSink};

use super::emit::emit_ranked_slices;
use super::filter::FilterStats;
use super::scan::{
    make_scored_item, needs_match_span, pick_rare_jump_anchor, scan_slab_range, FastScanScratch,
    ItemLoc, SegmentedCollector, SlabScanSpec,
};

/// Target size for delimiter-aligned slabs dispatched from the reader thread.
const PIPE_SLAB_BYTES: usize = 1024 * 1024;

/// Pre-faulted read buffer size; reading here before copying into a new slab
/// avoids XNU `copyout` page faults while holding `PIPE_LOCK`.
const PIPE_READ_BUF_BYTES: usize = 64 * 1024;

struct PipeSlabJob {
    seq_id: usize,
    slab: Vec<u8>,
}

struct PipeSlabDone {
    seq_id: usize,
    retained_slab: Vec<u8>,
    items: Vec<ScoredItem>,
}

/// Overlapped streaming pipe filter with a persistent worker pool, bounded
/// in-flight queue, `EINTR` retry, error propagation, and low-density slab compaction.
#[allow(clippy::too_many_arguments)]
pub(super) fn filter_reader_streaming<R: Read>(
    compiler: &dyn QueryCompiler,
    evaluator: &dyn PlanEvaluator,
    ranker: &dyn ResultRanker,
    mut reader: R,
    query: &str,
    config: &SearchConfig,
    explicit_tiebreak: bool,
    sink: &mut dyn ResultSink,
) -> io::Result<FilterStats> {
    let plan = compiler.compile(query, config);

    if config.print_query {
        sink.write_item(query.as_bytes(), config.output_delimiter)?;
    }

    if plan.is_empty() {
        let matched =
            stream_reader_passthrough(reader, config.delimiter, config.output_delimiter, sink)?;
        if matched == 0 && config.print_query {
            sink.flush()?;
        }
        return Ok(FilterStats {
            matched_count: matched,
        });
    }

    let tiebreaks = config.effective_tiebreaks(explicit_tiebreak);
    let needs_pathname = tiebreaks.contains(&TiebreakCriterion::Pathname);
    let trim_begin = tiebreaks.contains(&TiebreakCriterion::Begin)
        || tiebreaks.contains(&TiebreakCriterion::End);
    let needs_span = needs_match_span(&tiebreaks);
    let threads = config.resolve_matcher_threads().clamp(1, 16);
    let delim = config.delimiter;
    let scan_spec = SlabScanSpec {
        delim,
        rare_anchor: pick_rare_jump_anchor(&plan, delim),
        plan: &plan,
        scheme: config.scheme,
        needs_span,
        evaluator,
    };

    // Bounded in-flight queue applies backpressure to fast pipe producers.
    let max_in_flight = (threads * 2).max(4);
    let (job_tx, job_rx) = mpsc::sync_channel::<PipeSlabJob>(max_in_flight);
    let job_rx = Mutex::new(job_rx);
    let (recycle_tx, recycle_rx) = mpsc::sync_channel::<Vec<u8>>(max_in_flight + 4);
    let (done_tx, done_rx) = mpsc::channel::<PipeSlabDone>();
    let cancel = AtomicBool::new(false);

    let mut read_error: Option<io::Error> = None;

    std::thread::scope(|s| {
        for _ in 0..threads {
            let rx_ref = &job_rx;
            let recycle_out = recycle_tx.clone();
            let done_out = done_tx.clone();
            let cancel_ref = &cancel;
            s.spawn(move || {
                let mut bufs = FastScanScratch::new();
                loop {
                    let job = {
                        let g = rx_ref.lock().unwrap();
                        g.recv()
                    };
                    let Ok(mut job) = job else {
                        break;
                    };
                    if cancel_ref.load(Ordering::Relaxed) {
                        continue;
                    }
                    let mut collector = SegmentedCollector::<ScoredItem>::new();
                    let mut local_rank: u32 = 0;
                    scan_slab_range(
                        &job.slab,
                        0,
                        job.slab.len(),
                        &scan_spec,
                        &mut bufs,
                        &mut collector,
                        |off, line, is_ascii, tm, col| {
                            col.push(make_scored_item(
                                line,
                                is_ascii,
                                tm,
                                needs_pathname,
                                trim_begin,
                                ItemLoc {
                                    item_index: local_rank,
                                    slab_id: 0,
                                    offset: off,
                                },
                            ));
                            local_rank = local_rank.saturating_add(1);
                        },
                    );
                    let mut items = collector.into_flat_vec();
                    if items.is_empty() {
                        if job.slab.capacity() <= 2 * PIPE_SLAB_BYTES {
                            job.slab.clear();
                            let _ = recycle_out.try_send(job.slab);
                        }
                        continue;
                    }

                    // Below 25% match density, compact surviving slices and recycle the source
                    // slab. Slabs grown above 2 * PIPE_SLAB_BYTES (from a single huge line) are
                    // dropped instead of pinned in the recycle pool.
                    let matched_bytes: usize = items.iter().map(|it| it.item_len as usize).sum();
                    let retained_slab = if matched_bytes.saturating_mul(4) < job.slab.len() {
                        let mut compact = Vec::with_capacity(matched_bytes);
                        for it in &mut items {
                            let st = it.offset as usize;
                            let en = st + it.item_len as usize;
                            let new_off = compact.len() as u32;
                            compact.extend_from_slice(&job.slab[st..en]);
                            it.offset = new_off;
                        }
                        if job.slab.capacity() <= 2 * PIPE_SLAB_BYTES {
                            job.slab.clear();
                            let _ = recycle_out.try_send(job.slab);
                        }
                        compact
                    } else {
                        job.slab
                    };

                    let _ = done_out.send(PipeSlabDone {
                        seq_id: job.seq_id,
                        retained_slab,
                        items,
                    });
                }
            });
        }
        drop(done_tx);
        drop(recycle_tx);

        // Non-zero fill forces physical page faults now rather than inside kernel `copyout`.
        let mut read_buf = vec![1u8; PIPE_READ_BUF_BYTES];
        let mut carry: Vec<u8> = Vec::new();
        let mut seq_id: usize = 0;

        loop {
            let mut slab = if let Ok(mut recycled) = recycle_rx.try_recv() {
                recycled.clear();
                recycled.extend_from_slice(&carry);
                carry.clear();
                recycled
            } else {
                let mut v = Vec::with_capacity(PIPE_SLAB_BYTES.max(carry.len()));
                v.extend_from_slice(&carry);
                carry.clear();
                v
            };

            match read_delimited_slab(
                &mut reader,
                delim,
                PIPE_SLAB_BYTES,
                &mut read_buf,
                &mut slab,
                &mut carry,
            ) {
                Ok(hit_eof) => {
                    if !slab.is_empty() {
                        let cur_seq = seq_id;
                        seq_id += 1;
                        if job_tx
                            .send(PipeSlabJob {
                                seq_id: cur_seq,
                                slab,
                            })
                            .is_err()
                        {
                            break;
                        }
                    }
                    if hit_eof {
                        break;
                    }
                }
                Err(e) => {
                    cancel.store(true, Ordering::Relaxed);
                    read_error = Some(e);
                    break;
                }
            }
        }

        drop(job_tx);
    });

    if let Some(err) = read_error {
        return Err(err);
    }

    let mut completed: Vec<PipeSlabDone> = done_rx.into_iter().collect();
    if completed.is_empty() {
        if config.print_query {
            sink.flush()?;
        }
        return Ok(FilterStats { matched_count: 0 });
    }

    // Restore input slab order and stamp contiguous slab IDs and dense input ranks.
    completed.sort_unstable_by_key(|d| d.seq_id);

    let mut slabs: Vec<Vec<u8>> = Vec::with_capacity(completed.len());
    let mut chunks: Vec<Vec<ScoredItem>> = Vec::with_capacity(completed.len());
    let mut global_rank_base: u32 = 0;

    for mut done in completed {
        debug_assert!(!done.items.is_empty());
        let final_slab_id = slabs.len() as u32;
        let base = global_rank_base;
        let count = done.items.len() as u32;
        for item in &mut done.items {
            item.slab_id = final_slab_id;
            item.item_index = item.item_index.saturating_add(base);
        }
        global_rank_base = global_rank_base.saturating_add(count);
        slabs.push(done.retained_slab);
        chunks.push(done.items);
    }

    let arena = CorpusArena::from_slabs(slabs);
    let ranked = ranker.rank_chunks(chunks, &tiebreaks, config.sort);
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
