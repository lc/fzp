//! Asynchronous latest-wins search coordination (`MatcherCoordinator`, `AsyncSearchEngine`,
//! and `SessionEngine`).
//!
//! Shares the exact `SearchCore` across `SessionEngine::Sync` (deterministic inline mode
//! for headless tests) and `SessionEngine::Async` (real TTY / `WakePipe` interactive mode).

#[cfg(unix)]
use std::collections::BTreeSet;
#[cfg(unix)]
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc;
use std::sync::Arc;
#[cfg(unix)]
use std::sync::{Condvar, Mutex};
#[cfg(unix)]
use std::thread::{self, JoinHandle};

#[cfg(unix)]
use crate::domain::QueryPlan;
use crate::domain::WalkedBatch;
use crate::ingest::CorpusSnapshot;
#[cfg(unix)]
use crate::sys_poll::WakeHandle;

use super::super::pool::CancelEpoch;
#[cfg(unix)]
use super::cache::{ActiveMatches, CACHED_TOPK_MAX_ITEMS};
#[cfg(unix)]
use super::ingestor::spawn_ingestor;
use super::query::push_walked_batch_into_snapshot;
use super::search::SearchCore;

/// Causal version fencing corpus reloads and query generations.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) struct SearchVersion {
    pub(super) corpus_epoch: u64,
    pub(super) request_gen: u64,
}

/// Latest-wins search output published from `MatcherCoordinator` to the UI thread.
#[cfg(unix)]
pub(super) struct SearchResult {
    pub(super) version: SearchVersion,
    pub(super) snapshot: Arc<CorpusSnapshot>,
    pub(super) header_lines: Arc<[Vec<u8>]>,
    pub(super) matches: ActiveMatches,
    pub(super) desired_k_satisfied: usize,
}

#[cfg(unix)]
#[derive(Clone)]
struct SearchRequest {
    version: SearchVersion,
    plan: QueryPlan,
    desired_k: usize,
}

#[cfg(unix)]
#[derive(Clone)]
struct IngestUpdate {
    corpus_epoch: u64,
    snapshot: Arc<CorpusSnapshot>,
    header_lines: Arc<[Vec<u8>]>,
}

#[cfg(unix)]
struct ProbeRequest {
    plan: QueryPlan,
    selected: BTreeSet<u32>,
    reply: Arc<(Mutex<Option<Vec<u32>>>, Condvar)>,
}

#[cfg(unix)]
struct CoordRequestState {
    request: SearchRequest,
    request_seq: u64,
    latest_ingest: IngestUpdate,
    ingest_seq: u64,
    current_corpus_epoch: u64,
    probe: Option<ProbeRequest>,
    shutdown: bool,
}

#[cfg(unix)]
struct CoordResultState {
    latest: Option<SearchResult>,
    refinement_cache_hits: usize,
    exited: bool,
    panicked: bool,
}

#[cfg(unix)]
pub(super) struct CoordShared {
    req_mu: Mutex<CoordRequestState>,
    req_cv: Condvar,
    res_mu: Mutex<CoordResultState>,
    res_cv: Condvar,
    cancel: Arc<CancelEpoch>,
    wake: WakeHandle,
}

#[cfg(unix)]
struct CoordinatorExitGuard<'a> {
    shared: &'a CoordShared,
    clean_exit: bool,
}

#[cfg(unix)]
impl Drop for CoordinatorExitGuard<'_> {
    fn drop(&mut self) {
        {
            let mut res = self.shared.res_mu.lock().unwrap_or_else(|e| e.into_inner());
            res.exited = true;
            if !self.clean_exit {
                res.panicked = true;
            }
            self.shared.res_cv.notify_all();
        }
        // Unblock any pending synchronous DeselectAll probe if the coordinator unwound.
        if let Some(probe) = self
            .shared
            .req_mu
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .probe
            .take()
        {
            let (mu, cv) = &*probe.reply;
            *mu.lock().unwrap_or_else(|e| e.into_inner()) = Some(Vec::new());
            cv.notify_all();
        }
        self.shared.wake.wake();
    }
}

/// Asynchronous ingestion + search engine hosting `SearchCore` on a dedicated coordinator
/// thread and streaming ingestion on a detached `Ingestor` thread.
#[cfg(unix)]
pub(super) struct AsyncSearchEngine {
    shared: Arc<CoordShared>,
    coord_handle: Option<JoinHandle<()>>,
    ingest_cancel: Arc<AtomicBool>,
    max_headers: usize,
}

#[cfg(unix)]
impl AsyncSearchEngine {
    #[allow(clippy::too_many_arguments)]
    pub(super) fn start(
        search: SearchCore,
        snapshot: Arc<CorpusSnapshot>,
        header_lines: Vec<Vec<u8>>,
        rx: Option<mpsc::Receiver<WalkedBatch>>,
        stream_cancel: Arc<AtomicBool>,
        initial_version: SearchVersion,
        initial_plan: QueryPlan,
        max_headers: usize,
        wake: WakeHandle,
    ) -> Self {
        let initial_hits = search.refinement_cache_hits;
        let headers_arc: Arc<[Vec<u8>]> = header_lines.clone().into();
        let shared = Arc::new(CoordShared {
            req_mu: Mutex::new(CoordRequestState {
                request: SearchRequest {
                    version: initial_version,
                    plan: initial_plan,
                    desired_k: CACHED_TOPK_MAX_ITEMS,
                },
                request_seq: 1,
                latest_ingest: IngestUpdate {
                    corpus_epoch: initial_version.corpus_epoch,
                    snapshot: Arc::clone(&snapshot),
                    header_lines: headers_arc,
                },
                ingest_seq: 1,
                current_corpus_epoch: initial_version.corpus_epoch,
                probe: None,
                shutdown: false,
            }),
            req_cv: Condvar::new(),
            res_mu: Mutex::new(CoordResultState {
                latest: None,
                refinement_cache_hits: initial_hits,
                exited: false,
                panicked: false,
            }),
            res_cv: Condvar::new(),
            cancel: Arc::new(CancelEpoch::new()),
            wake,
        });

        let coord_shared = Arc::clone(&shared);
        let coord_handle = thread::Builder::new()
            .name("fzp-coord".to_string())
            .spawn(move || coordinator_loop(coord_shared, search, initial_version.corpus_epoch))
            .expect("spawn matcher coordinator thread");

        if let Some(rx) = rx {
            if !snapshot.stream_done {
                spawn_ingestor(
                    Arc::clone(&shared),
                    rx,
                    Arc::clone(&stream_cancel),
                    (*snapshot).clone(),
                    header_lines,
                    max_headers,
                );
            }
        }

        Self {
            shared,
            coord_handle: Some(coord_handle),
            ingest_cancel: stream_cancel,
            max_headers,
        }
    }

    /// Submits a latest-wins query request, cancelling any superseded in-flight search
    /// atomically under `req_mu` so cancellation is linearizable.
    pub(super) fn submit_query(&self, version: SearchVersion, plan: QueryPlan, desired_k: usize) {
        let mut req = self.shared.req_mu.lock().unwrap_or_else(|e| e.into_inner());
        req.request = SearchRequest {
            version,
            plan,
            desired_k,
        };
        req.request_seq = req.request_seq.wrapping_add(1);
        let _ = self.shared.cancel.cancel();
        self.shared.req_cv.notify_one();
    }

    /// Cancels old ingestion/search, advances `corpus_epoch`, clears stale snapshots, and
    /// spawns a fresh `Ingestor` for the reloaded stream.
    pub(super) fn reload(
        &mut self,
        new_version: SearchVersion,
        new_rx: mpsc::Receiver<WalkedBatch>,
        new_cancel: Arc<AtomicBool>,
        current_plan: QueryPlan,
    ) {
        self.ingest_cancel.store(true, Ordering::Release);
        self.ingest_cancel = Arc::clone(&new_cancel);

        let empty_snap = Arc::new(CorpusSnapshot::empty(new_version.corpus_epoch, false));
        {
            let mut req = self.shared.req_mu.lock().unwrap_or_else(|e| e.into_inner());
            req.current_corpus_epoch = new_version.corpus_epoch;
            req.latest_ingest = IngestUpdate {
                corpus_epoch: new_version.corpus_epoch,
                snapshot: Arc::clone(&empty_snap),
                header_lines: Arc::from([]),
            };
            req.ingest_seq = req.ingest_seq.wrapping_add(1);
            req.request = SearchRequest {
                version: new_version,
                plan: current_plan,
                desired_k: CACHED_TOPK_MAX_ITEMS,
            };
            req.request_seq = req.request_seq.wrapping_add(1);
            let _ = self.shared.cancel.cancel();
            self.shared.req_cv.notify_one();
        }
        {
            let mut res = self.shared.res_mu.lock().unwrap_or_else(|e| e.into_inner());
            res.latest = None;
        }

        spawn_ingestor(
            Arc::clone(&self.shared),
            new_rx,
            new_cancel,
            CorpusSnapshot::empty(new_version.corpus_epoch, false),
            Vec::new(),
            self.max_headers,
        );
    }

    /// Non-blocking check for the latest published `SearchResult`.
    pub(super) fn poll_result(&self) -> Option<SearchResult> {
        self.shared
            .res_mu
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .latest
            .take()
    }

    /// Blocks until the coordinator publishes a result with `version == desired_version`
    /// and `desired_k_satisfied >= need_k` (or exits). Never waits for `stream_done`.
    pub(super) fn wait_for(
        &self,
        desired_version: SearchVersion,
        need_k: usize,
    ) -> Option<SearchResult> {
        let mut res = self.shared.res_mu.lock().unwrap_or_else(|e| e.into_inner());
        loop {
            if let Some(ref latest) = res.latest {
                if latest.version == desired_version
                    && (latest.desired_k_satisfied >= need_k || latest.matches.covers_rank(need_k))
                {
                    return res.latest.take();
                }
            }
            if res.exited {
                return res.latest.take();
            }
            res = self
                .shared
                .res_cv
                .wait(res)
                .unwrap_or_else(|e| e.into_inner());
        }
    }

    /// Direct O(|selected| log 4096) `DeselectAll` probe executed on the coordinator's `SearchCore`.
    pub(super) fn filter_matching_seqs(
        &self,
        plan: &QueryPlan,
        selected: &BTreeSet<u32>,
    ) -> Vec<u32> {
        if selected.is_empty() {
            return Vec::new();
        }
        let reply = Arc::new((Mutex::new(None), Condvar::new()));
        {
            let res = self.shared.res_mu.lock().unwrap_or_else(|e| e.into_inner());
            if res.exited {
                return Vec::new();
            }
        }
        {
            let mut req = self.shared.req_mu.lock().unwrap_or_else(|e| e.into_inner());
            if req.shutdown {
                return Vec::new();
            }
            req.probe = Some(ProbeRequest {
                plan: plan.clone(),
                selected: selected.clone(),
                reply: Arc::clone(&reply),
            });
            self.shared.req_cv.notify_one();
        }
        let (mu, cv) = &*reply;
        let mut guard = mu.lock().unwrap_or_else(|e| e.into_inner());
        while guard.is_none() {
            if self
                .shared
                .res_mu
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .exited
            {
                return Vec::new();
            }
            guard = cv.wait(guard).unwrap_or_else(|e| e.into_inner());
        }
        guard.take().unwrap_or_default()
    }

    pub(super) fn refinement_cache_hits(&self) -> usize {
        self.shared
            .res_mu
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .refinement_cache_hits
    }

    pub(super) fn coordinator_panicked(&self) -> bool {
        self.shared
            .res_mu
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .panicked
    }

    pub(super) fn cancel_now(&self) {
        self.ingest_cancel.store(true, Ordering::Release);
        let _ = self.shared.cancel.cancel();
    }

    /// Signals shutdown, cancels in-flight matching, and joins the coordinator thread
    /// (detaching `Ingestor` so slow/infinite pipes never delay exit).
    pub(super) fn shutdown_and_join(&mut self) {
        self.ingest_cancel.store(true, Ordering::Release);
        {
            let mut req = self.shared.req_mu.lock().unwrap_or_else(|e| e.into_inner());
            req.shutdown = true;
            let _ = self.shared.cancel.cancel();
            self.shared.req_cv.notify_all();
        }
        if let Some(handle) = self.coord_handle.take() {
            let _ = handle.join();
        }
    }
}

#[cfg(unix)]
impl Drop for AsyncSearchEngine {
    fn drop(&mut self) {
        self.shutdown_and_join();
    }
}

#[cfg(unix)]
pub(super) fn publish_ingest(
    shared: &CoordShared,
    epoch: u64,
    snapshot: &CorpusSnapshot,
    header_lines: &[Vec<u8>],
) -> bool {
    let mut req = shared.req_mu.lock().unwrap_or_else(|e| e.into_inner());
    if req.shutdown || req.current_corpus_epoch != epoch {
        return false;
    }
    req.latest_ingest = IngestUpdate {
        corpus_epoch: epoch,
        snapshot: Arc::new(snapshot.clone()),
        header_lines: header_lines.to_vec().into(),
    };
    req.ingest_seq = req.ingest_seq.wrapping_add(1);
    shared.req_cv.notify_one();
    true
}

#[cfg(unix)]
fn coordinator_loop(shared: Arc<CoordShared>, mut search: SearchCore, initial_epoch: u64) {
    let mut exit_guard = CoordinatorExitGuard {
        shared: &shared,
        clean_exit: false,
    };

    let mut last_req_seq = 1u64;
    let mut last_ingest_seq = 1u64;
    let mut last_corpus_epoch = initial_epoch;

    loop {
        let (req, ingest, expected_epoch, probe_opt) = {
            let mut st = shared.req_mu.lock().unwrap_or_else(|e| e.into_inner());
            while !st.shutdown
                && st.probe.is_none()
                && st.request_seq == last_req_seq
                && st.ingest_seq == last_ingest_seq
            {
                st = shared.req_cv.wait(st).unwrap_or_else(|e| e.into_inner());
            }
            if st.shutdown {
                break;
            }
            let probe = st.probe.take();
            if probe.is_some() && st.request_seq == last_req_seq && st.ingest_seq == last_ingest_seq
            {
                let snap = Arc::clone(&st.latest_ingest.snapshot);
                drop(st);
                if let Some(p) = probe {
                    let matched = search.filter_matching_seqs(&snap, &p.plan, &p.selected);
                    let (mu, cv) = &*p.reply;
                    *mu.lock().unwrap_or_else(|e| e.into_inner()) = Some(matched);
                    cv.notify_all();
                }
                continue;
            }
            last_req_seq = st.request_seq;
            last_ingest_seq = st.ingest_seq;
            let expected = shared.cancel.current();
            (
                st.request.clone(),
                st.latest_ingest.clone(),
                expected,
                probe,
            )
        };

        if let Some(p) = probe_opt {
            let matched = search.filter_matching_seqs(&ingest.snapshot, &p.plan, &p.selected);
            let (mu, cv) = &*p.reply;
            *mu.lock().unwrap_or_else(|e| e.into_inner()) = Some(matched);
            cv.notify_all();
        }

        if req.version.corpus_epoch != ingest.corpus_epoch {
            continue;
        }
        if req.version.corpus_epoch != last_corpus_epoch {
            search.clear_cache();
            last_corpus_epoch = req.version.corpus_epoch;
        }

        let Some(matches) = search.evaluate(
            &ingest.snapshot,
            &req.plan,
            req.desired_k,
            &shared.cancel,
            expected_epoch,
        ) else {
            continue;
        };

        if shared.cancel.is_cancelled(expected_epoch) {
            continue;
        }

        {
            let mut res = shared.res_mu.lock().unwrap_or_else(|e| e.into_inner());
            res.latest = Some(SearchResult {
                version: req.version,
                snapshot: ingest.snapshot,
                header_lines: ingest.header_lines,
                matches,
                desired_k_satisfied: req.desired_k,
            });
            res.refinement_cache_hits = search.refinement_cache_hits;
            shared.res_cv.notify_all();
        }
        shared.wake.wake();
    }

    {
        let mut res = shared.res_mu.lock().unwrap_or_else(|e| e.into_inner());
        res.refinement_cache_hits = search.refinement_cache_hits;
    }
    exit_guard.clean_exit = true;
}

/// Execution mode sharing the single `SearchCore` across deterministic headless tests
/// (`Sync`) and live non-blocking TTY sessions (`Async`).
pub(super) enum SessionEngine {
    Sync {
        search: Box<SearchCore>,
        search_cancel: Arc<CancelEpoch>,
        rx: Option<mpsc::Receiver<WalkedBatch>>,
    },
    #[cfg(unix)]
    Async(AsyncSearchEngine),
    /// Transient empty state used only while moving `Sync` into `Async` (never observable).
    #[cfg(unix)]
    Transitioning,
}

impl SessionEngine {
    pub(super) fn new_sync(search: SearchCore, rx: Option<mpsc::Receiver<WalkedBatch>>) -> Self {
        Self::Sync {
            search: Box::new(search),
            search_cancel: Arc::new(CancelEpoch::new()),
            rx,
        }
    }

    #[inline]
    pub(super) fn is_async(&self) -> bool {
        match self {
            Self::Sync { .. } => false,
            #[cfg(unix)]
            Self::Async(_) => true,
            #[cfg(unix)]
            Self::Transitioning => false,
        }
    }

    #[cfg(unix)]
    #[allow(clippy::too_many_arguments)]
    pub(super) fn promote_to_async(
        &mut self,
        snapshot: Arc<CorpusSnapshot>,
        header_lines: Vec<Vec<u8>>,
        stream_cancel: Arc<AtomicBool>,
        initial_version: SearchVersion,
        initial_plan: QueryPlan,
        max_headers: usize,
        wake: WakeHandle,
    ) {
        if self.is_async() {
            return;
        }
        let prev = std::mem::replace(self, Self::Transitioning);
        if let Self::Sync { search, rx, .. } = prev {
            *self = Self::Async(AsyncSearchEngine::start(
                *search,
                snapshot,
                header_lines,
                rx,
                stream_cancel,
                initial_version,
                initial_plan,
                max_headers,
                wake,
            ));
        }
    }

    pub(super) fn refinement_cache_hits(&self) -> usize {
        match self {
            Self::Sync { search, .. } => search.refinement_cache_hits,
            #[cfg(unix)]
            Self::Async(eng) => eng.refinement_cache_hits(),
            #[cfg(unix)]
            Self::Transitioning => 0,
        }
    }

    pub(super) fn cancel_now(&self) {
        match self {
            Self::Sync { search_cancel, .. } => {
                let _ = search_cancel.cancel();
            }
            #[cfg(unix)]
            Self::Async(eng) => eng.cancel_now(),
            #[cfg(unix)]
            Self::Transitioning => {}
        }
    }

    pub(super) fn shutdown_and_join(&mut self) {
        match self {
            Self::Sync { search_cancel, .. } => {
                let _ = search_cancel.cancel();
            }
            #[cfg(unix)]
            Self::Async(eng) => eng.shutdown_and_join(),
            #[cfg(unix)]
            Self::Transitioning => {}
        }
    }

    #[cfg(unix)]
    pub(super) fn coordinator_panicked(&self) -> bool {
        match self {
            Self::Async(eng) => eng.coordinator_panicked(),
            _ => false,
        }
    }

    /// Synchronous helper for `Sync` mode: appends a single batch into `snapshot` & `header_lines`.
    pub(super) fn ingest_sync_batch(
        snapshot: &mut CorpusSnapshot,
        header_lines: &mut Vec<Vec<u8>>,
        batch: WalkedBatch,
        max_headers: usize,
    ) -> (bool, bool) {
        push_walked_batch_into_snapshot(snapshot, header_lines, batch, max_headers)
    }

    #[cfg(test)]
    pub(super) fn sync_search_mut(&mut self) -> &mut SearchCore {
        match self {
            Self::Sync { search, .. } => search,
            #[cfg(unix)]
            _ => panic!("expected Sync SessionEngine in unit test"),
        }
    }
}
