//! Unified search core combining `MatcherPool`, `QueryChunkCache`, `ChunkProjection`,
//! and fused parallel L1 top-K selection.
//!
//! Shared identically by both synchronous deterministic sessions and asynchronous
//! background-threaded TUI sessions.

use std::collections::BTreeSet;
use std::ops::Range;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};

use crate::domain::{QueryPlan, ScoredItem, SearchConfig, TiebreakCriterion};
use crate::ingest::{CorpusSnapshot, ItemChunk};
use crate::ports::{PlanEvaluator, QueryCompiler, ResultRanker};
use crate::ranker::topk::TopKHeap;

use super::super::pool::{
    compute_active_threads, split_chunk_ranges, CancelEpoch, MatcherPool, WorkerScratch,
};
use super::cache::{
    decode_rank_index, ActiveMatches, CachedTopK, ChunkMatches, ChunkPayload, PlanId,
    QueryChunkCache, CACHED_TOPK_MAX_ITEMS, DEFAULT_CACHE_MAX_BYTES, MAX_CACHED_PLANS,
};
use super::chunk_scan::{
    eval_single_chunk_item, merge_chunk_parts, scan_chunk_task, PayloadMode, ScanPolicy,
    ScanTaskInput,
};

enum ChunkPlanSource {
    ExactHit(Arc<ChunkMatches>),
    ProvenEmpty,
    NarrowFrom(Arc<ChunkMatches>),
    RawChunk,
}

struct ScanTask {
    chunk: Arc<ItemChunk>,
    input: ScanTaskInput,
}

struct SharedScanJob {
    tasks: Vec<ScanTask>,
    next_task: AtomicUsize,
    results: Vec<Mutex<Option<ChunkMatches>>>,
    plan: QueryPlan,
    policy: ScanPolicy,
    search_cfg: SearchConfig,
    tiebreaks: Vec<TiebreakCriterion>,
    evaluator: Arc<dyn PlanEvaluator>,
    cancel: Arc<CancelEpoch>,
    expected_epoch: u64,
}

/// Core interactive search engine owning `MatcherPool` and `QueryChunkCache`.
pub(crate) struct SearchCore {
    compiler: Arc<dyn QueryCompiler>,
    evaluator: Arc<dyn PlanEvaluator>,
    ranker: Arc<dyn ResultRanker>,
    pool: MatcherPool,
    cache: QueryChunkCache,
    search_cfg: SearchConfig,
    tiebreaks: Vec<TiebreakCriterion>,
    pub(crate) refinement_cache_hits: usize,
}

impl SearchCore {
    pub(crate) fn new(
        compiler: Arc<dyn QueryCompiler>,
        evaluator: Arc<dyn PlanEvaluator>,
        ranker: Arc<dyn ResultRanker>,
        search_cfg: SearchConfig,
        tiebreaks: Vec<TiebreakCriterion>,
        max_threads: usize,
    ) -> Self {
        Self::with_cache_budget(
            compiler,
            evaluator,
            ranker,
            search_cfg,
            tiebreaks,
            max_threads,
            DEFAULT_CACHE_MAX_BYTES,
            MAX_CACHED_PLANS,
        )
    }

    #[allow(clippy::too_many_arguments)]
    pub(crate) fn with_cache_budget(
        compiler: Arc<dyn QueryCompiler>,
        evaluator: Arc<dyn PlanEvaluator>,
        ranker: Arc<dyn ResultRanker>,
        search_cfg: SearchConfig,
        tiebreaks: Vec<TiebreakCriterion>,
        max_threads: usize,
        cache_max_bytes: usize,
        cache_max_plans: usize,
    ) -> Self {
        Self {
            compiler,
            evaluator,
            ranker,
            pool: MatcherPool::new(max_threads),
            cache: QueryChunkCache::new(cache_max_bytes, cache_max_plans),
            search_cfg,
            tiebreaks,
            refinement_cache_hits: 0,
        }
    }

    pub(crate) fn clear_cache(&mut self) {
        self.cache.clear();
    }

    #[cfg(test)]
    pub(crate) fn cache_mut(&mut self) -> &mut QueryChunkCache {
        &mut self.cache
    }

    /// Evaluates `plan` over `snapshot`, materializing at least `desired_k` ranked items
    /// (always folding up to `CACHED_TOPK_MAX_ITEMS = 512` for sorted queries so scrolling and
    /// Backspace revisits hit the L1 top-K cache).
    ///
    /// Returns `None` iff cancelled via `cancel` (`expected_epoch` changed). Completed whole
    /// sealed chunks are committed to `QueryChunkCache` even if a later chunk is cancelled.
    pub(crate) fn evaluate(
        &mut self,
        snapshot: &CorpusSnapshot,
        plan: &QueryPlan,
        desired_k: usize,
        cancel: &Arc<CancelEpoch>,
        expected_epoch: u64,
    ) -> Option<ActiveMatches> {
        if cancel.is_cancelled(expected_epoch) {
            return None;
        }
        if plan.is_empty() {
            return Some(ActiveMatches::AllUnscored {
                total: snapshot.total_items(),
            });
        }

        let sealed_len = snapshot.sealed.len();
        let has_tail = snapshot.tail.is_some();
        if sealed_len == 0 && !has_tail {
            return Some(ActiveMatches::Ranked {
                total: 0,
                ranked_seqs: Arc::from([]),
            });
        }

        let policy = ScanPolicy::for_plan(plan, &self.search_cfg, &self.tiebreaks);
        let classification = self.cache.classify_plan(plan, self.compiler.as_ref());

        // Fast path: full exact hit on sealed corpus with no unsealed tail.
        if let Some(pid) = classification.exact_pid {
            if !has_tail {
                if let Some(fast) = self.try_exact_fast_path(pid, snapshot, policy.mode, desired_k)
                {
                    self.refinement_cache_hits += 1;
                    return Some(fast);
                }
            }
        }

        let use_topk_heap =
            policy.mode != PayloadMode::Indices && desired_k <= CACHED_TOPK_MAX_ITEMS;
        let existing_topk = if use_topk_heap {
            classification
                .exact_pid
                .and_then(|pid| self.cache.get_topk(pid))
                .filter(|tk| tk.sealed_chunks <= sealed_len)
                .cloned()
        } else {
            None
        };
        let scan_sealed_from = existing_topk.as_ref().map_or(0, |tk| tk.sealed_chunks);

        // Plan chunk sources BEFORE creating a new plan slot so LRU plan eviction cannot
        // disturb any superset lookup for this evaluation.
        let total_slots = sealed_len + usize::from(has_tail);
        let mut sources: Vec<ChunkPlanSource> = Vec::with_capacity(total_slots - scan_sealed_from);
        let mut used_cache_for_query = existing_topk.is_some();

        for cid in scan_sealed_from..sealed_len {
            let chunk = &snapshot.sealed[cid];
            if let Some(pid) = classification.exact_pid {
                if let Some(hit) = self.cache.get_chunk(pid, cid as u32) {
                    used_cache_for_query = true;
                    sources.push(ChunkPlanSource::ExactHit(hit));
                    continue;
                }
            }
            let mut best_sup: Option<Arc<ChunkMatches>> = None;
            for &sp in &classification.superset_pids {
                if let Some(cm) = self.cache.peek_chunk(sp, cid as u32) {
                    if best_sup.as_ref().is_none_or(|b| cm.len() < b.len()) {
                        best_sup = Some(cm);
                    }
                }
            }
            if let Some(sup) = best_sup {
                used_cache_for_query = true;
                if sup.is_empty() {
                    sources.push(ChunkPlanSource::ProvenEmpty);
                } else if sup.len() < chunk.len() {
                    sources.push(ChunkPlanSource::NarrowFrom(sup));
                } else {
                    sources.push(ChunkPlanSource::RawChunk);
                }
            } else {
                sources.push(ChunkPlanSource::RawChunk);
            }
        }
        if has_tail {
            sources.push(ChunkPlanSource::RawChunk);
        }

        if used_cache_for_query && sealed_len > 0 {
            self.refinement_cache_hits += 1;
        }

        let pid = classification
            .exact_pid
            .unwrap_or_else(|| self.cache.get_or_create_plan(plan));
        self.cache.pin_plan(pid);
        let out = self.execute_planned_evaluation(
            snapshot,
            plan,
            pid,
            policy,
            desired_k,
            scan_sealed_from,
            existing_topk,
            sources,
            cancel,
            expected_epoch,
        );
        self.cache.unpin_plan();
        out
    }

    fn try_exact_fast_path(
        &mut self,
        pid: PlanId,
        snapshot: &CorpusSnapshot,
        mode: PayloadMode,
        desired_k: usize,
    ) -> Option<ActiveMatches> {
        let sealed_len = snapshot.sealed.len();
        if mode == PayloadMode::Indices {
            let mut chunks: Vec<Arc<[u16]>> = Vec::with_capacity(sealed_len);
            let mut chunk_base_seq: Vec<u32> = Vec::with_capacity(sealed_len);
            let mut prefix_counts: Vec<usize> = Vec::with_capacity(sealed_len);
            let mut running = 0usize;
            for cid in 0..sealed_len {
                let cm = self.cache.get_chunk(pid, cid as u32)?;
                if let ChunkPayload::Indices(ref v) = cm.payload {
                    if !v.is_empty() {
                        running += v.len();
                        chunks.push(Arc::clone(v));
                        chunk_base_seq.push(snapshot.sealed_starts[cid]);
                        prefix_counts.push(running);
                    }
                } else if !cm.is_empty() {
                    return None;
                }
            }
            return Some(ActiveMatches::Indexed {
                total: running,
                chunks: chunks.into(),
                chunk_base_seq: chunk_base_seq.into(),
                prefix_counts: prefix_counts.into(),
            });
        }

        if desired_k <= CACHED_TOPK_MAX_ITEMS {
            let topk = self.cache.get_topk(pid)?;
            if topk.sealed_chunks == sealed_len
                && topk.items.len() >= desired_k.min(topk.total_matches)
            {
                let tac = self.search_cfg.tac;
                let seqs: Vec<u32> = topk
                    .items
                    .iter()
                    .map(|it| decode_rank_index(it.item_index, tac))
                    .collect();
                return Some(ActiveMatches::Ranked {
                    total: topk.total_matches,
                    ranked_seqs: seqs.into(),
                });
            }
        }
        None
    }

    #[allow(clippy::too_many_arguments)]
    fn execute_planned_evaluation(
        &mut self,
        snapshot: &CorpusSnapshot,
        plan: &QueryPlan,
        pid: PlanId,
        policy: ScanPolicy,
        desired_k: usize,
        scan_sealed_from: usize,
        existing_topk: Option<CachedTopK>,
        sources: Vec<ChunkPlanSource>,
        cancel: &Arc<CancelEpoch>,
        expected_epoch: u64,
    ) -> Option<ActiveMatches> {
        let sealed_len = snapshot.sealed.len();
        let has_tail = snapshot.tail.is_some();
        let slot_count = sources.len();

        let mut resolved: Vec<Option<Arc<ChunkMatches>>> = vec![None; slot_count];
        let mut pending_chunks: Vec<(usize, Arc<ItemChunk>, Option<Arc<ChunkMatches>>)> =
            Vec::new();
        let mut scan_items = 0usize;
        let mut scan_bytes = 0u64;

        for (s, src) in sources.into_iter().enumerate() {
            let abs_idx = scan_sealed_from + s;
            let is_tail = has_tail && abs_idx == sealed_len;
            match src {
                ChunkPlanSource::ExactHit(cm) => resolved[s] = Some(cm),
                ChunkPlanSource::ProvenEmpty => {
                    let empty = Arc::new(ChunkMatches::empty());
                    if !is_tail {
                        self.cache
                            .insert_chunk(pid, abs_idx as u32, Arc::clone(&empty));
                    }
                    resolved[s] = Some(empty);
                }
                ChunkPlanSource::NarrowFrom(sup) => {
                    let chunk = if is_tail {
                        Arc::clone(snapshot.tail.as_ref().expect("tail present"))
                    } else {
                        Arc::clone(&snapshot.sealed[abs_idx])
                    };
                    let n_sub = sup.len();
                    let avg_line = chunk.payload_bytes() / (chunk.len().max(1) as u64);
                    scan_items += n_sub;
                    scan_bytes += avg_line.saturating_mul(n_sub as u64);
                    pending_chunks.push((s, chunk, Some(sup)));
                }
                ChunkPlanSource::RawChunk => {
                    let chunk = if is_tail {
                        Arc::clone(snapshot.tail.as_ref().expect("tail present"))
                    } else {
                        Arc::clone(&snapshot.sealed[abs_idx])
                    };
                    scan_items += chunk.len();
                    scan_bytes += chunk.payload_bytes();
                    pending_chunks.push((s, chunk, None));
                }
            }
        }

        if !pending_chunks.is_empty() {
            self.dispatch_pending_chunks(
                pending_chunks,
                scan_items,
                scan_bytes,
                scan_sealed_from,
                sealed_len,
                has_tail,
                pid,
                plan,
                policy,
                cancel,
                expected_epoch,
                &mut resolved,
            );
        }

        if cancel.is_cancelled(expected_epoch) {
            return None;
        }

        let sealed_delta_slots = sealed_len - scan_sealed_from;
        let tail_cm = if has_tail {
            resolved[sealed_delta_slots].clone()
        } else {
            None
        };

        if policy.mode == PayloadMode::Indices {
            return build_indexed_matches(snapshot, scan_sealed_from, resolved);
        }

        let tac = self.search_cfg.tac;
        if desired_k <= CACHED_TOPK_MAX_ITEMS {
            let mut heap = TopKHeap::new(CACHED_TOPK_MAX_ITEMS);
            let mut sealed_total = 0usize;
            if let Some(prev) = existing_topk {
                sealed_total = prev.total_matches;
                heap.merge_slice(&prev.items, &self.tiebreaks);
            }
            for (s, cm_opt) in resolved.iter().enumerate().take(sealed_delta_slots) {
                let cid = scan_sealed_from + s;
                let cm = cm_opt.as_ref()?;
                sealed_total += cm.len();
                cm.fold_into_topk(
                    cid as u32,
                    snapshot.sealed_starts[cid],
                    tac,
                    &self.tiebreaks,
                    &mut heap,
                );
            }

            let sealed_sorted = heap.into_sorted_vec(&self.tiebreaks);
            self.cache.set_topk(
                pid,
                CachedTopK {
                    sealed_chunks: sealed_len,
                    total_matches: sealed_total,
                    items: sealed_sorted.clone(),
                    bytes: 0,
                },
            );

            let (total_matches, final_items) = if let Some(ref tcm) = tail_cm {
                let total = sealed_total + tcm.len();
                if tcm.is_empty() {
                    (total, sealed_sorted)
                } else {
                    let mut final_heap = TopKHeap::new(CACHED_TOPK_MAX_ITEMS);
                    final_heap.merge_slice(&sealed_sorted, &self.tiebreaks);
                    tcm.fold_into_topk(
                        sealed_len as u32,
                        snapshot.tail_base_seq,
                        tac,
                        &self.tiebreaks,
                        &mut final_heap,
                    );
                    (total, final_heap.into_sorted_vec(&self.tiebreaks))
                }
            } else {
                (sealed_total, sealed_sorted)
            };

            let seqs: Vec<u32> = final_items
                .iter()
                .map(|it| decode_rank_index(it.item_index, tac))
                .collect();
            return Some(ActiveMatches::Ranked {
                total: total_matches,
                ranked_seqs: seqs.into(),
            });
        }

        // Full ranking path (`desired_k > 512`: deep scroll, `Bottom`, `SelectAll`, `ToggleAll`).
        let mut chunk_vecs: Vec<Vec<ScoredItem>> = Vec::with_capacity(slot_count);
        let mut total_matches = 0usize;
        for (s, cm_opt) in resolved.into_iter().enumerate() {
            let abs_idx = scan_sealed_from + s;
            let is_tail = has_tail && abs_idx == sealed_len;
            let cm = cm_opt?;
            if cm.is_empty() {
                continue;
            }
            total_matches += cm.len();
            let base_seq = if is_tail {
                snapshot.tail_base_seq
            } else {
                snapshot.sealed_starts[abs_idx]
            };
            let mut v = Vec::with_capacity(cm.len());
            cm.materialize_scored(abs_idx as u32, base_seq, tac, &mut v);
            chunk_vecs.push(v);
        }

        let ranked = self.ranker.rank_chunks(chunk_vecs, &self.tiebreaks, true);
        if !has_tail {
            let top_items: Vec<ScoredItem> =
                ranked.iter().take(CACHED_TOPK_MAX_ITEMS).copied().collect();
            self.cache.set_topk(
                pid,
                CachedTopK {
                    sealed_chunks: sealed_len,
                    total_matches,
                    items: top_items,
                    bytes: 0,
                },
            );
        }
        let seqs: Vec<u32> = ranked
            .iter()
            .map(|it| decode_rank_index(it.item_index, tac))
            .collect();
        Some(ActiveMatches::Ranked {
            total: total_matches,
            ranked_seqs: seqs.into(),
        })
    }

    #[allow(clippy::too_many_arguments)]
    fn dispatch_pending_chunks(
        &mut self,
        pending_chunks: Vec<(usize, Arc<ItemChunk>, Option<Arc<ChunkMatches>>)>,
        scan_items: usize,
        scan_bytes: u64,
        scan_sealed_from: usize,
        sealed_len: usize,
        has_tail: bool,
        pid: PlanId,
        plan: &QueryPlan,
        policy: ScanPolicy,
        cancel: &Arc<CancelEpoch>,
        expected_epoch: u64,
        resolved: &mut [Option<Arc<ChunkMatches>>],
    ) {
        let t_active = compute_active_threads(scan_items, scan_bytes, self.pool.max_threads());
        let mut tasks: Vec<ScanTask> = Vec::with_capacity(pending_chunks.len());
        let split_raw = pending_chunks.len() < 4 * t_active && t_active > 1;
        let target_parts = if split_raw {
            ((4 * t_active) / pending_chunks.len().max(1)).clamp(2, t_active)
        } else {
            1
        };

        let mut part_ranges_by_slot: Vec<(usize, Range<usize>)> =
            Vec::with_capacity(pending_chunks.len());

        for (slot_idx, chunk, narrow) in pending_chunks {
            let first_task = tasks.len();
            match narrow {
                Some(sup) => tasks.push(ScanTask {
                    chunk,
                    input: ScanTaskInput::Narrow(sup),
                }),
                None if split_raw && chunk.len() >= 2 => {
                    for r in split_chunk_ranges(&chunk, target_parts) {
                        tasks.push(ScanTask {
                            chunk: Arc::clone(&chunk),
                            input: ScanTaskInput::Range(r),
                        });
                    }
                }
                None => {
                    let len = chunk.len();
                    tasks.push(ScanTask {
                        chunk,
                        input: ScanTaskInput::Range(0..len),
                    });
                }
            }
            part_ranges_by_slot.push((slot_idx, first_task..tasks.len()));
        }

        let num_tasks = tasks.len();
        let results = (0..num_tasks).map(|_| Mutex::new(None)).collect();
        let job = Arc::new(SharedScanJob {
            tasks,
            next_task: AtomicUsize::new(0),
            results,
            plan: plan.clone(),
            policy,
            search_cfg: self.search_cfg.clone(),
            tiebreaks: self.tiebreaks.clone(),
            evaluator: Arc::clone(&self.evaluator),
            cancel: Arc::clone(cancel),
            expected_epoch,
        });

        let job_run = Arc::clone(&job);
        self.pool.dispatch(
            t_active.min(num_tasks),
            Arc::new(move |_wid, scratch| run_scan_worker(&job_run, scratch)),
        );

        // Commit ONLY chunks where ALL `0..part_count` sub-tasks completed uncancelled.
        for (slot_idx, task_range) in part_ranges_by_slot {
            let abs_idx = scan_sealed_from + slot_idx;
            let is_tail = has_tail && abs_idx == sealed_len;
            let part_count = task_range.len();
            if part_count == 1 {
                let cm_opt = job.results[task_range.start]
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .take();
                if let Some(cm) = cm_opt {
                    let arc = Arc::new(cm);
                    if !is_tail {
                        self.cache
                            .insert_chunk(pid, abs_idx as u32, Arc::clone(&arc));
                    }
                    resolved[slot_idx] = Some(arc);
                }
            } else {
                let mut parts: Vec<ChunkMatches> = Vec::with_capacity(part_count);
                let mut all_ok = true;
                for ti in task_range {
                    if let Some(cm) = job.results[ti]
                        .lock()
                        .unwrap_or_else(|e| e.into_inner())
                        .take()
                    {
                        parts.push(cm);
                    } else {
                        all_ok = false;
                        break;
                    }
                }
                if all_ok {
                    let merged = Arc::new(merge_chunk_parts(parts, policy.mode));
                    if !is_tail {
                        self.cache
                            .insert_chunk(pid, abs_idx as u32, Arc::clone(&merged));
                    }
                    resolved[slot_idx] = Some(merged);
                }
            }
        }
    }

    /// Direct O(|selected| log 4096) probe for `DeselectAll`: returns all canonical `seq`s in
    /// `selected` that match `plan`, without sorting or materializing full matches.
    pub(crate) fn filter_matching_seqs(
        &mut self,
        snapshot: &CorpusSnapshot,
        plan: &QueryPlan,
        selected: &BTreeSet<u32>,
    ) -> Vec<u32> {
        if selected.is_empty() {
            return Vec::new();
        }
        if plan.is_empty() {
            return selected
                .iter()
                .copied()
                .filter(|&seq| seq < snapshot.total_items)
                .collect();
        }

        let exact_pid = self
            .cache
            .classify_plan(plan, self.compiler.as_ref())
            .exact_pid;
        let has_transforms = self.search_cfg.has_line_transforms();
        let mut matched = Vec::new();
        let scratch = self.pool.coord_scratch_mut();

        for &seq in selected {
            let Some((cid_opt, chunk, local_idx)) = snapshot.locate_seq_with_cid(seq) else {
                continue;
            };
            if let (Some(pid), Some(cid)) = (exact_pid, cid_opt) {
                if let Some(cm) = self.cache.peek_chunk(pid, cid) {
                    if cm.payload.contains_local_idx(local_idx as u16) {
                        matched.push(seq);
                    }
                    continue;
                }
            }
            if eval_single_chunk_item(
                chunk,
                local_idx,
                plan,
                &self.search_cfg,
                &self.tiebreaks,
                has_transforms,
                self.evaluator.as_ref(),
                scratch,
            ) {
                matched.push(seq);
            }
        }
        matched
    }
}

fn build_indexed_matches(
    snapshot: &CorpusSnapshot,
    scan_sealed_from: usize,
    resolved: Vec<Option<Arc<ChunkMatches>>>,
) -> Option<ActiveMatches> {
    let sealed_len = snapshot.sealed.len();
    let has_tail = snapshot.tail.is_some();
    let mut chunks: Vec<Arc<[u16]>> = Vec::with_capacity(resolved.len());
    let mut chunk_base_seq: Vec<u32> = Vec::with_capacity(resolved.len());
    let mut prefix_counts: Vec<usize> = Vec::with_capacity(resolved.len());
    let mut running = 0usize;

    for (s, cm_opt) in resolved.into_iter().enumerate() {
        let abs_idx = scan_sealed_from + s;
        let is_tail = has_tail && abs_idx == sealed_len;
        let cm = cm_opt?;
        if let ChunkPayload::Indices(ref v) = cm.payload {
            if !v.is_empty() {
                running += v.len();
                chunks.push(Arc::clone(v));
                chunk_base_seq.push(if is_tail {
                    snapshot.tail_base_seq
                } else {
                    snapshot.sealed_starts[abs_idx]
                });
                prefix_counts.push(running);
            }
        }
    }
    Some(ActiveMatches::Indexed {
        total: running,
        chunks: chunks.into(),
        chunk_base_seq: chunk_base_seq.into(),
        prefix_counts: prefix_counts.into(),
    })
}

fn run_scan_worker(job: &SharedScanJob, scratch: &mut WorkerScratch) {
    loop {
        if job.cancel.is_cancelled(job.expected_epoch) {
            return;
        }
        let ti = job.next_task.fetch_add(1, Ordering::Relaxed);
        if ti >= job.tasks.len() {
            return;
        }
        let task = &job.tasks[ti];
        let res = scan_chunk_task(
            &task.chunk,
            &task.input,
            &job.plan,
            job.policy,
            &job.search_cfg,
            &job.tiebreaks,
            job.evaluator.as_ref(),
            &job.cancel,
            job.expected_epoch,
            scratch,
        );
        if let Some(cm) = res {
            *job.results[ti].lock().unwrap_or_else(|e| e.into_inner()) = Some(cm);
        }
    }
}
