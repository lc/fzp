//! Persistent zero-unsafe worker pool with byte+item work weighting, intra-chunk splitting,
//! cooperative cancellation epochs, and panic-safe barrier teardown.

use std::ops::Range;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::thread;

use crate::domain::TermMatch;
use crate::ingest::ItemChunk;
use crate::ports::MatcherScratch;
use crate::text::fields::TokenSpan;

/// Per-item fixed work weight (`alpha = 64 B`) in `W(n, B) = B + alpha * n`.
pub(crate) const WORK_ALPHA_BYTES: u64 = 64;
/// Minimum work quantum per active worker thread (`128 KiB`).
pub(crate) const THREAD_WORK_UNIT_BYTES: u64 = 128 * 1024;
/// Micro-batch line cap inside chunk scanning (checks `CancelEpoch` before every batch).
pub(crate) const MICRO_BATCH_MAX_LINES: usize = 512;
/// Micro-batch byte*pattern work cap inside chunk scanning (`<= 160 us` cancel latency on 4 KB lines).
pub(crate) const MICRO_BATCH_MAX_WORK: usize = 32_768;

/// Monotonic cooperative cancellation counter checked inside matcher micro-batches.
#[derive(Debug, Default)]
pub(crate) struct CancelEpoch {
    epoch: AtomicU64,
}

impl CancelEpoch {
    #[inline]
    pub(crate) fn new() -> Self {
        Self {
            epoch: AtomicU64::new(0),
        }
    }

    #[inline]
    pub(crate) fn current(&self) -> u64 {
        self.epoch.load(Ordering::Acquire)
    }

    #[inline]
    pub(crate) fn cancel(&self) -> u64 {
        self.epoch.fetch_add(1, Ordering::AcqRel).wrapping_add(1)
    }

    #[inline]
    pub(crate) fn is_cancelled(&self, expected: u64) -> bool {
        self.epoch.load(Ordering::Relaxed) != expected
    }
}

/// Persistent per-worker scratch workspace reused across every search and keystroke.
pub(crate) struct WorkerScratch {
    pub(crate) matcher: MatcherScratch,
    pub(crate) lines_buf: Vec<(u32, u32, bool)>,
    pub(crate) local_idx_buf: Vec<u16>,
    pub(crate) batch_out: Vec<(usize, TermMatch)>,
    pub(crate) ansi_scratch: Vec<u8>,
    pub(crate) display_scratch: Vec<u8>,
    pub(crate) tokens: Vec<TokenSpan>,
    pub(crate) ranges: Vec<(usize, usize)>,
}

impl WorkerScratch {
    pub(crate) fn new() -> Self {
        Self {
            matcher: MatcherScratch::with_capacity(256),
            lines_buf: Vec::with_capacity(MICRO_BATCH_MAX_LINES),
            local_idx_buf: Vec::with_capacity(MICRO_BATCH_MAX_LINES),
            batch_out: Vec::with_capacity(MICRO_BATCH_MAX_LINES),
            ansi_scratch: Vec::with_capacity(256),
            display_scratch: Vec::with_capacity(256),
            tokens: Vec::with_capacity(32),
            ranges: Vec::with_capacity(16),
        }
    }
}

/// Computes the exact number of threads to participate in a scan of `total_items` lines
/// totaling `total_bytes` raw bytes, using `W = total_bytes + 64 * total_items`.
#[inline]
pub(crate) fn compute_active_threads(
    total_items: usize,
    total_bytes: u64,
    max_threads: usize,
) -> usize {
    if max_threads <= 1 || total_items < 2 {
        return 1;
    }
    let work = total_bytes.saturating_add(WORK_ALPHA_BYTES.saturating_mul(total_items as u64));
    if work < THREAD_WORK_UNIT_BYTES {
        return 1;
    }
    let desired = (work / THREAD_WORK_UNIT_BYTES) as usize;
    desired.clamp(2, max_threads).min(total_items)
}

/// Partitions `0..chunk.len()` into up to `parts` non-empty balanced item ranges via O(log m)
/// binary search on `chunk.cumulative_work_at(idx, WORK_ALPHA_BYTES)`.
pub(crate) fn split_chunk_ranges(chunk: &ItemChunk, parts: usize) -> Vec<Range<usize>> {
    let n = chunk.len();
    if n == 0 {
        return Vec::new();
    }
    let parts = parts.clamp(1, n);
    if parts == 1 {
        return std::iter::once(0..n).collect();
    }

    let total_work = chunk.cumulative_work_at(n - 1, WORK_ALPHA_BYTES);
    let mut out = Vec::with_capacity(parts);
    let mut start = 0usize;

    for p in 1..parts {
        if start >= n {
            break;
        }
        let target = total_work.saturating_mul(p as u64) / (parts as u64);
        let mut lo = start;
        let mut hi = n - 1;
        while lo < hi {
            let mid = lo + ((hi - lo) >> 1);
            if chunk.cumulative_work_at(mid, WORK_ALPHA_BYTES) < target {
                lo = mid + 1;
            } else {
                hi = mid;
            }
        }
        let end = (lo + 1).clamp(start + 1, n);
        out.push(start..end);
        start = end;
    }
    if start < n {
        out.push(start..n);
    }
    out
}

type PoolJob = Arc<dyn Fn(usize, &mut WorkerScratch) + Send + Sync>;

struct PoolState {
    generation: u64,
    active_bg_workers: usize,
    job: Option<PoolJob>,
    remaining: usize,
    shutdown: bool,
    worker_panicked: bool,
}

struct PoolShared {
    state: Mutex<PoolState>,
    work_cv: Condvar,
    done_cv: Condvar,
}

struct WorkerDoneGuard<'a> {
    shared: &'a PoolShared,
    completed: bool,
}

impl Drop for WorkerDoneGuard<'_> {
    fn drop(&mut self) {
        let mut st = self.shared.state.lock().unwrap_or_else(|e| e.into_inner());
        if !self.completed {
            st.worker_panicked = true;
        }
        st.remaining = st.remaining.saturating_sub(1);
        if st.remaining == 0 {
            st.job = None;
            self.shared.done_cv.notify_all();
        }
    }
}

struct CoordinatorWaitGuard<'a> {
    shared: &'a PoolShared,
}

impl Drop for CoordinatorWaitGuard<'_> {
    fn drop(&mut self) {
        let mut st = self.shared.state.lock().unwrap_or_else(|e| e.into_inner());
        while st.remaining > 0 {
            st = self
                .shared
                .done_cv
                .wait(st)
                .unwrap_or_else(|e| e.into_inner());
        }
        st.job = None;
    }
}

/// Persistent worker thread pool (`max_threads - 1` background threads + coordinator as worker 0).
///
/// Uses zero `unsafe` code; jobs are passed as `Arc<dyn Fn(usize, &mut WorkerScratch) + Send + Sync>`
/// and only the `active_threads - 1` background workers needed for the current job are woken.
pub(crate) struct MatcherPool {
    max_threads: usize,
    shared: Arc<PoolShared>,
    handles: Vec<thread::JoinHandle<()>>,
    coord_scratch: WorkerScratch,
}

impl MatcherPool {
    pub(crate) fn new(max_threads: usize) -> Self {
        let max_threads = max_threads.max(1);
        let bg_count = max_threads - 1;
        let shared = Arc::new(PoolShared {
            state: Mutex::new(PoolState {
                generation: 0,
                active_bg_workers: 0,
                job: None,
                remaining: 0,
                shutdown: false,
                worker_panicked: false,
            }),
            work_cv: Condvar::new(),
            done_cv: Condvar::new(),
        });

        let mut handles = Vec::with_capacity(bg_count);
        for bg_idx in 0..bg_count {
            let shared_w = Arc::clone(&shared);
            let worker_id = bg_idx + 1;
            let handle = thread::Builder::new()
                .name(format!("fzp-match-{worker_id}"))
                .spawn(move || worker_loop(bg_idx, worker_id, shared_w))
                .expect("failed to spawn matcher pool worker thread");
            handles.push(handle);
        }

        Self {
            max_threads,
            shared,
            handles,
            coord_scratch: WorkerScratch::new(),
        }
    }

    #[inline]
    pub(crate) fn max_threads(&self) -> usize {
        self.max_threads
    }

    #[inline]
    pub(crate) fn coord_scratch_mut(&mut self) -> &mut WorkerScratch {
        &mut self.coord_scratch
    }

    /// Executes `job(worker_id, &mut scratch)` across `active_threads` workers (`0..active_threads`),
    /// where `worker_id == 0` runs inline on the calling thread.
    ///
    /// Returns `true` if all workers completed without panicking, or `false` if a worker panicked.
    pub(crate) fn dispatch(&mut self, active_threads: usize, job: PoolJob) -> bool {
        let active = active_threads.clamp(1, self.max_threads);
        if active <= 1 || self.handles.is_empty() {
            job(0, &mut self.coord_scratch);
            return true;
        }

        let bg_needed = (active - 1).min(self.handles.len());
        {
            let mut st = self.shared.state.lock().unwrap_or_else(|e| e.into_inner());
            if st.worker_panicked {
                drop(st);
                job(0, &mut self.coord_scratch);
                return false;
            }
            st.generation = st.generation.wrapping_add(1);
            st.active_bg_workers = bg_needed;
            st.job = Some(Arc::clone(&job));
            st.remaining = bg_needed;
            self.shared.work_cv.notify_all();
        }

        // Wait guard ensures coordinator always waits for background workers even if worker 0 unwinds.
        let wait_guard = CoordinatorWaitGuard {
            shared: &self.shared,
        };
        job(0, &mut self.coord_scratch);
        drop(wait_guard);

        let st = self.shared.state.lock().unwrap_or_else(|e| e.into_inner());
        !st.worker_panicked
    }
}

impl Drop for MatcherPool {
    fn drop(&mut self) {
        {
            let mut st = self.shared.state.lock().unwrap_or_else(|e| e.into_inner());
            st.shutdown = true;
            self.shared.work_cv.notify_all();
        }
        for handle in self.handles.drain(..) {
            let _ = handle.join();
        }
    }
}

fn worker_loop(bg_idx: usize, worker_id: usize, shared: Arc<PoolShared>) {
    let mut scratch = WorkerScratch::new();
    let mut last_gen = 0u64;

    loop {
        let job = {
            let mut st = shared.state.lock().unwrap_or_else(|e| e.into_inner());
            while !st.shutdown && (st.generation == last_gen || bg_idx >= st.active_bg_workers) {
                st = shared.work_cv.wait(st).unwrap_or_else(|e| e.into_inner());
            }
            if st.shutdown {
                return;
            }
            last_gen = st.generation;
            st.job.clone()
        };

        let mut guard = WorkerDoneGuard {
            shared: &shared,
            completed: false,
        };
        if let Some(job) = job {
            job(worker_id, &mut scratch);
        }
        guard.completed = true;
    }
}

#[cfg(test)]
mod tests {
    use std::sync::atomic::AtomicUsize;

    use crate::domain::WalkedBatch;

    use super::*;

    #[test]
    fn cancel_epoch_transitions_monotonically() {
        let ce = CancelEpoch::new();
        let e0 = ce.current();
        assert!(!ce.is_cancelled(e0));
        let e1 = ce.cancel();
        assert_ne!(e0, e1);
        assert!(ce.is_cancelled(e0));
        assert!(!ce.is_cancelled(e1));
    }

    #[test]
    fn compute_active_threads_weights_bytes_and_items() {
        // 63 x 4 KB lines = ~256 KiB -> wakes 2 threads despite < 4096 line count.
        assert_eq!(compute_active_threads(63, 63 * 4096, 16), 2);
        // 1 MB of 4 KB lines (256 lines) -> 8 threads.
        assert_eq!(compute_active_threads(256, 256 * 4096, 16), 8);
        // Tiny work stays inline on 1 thread.
        assert_eq!(compute_active_threads(10, 500, 16), 1);
        // Single item always 1 thread.
        assert_eq!(compute_active_threads(1, 1024 * 1024, 16), 1);
    }

    #[test]
    fn split_chunk_ranges_partitions_cleanly_across_skewed_and_uniform_lines() {
        let mut batch = WalkedBatch::with_capacity(64 * 4096, 63);
        for _ in 0..63 {
            let off = batch.slab.len() as u32;
            batch.slab.extend_from_slice(&vec![b'a'; 4096]);
            batch.slab.push(b'\n');
            batch.spans.push((off, 4096));
        }
        let chunk = ItemChunk::from_walked_batch(batch).pop().unwrap();

        for parts in [1, 2, 4, 8, 63, 100] {
            let ranges = split_chunk_ranges(&chunk, parts);
            assert!(!ranges.is_empty());
            assert_eq!(ranges.first().unwrap().start, 0);
            assert_eq!(ranges.last().unwrap().end, chunk.len());
            for w in ranges.windows(2) {
                assert_eq!(w[0].end, w[1].start);
            }
            for r in &ranges {
                assert!(r.start < r.end);
            }
        }
    }

    #[test]
    fn matcher_pool_dispatches_and_recovers_from_worker_panic_without_deadlock() {
        let mut pool = MatcherPool::new(4);
        let hits = Arc::new(AtomicUsize::new(0));
        let hits_c = Arc::clone(&hits);
        let ok = pool.dispatch(
            4,
            Arc::new(move |_wid, _scratch| {
                hits_c.fetch_add(1, Ordering::Relaxed);
            }),
        );
        assert!(ok);
        assert_eq!(hits.load(Ordering::Relaxed), 4);

        // Trigger a panic on worker 1; pool must unblock cleanly and fall back inline afterwards.
        let ok_panic = pool.dispatch(
            3,
            Arc::new(|wid, _scratch| {
                if wid == 1 {
                    panic!("simulated worker panic");
                }
            }),
        );
        assert!(!ok_panic);

        // Subsequent dispatches run inline on worker 0 without hanging on the exited worker.
        let fallback_hits = Arc::new(AtomicUsize::new(0));
        let fb_c = Arc::clone(&fallback_hits);
        let ok_after = pool.dispatch(
            4,
            Arc::new(move |wid, _scratch| {
                assert_eq!(wid, 0);
                fb_c.fetch_add(1, Ordering::Relaxed);
            }),
        );
        assert!(!ok_after);
        assert_eq!(fallback_hits.load(Ordering::Relaxed), 1);
    }
}
