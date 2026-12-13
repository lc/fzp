use std::io::{self, Read};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{mpsc, Mutex};

use crate::domain::{QueryPlan, ScoredItem, SearchConfig};
use crate::ingest::{read_delimited_slab, stream_reader_passthrough, CorpusArena};
use crate::ports::{PlanEvaluator, ResultRanker, ResultSink};

use super::emit::emit_scored_results;
use super::filter::FilterStats;
use super::scan::SlabScanSpec;

/// Target size for delimiter-aligned slabs dispatched from the reader thread.
const PIPE_SLAB_BYTES: usize = 1024 * 1024;

/// Start transformed scans on several workers before a short input reaches EOF.
/// Larger slabs amortize queue and allocation costs once all workers have work.
const INITIAL_TRANSFORM_SLAB_BYTES: usize = 128 * 1024;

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
    plan: &QueryPlan,
    evaluator: &dyn PlanEvaluator,
    ranker: &dyn ResultRanker,
    mut reader: R,
    query: &str,
    config: &SearchConfig,
    explicit_tiebreak: bool,
    sink: &mut dyn ResultSink,
) -> io::Result<FilterStats> {
    // Previously buffered modes must produce no partial output on a read failure.
    let print_early = config.is_fast_filter_eligible();
    if config.print_query && print_early {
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
    let threads = config.resolve_matcher_threads().clamp(1, 16);
    let delim = config.delimiter;
    let transformed = config.has_line_transforms();
    let scan_spec = SlabScanSpec::new(plan, config, evaluator, &tiebreaks);

    // Bounded in-flight queue applies backpressure to fast pipe producers.
    let max_in_flight = (threads * 2).max(4);
    let (job_tx, job_rx) = mpsc::sync_channel::<PipeSlabJob>(max_in_flight);
    let job_rx = Mutex::new(job_rx);
    let (recycle_tx, recycle_rx) = mpsc::sync_channel::<Vec<u8>>(max_in_flight + 4);
    let (done_tx, done_rx) = mpsc::channel::<PipeSlabDone>();
    let cancel = AtomicBool::new(false);

    let mut read_error: Option<io::Error> = None;

    std::thread::scope(|s| {
        let spawn_worker = || {
            let rx_ref = &job_rx;
            let recycle_out = recycle_tx.clone();
            let done_out = done_tx.clone();
            let cancel_ref = &cancel;
            s.spawn(move || {
                let mut worker = scan_spec.worker();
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
                    let mut items = worker.scan_range(&job.slab, 0, 0).into_flat_vec();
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
        };

        // Non-zero fill forces physical page faults now rather than inside kernel `copyout`.
        let mut read_buf = vec![1u8; PIPE_READ_BUF_BYTES];
        let mut carry: Vec<u8> = Vec::new();
        let mut seq_id: usize = 0;

        loop {
            let target = if transformed && threads > 1 && seq_id < threads {
                INITIAL_TRANSFORM_SLAB_BYTES
            } else {
                PIPE_SLAB_BYTES
            };
            let mut slab = if let Ok(mut recycled) = recycle_rx.try_recv() {
                recycled.clear();
                recycled.reserve(target.max(carry.len()));
                recycled.extend_from_slice(&carry);
                carry.clear();
                recycled
            } else {
                let mut v = Vec::with_capacity(target.max(carry.len()));
                v.extend_from_slice(&carry);
                carry.clear();
                v
            };

            match read_delimited_slab(
                &mut reader,
                delim,
                target,
                &mut read_buf,
                &mut slab,
                &mut carry,
            ) {
                Ok(hit_eof) => {
                    if !slab.is_empty() {
                        // A short pipe may never fill a second slab. Start at most
                        // one worker per job until the pool reaches its limit.
                        if seq_id < threads {
                            spawn_worker();
                        }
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
        drop(done_tx);
        drop(recycle_tx);
    });

    if let Some(err) = read_error {
        return Err(err);
    }

    if config.print_query && !print_early {
        sink.write_item(query.as_bytes(), config.output_delimiter)?;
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
            let rank = item.item_index.saturating_add(base);
            item.item_index = if config.tac { u32::MAX - rank } else { rank };
        }
        global_rank_base = global_rank_base.saturating_add(count);
        slabs.push(done.retained_slab);
        chunks.push(done.items);
    }

    let arena = CorpusArena::from_slabs(slabs);
    let ranked = ranker.rank_chunks(chunks, &tiebreaks, config.sort);
    let matched_count = ranked.len();
    emit_scored_results(&arena, &ranked, config, sink)?;

    Ok(FilterStats { matched_count })
}
