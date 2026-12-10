//! Work-stealing directory queue shared across walker worker threads.

use std::collections::VecDeque;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Condvar, Mutex};
use std::time::Duration;

use crate::ports::PrefixState;

/// Cache-line padded (128-byte aligned for Apple Silicon M-series & x86_64)
/// atomic counter to avoid false sharing between worker threads.
#[repr(align(128))]
pub(super) struct PaddedAtomicUsize(AtomicUsize);

impl PaddedAtomicUsize {
    #[inline]
    pub(super) fn new(v: usize) -> Self {
        Self(AtomicUsize::new(v))
    }

    #[inline]
    pub(super) fn load(&self, ord: Ordering) -> usize {
        self.0.load(ord)
    }

    #[inline]
    pub(super) fn store(&self, v: usize, ord: Ordering) {
        self.0.store(v, ord);
    }

    #[inline]
    pub(super) fn fetch_add(&self, v: usize, ord: Ordering) -> usize {
        self.0.fetch_add(v, ord)
    }

    #[inline]
    pub(super) fn fetch_sub(&self, v: usize, ord: Ordering) -> usize {
        self.0.fetch_sub(v, ord)
    }
}

pub(super) struct WorkItem {
    pub(super) prefix: Vec<u8>,
    pub(super) state: PrefixState,
    pub(super) ancestors: Vec<(u64, u64)>,
    pub(super) statted_prefix_len: usize,
    pub(super) depth: usize,
    pub(super) is_root: bool,
    pub(super) emit_root_dir: bool,
}

struct QueueState {
    queue: VecDeque<WorkItem>,
    in_flight: usize,
    aborted: bool,
}

pub(super) struct WorkStealCoord {
    state: Mutex<QueueState>,
    cvar: Condvar,
    aborted: AtomicBool,
    pub(super) idle_workers: PaddedAtomicUsize,
    pub(super) queue_len: PaddedAtomicUsize,
}

impl WorkStealCoord {
    pub(super) fn new(initial: Vec<WorkItem>) -> Self {
        let count = initial.len();
        Self {
            state: Mutex::new(QueueState {
                queue: VecDeque::from(initial),
                in_flight: count,
                aborted: false,
            }),
            cvar: Condvar::new(),
            aborted: AtomicBool::new(false),
            idle_workers: PaddedAtomicUsize::new(0),
            queue_len: PaddedAtomicUsize::new(count),
        }
    }

    #[inline]
    pub(super) fn is_aborted(&self) -> bool {
        self.aborted.load(Ordering::Acquire)
    }

    pub(super) fn push_batch(&self, items: Vec<WorkItem>) {
        let added = items.len();
        if added == 0 {
            return;
        }
        {
            let mut guard = self.state.lock().unwrap_or_else(|e| e.into_inner());
            if guard.aborted {
                return;
            }
            for item in items {
                guard.queue.push_back(item);
            }
            guard.in_flight += added;
            self.queue_len.store(guard.queue.len(), Ordering::Relaxed);
        }
        if added == 1 {
            self.cvar.notify_one();
        } else {
            self.cvar.notify_all();
        }
    }

    pub(super) fn finish_one(&self) {
        let all_done = {
            let mut guard = self.state.lock().unwrap_or_else(|e| e.into_inner());
            guard.in_flight = guard.in_flight.saturating_sub(1);
            guard.in_flight == 0
        };
        if all_done {
            self.cvar.notify_all();
        }
    }

    /// Marks the walk aborted on worker unwind, decrements `in_flight`, drains queued work,
    /// and wakes all sibling workers so `std::thread::scope` exits without deadlocking.
    pub(super) fn abort_one(&self) {
        self.aborted.store(true, Ordering::Release);
        {
            let mut guard = self.state.lock().unwrap_or_else(|e| e.into_inner());
            guard.aborted = true;
            guard.in_flight = guard.in_flight.saturating_sub(1);
            guard.queue.clear();
            self.queue_len.store(0, Ordering::Relaxed);
        }
        self.cvar.notify_all();
    }

    pub(super) fn pop_or_wait(&self, cancel: Option<&AtomicBool>) -> Option<WorkItem> {
        let mut guard = self.state.lock().unwrap_or_else(|e| e.into_inner());
        let mut counted_idle = false;
        loop {
            if guard.aborted || is_cancelled(cancel) {
                if counted_idle {
                    self.idle_workers.fetch_sub(1, Ordering::Relaxed);
                }
                return None;
            }
            if let Some(item) = guard.queue.pop_front() {
                self.queue_len.store(guard.queue.len(), Ordering::Relaxed);
                if counted_idle {
                    self.idle_workers.fetch_sub(1, Ordering::Relaxed);
                }
                return Some(item);
            }
            if guard.in_flight == 0 {
                if counted_idle {
                    self.idle_workers.fetch_sub(1, Ordering::Relaxed);
                }
                return None;
            }
            if !counted_idle {
                self.idle_workers.fetch_add(1, Ordering::Relaxed);
                counted_idle = true;
            }
            if cancel.is_some() {
                let (next_guard, _) = self
                    .cvar
                    .wait_timeout(guard, Duration::from_millis(2))
                    .unwrap_or_else(|e| e.into_inner());
                guard = next_guard;
            } else {
                guard = self.cvar.wait(guard).unwrap_or_else(|e| e.into_inner());
            }
        }
    }
    pub(super) fn work_guard(&self) -> WorkItemGuard<'_> {
        WorkItemGuard {
            coord: self,
            completed: false,
        }
    }
}

/// Decrements `in_flight` on normal completion or aborts the coordinator if a worker panics.
pub(super) struct WorkItemGuard<'a> {
    coord: &'a WorkStealCoord,
    completed: bool,
}

impl WorkItemGuard<'_> {
    #[inline]
    pub(super) fn finish(mut self) {
        self.completed = true;
        self.coord.finish_one();
    }
}

impl Drop for WorkItemGuard<'_> {
    fn drop(&mut self) {
        if !self.completed {
            self.coord.abort_one();
        }
    }
}

#[inline]
pub(super) fn is_cancelled(cancel: Option<&AtomicBool>) -> bool {
    cancel.is_some_and(|c| c.load(Ordering::Relaxed))
}
