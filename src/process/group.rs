//! Mutex-serialized process-group lifecycle management.
//!
//! Coordinates `kill_process_group` and `Child::try_wait` / `Child::wait` under a shared mutex
//! so `SIGKILL` can never target a PID after the kernel has reaped and potentially recycled it.

use std::process::Child;
use std::sync::{Arc, Condvar, Mutex};
use std::time::Duration;

use crate::process::kill_process_group;

const REAP_POLL_INTERVAL: Duration = Duration::from_millis(5);

#[derive(Debug)]
struct GroupState {
    pgid: Option<u32>,
    killed: bool,
}

/// Lifecycle guard for a single child spawned in its own process group (`pgid == child.id()`).
#[derive(Debug)]
pub struct ManagedProcessGroup {
    state: Mutex<GroupState>,
    cvar: Condvar,
}

impl ManagedProcessGroup {
    /// Creates a guard tracking the live, unreaped process group `pgid`.
    pub fn new(pgid: u32) -> Self {
        Self {
            state: Mutex::new(GroupState {
                pgid: Some(pgid),
                killed: false,
            }),
            cvar: Condvar::new(),
        }
    }

    /// Returns the currently live process group ID, or `None` once reaping has begun/completed.
    pub fn active_pgid(&self) -> Option<u32> {
        self.state.lock().unwrap_or_else(|e| e.into_inner()).pgid
    }

    /// Returns `true` if `kill` has been requested on this process group.
    pub fn is_killed(&self) -> bool {
        self.state.lock().unwrap_or_else(|e| e.into_inner()).killed
    }

    /// Synchronously sends `SIGKILL` to the process group if the child has not been reaped yet.
    pub fn kill(&self) {
        let mut guard = self.state.lock().unwrap_or_else(|e| e.into_inner());
        guard.killed = true;
        if let Some(pgid) = guard.pgid {
            kill_process_group(pgid);
        }
        self.cvar.notify_all();
    }

    /// Waits for `child` to exit and reaps it while guaranteeing no concurrent `kill()` can
    /// signal `pgid` after `child` has been reaped.
    ///
    /// When `force_kill` is set, `kill()` has been called, or `should_cancel()` returns `true`,
    /// `SIGKILL` is delivered to the process group and `pgid` is cleared under the mutex before
    /// blocking in `child.wait()`. Otherwise `child.try_wait()` runs under the mutex so `pgid`
    /// is cleared before releasing the lock on reap, while still allowing concurrent `kill()`
    /// calls to terminate a child that closed stdout/stderr before exiting.
    pub fn reap<F>(&self, child: &mut Child, force_kill: bool, mut should_cancel: F)
    where
        F: FnMut() -> bool,
    {
        let mut guard = self.state.lock().unwrap_or_else(|e| e.into_inner());
        loop {
            if force_kill || guard.killed || should_cancel() {
                guard.killed = true;
                if let Some(pgid) = guard.pgid.take() {
                    kill_process_group(pgid);
                }
                drop(guard);
                let _ = child.kill();
                let _ = child.wait();
                return;
            }

            match child.try_wait() {
                Ok(Some(_)) | Err(_) => {
                    guard.pgid = None;
                    return;
                }
                Ok(None) => {
                    let (next_guard, _) = self
                        .cvar
                        .wait_timeout(guard, REAP_POLL_INTERVAL)
                        .unwrap_or_else(|e| e.into_inner());
                    guard = next_guard;
                }
            }
        }
    }
}

/// Registry of active `ManagedProcessGroup` handles supporting synchronous group teardown.
#[derive(Debug, Default)]
pub struct ProcessGroupRegistry {
    groups: Mutex<Vec<Arc<ManagedProcessGroup>>>,
}

impl ProcessGroupRegistry {
    pub fn new() -> Self {
        Self::default()
    }

    /// Registers a live process group and returns its lifecycle guard.
    pub fn register(&self, pgid: u32) -> Arc<ManagedProcessGroup> {
        let group = Arc::new(ManagedProcessGroup::new(pgid));
        let mut guard = self.groups.lock().unwrap_or_else(|e| e.into_inner());
        guard.push(Arc::clone(&group));
        group
    }

    /// Removes `group` after its child has been reaped.
    pub fn unregister(&self, group: &Arc<ManagedProcessGroup>) {
        let mut guard = self.groups.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(idx) = guard.iter().position(|g| Arc::ptr_eq(g, group)) {
            guard.swap_remove(idx);
        }
    }

    /// Synchronously kills all currently registered live process groups.
    pub fn kill_all(&self) {
        let guard = self.groups.lock().unwrap_or_else(|e| e.into_inner());
        for group in guard.iter() {
            group.kill();
        }
    }

    /// Returns the number of currently registered process groups.
    pub fn active_count(&self) -> usize {
        self.groups.lock().unwrap_or_else(|e| e.into_inner()).len()
    }
}
