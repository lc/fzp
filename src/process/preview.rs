use std::collections::VecDeque;
use std::io::{self, Read};
use std::process::{Child, Stdio};
use std::sync::atomic::{AtomicBool, AtomicI32, AtomicU64, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use crate::matcher::simd::find_byte;
use crate::ports::{PreviewRequest, PreviewRunner, PreviewSnapshot};
use crate::process::{kill_process_group, set_new_process_group, shell_command};
#[cfg(unix)]
use crate::process::create_cloexec_pipe;
#[cfg(unix)]
use crate::sys_poll::{poll_readable, PollOutcome};

/// Hard output byte cap per preview command (1 MiB).
pub const MAX_PREVIEW_BYTES: usize = 1024 * 1024;
/// Hard output line cap per preview command.
pub const MAX_PREVIEW_LINES: usize = 8192;

const READ_BUF_BYTES: usize = 16 * 1024;
const PUBLISH_INTERVAL: Duration = Duration::from_millis(30);
#[cfg(unix)]
const POLL_TIMEOUT_MS: i32 = 30;

struct SharedSlot {
    pending: Option<(u64, PreviewRequest)>,
    shutdown: bool,
}

struct WorkerShared {
    slot: (Mutex<SharedSlot>, Condvar),
    latest_gen: AtomicU64,
    run_seq: AtomicU64,
    active_pgid: AtomicI32,
    shutdown: AtomicBool,
    snapshot: Mutex<Option<(u64, PreviewSnapshot)>>,
}

/// Persistent single-worker preview runner with latest-request-wins coalescing,
/// immediate process-group termination on supersede/cancel, and strict memory bounds.
pub struct AsyncPreviewRunner {
    shared: Arc<WorkerShared>,
    worker: Option<JoinHandle<()>>,
}

impl AsyncPreviewRunner {
    pub fn new() -> Self {
        let shared = Arc::new(WorkerShared {
            slot: (
                Mutex::new(SharedSlot {
                    pending: None,
                    shutdown: false,
                }),
                Condvar::new(),
            ),
            latest_gen: AtomicU64::new(0),
            run_seq: AtomicU64::new(0),
            active_pgid: AtomicI32::new(0),
            shutdown: AtomicBool::new(false),
            snapshot: Mutex::new(None),
        });

        let worker_shared = Arc::clone(&shared);
        let handle = thread::Builder::new()
            .name("fzp-preview".to_string())
            .spawn(move || worker_loop(worker_shared))
            .expect("spawn preview worker thread");

        Self {
            shared,
            worker: Some(handle),
        }
    }
}

impl Default for AsyncPreviewRunner {
    fn default() -> Self {
        Self::new()
    }
}

impl PreviewRunner for AsyncPreviewRunner {
    fn submit(&mut self, req: PreviewRequest) {
        self.shared
            .latest_gen
            .store(req.generation, Ordering::SeqCst);
        let seq = self.shared.run_seq.fetch_add(1, Ordering::SeqCst) + 1;

        let pgid = self.shared.active_pgid.swap(0, Ordering::SeqCst);
        if pgid > 0 {
            kill_process_group(pgid as u32);
        }

        *self.shared.snapshot.lock().expect("preview snapshot mutex poisoned") = None;

        let (lock, cvar) = &self.shared.slot;
        let mut guard = lock.lock().expect("preview slot mutex poisoned");
        guard.pending = Some((seq, req));
        cvar.notify_one();
    }

    fn cancel(&mut self) {
        self.shared.latest_gen.fetch_add(1, Ordering::SeqCst);
        self.shared.run_seq.fetch_add(1, Ordering::SeqCst);

        let pgid = self.shared.active_pgid.swap(0, Ordering::SeqCst);
        if pgid > 0 {
            kill_process_group(pgid as u32);
        }

        *self.shared.snapshot.lock().expect("preview snapshot mutex poisoned") = None;

        let (lock, _cvar) = &self.shared.slot;
        lock.lock().expect("preview slot mutex poisoned").pending = None;
    }

    fn poll_update(&mut self) -> Option<PreviewSnapshot> {
        let (seq, snap) = self
            .shared
            .snapshot
            .lock()
            .expect("preview snapshot mutex poisoned")
            .take()?;
        if seq != self.shared.run_seq.load(Ordering::Acquire) {
            return None;
        }
        Some(snap)
    }
}

impl Drop for AsyncPreviewRunner {
    fn drop(&mut self) {
        self.shared.shutdown.store(true, Ordering::SeqCst);
        self.shared.run_seq.fetch_add(1, Ordering::SeqCst);

        let pgid = self.shared.active_pgid.swap(0, Ordering::SeqCst);
        if pgid > 0 {
            kill_process_group(pgid as u32);
        }

        let (lock, cvar) = &self.shared.slot;
        let mut guard = lock.lock().unwrap_or_else(|e| e.into_inner());
        guard.shutdown = true;
        guard.pending = None;
        cvar.notify_one();
        drop(guard);

        if let Some(handle) = self.worker.take() {
            let _ = handle.join();
        }
    }
}

#[inline]
fn is_stale(shared: &WorkerShared, seq: u64, generation: u64) -> bool {
    shared.shutdown.load(Ordering::Acquire)
        || shared.run_seq.load(Ordering::Acquire) != seq
        || shared.latest_gen.load(Ordering::Acquire) != generation
}

#[inline]
fn is_stale_seqcst(shared: &WorkerShared, seq: u64, generation: u64) -> bool {
    shared.shutdown.load(Ordering::SeqCst)
        || shared.run_seq.load(Ordering::SeqCst) != seq
        || shared.latest_gen.load(Ordering::SeqCst) != generation
}

fn publish_snapshot(shared: &WorkerShared, seq: u64, snap: PreviewSnapshot) {
    let mut guard = shared
        .snapshot
        .lock()
        .expect("preview snapshot mutex poisoned");
    if !is_stale(shared, seq, snap.generation) {
        *guard = Some((seq, snap));
    }
}

struct LineCollector {
    lines: Vec<Vec<u8>>,
    partial: Vec<u8>,
    total_bytes: usize,
    capped: bool,
    dirty: bool,
}

impl LineCollector {
    fn new() -> Self {
        Self {
            lines: Vec::new(),
            partial: Vec::new(),
            total_bytes: 0,
            capped: false,
            dirty: false,
        }
    }

    #[inline]
    fn is_capped(&self) -> bool {
        self.capped
    }

    fn push_chunk(&mut self, data: &[u8]) {
        if self.capped || data.is_empty() {
            return;
        }
        let remaining = MAX_PREVIEW_BYTES.saturating_sub(self.total_bytes);
        if remaining == 0 {
            self.capped = true;
            return;
        }
        let slice = if data.len() > remaining {
            self.capped = true;
            &data[..remaining]
        } else {
            data
        };
        self.total_bytes += slice.len();

        let mut pos = 0usize;
        while pos < slice.len() {
            if self.lines.len() >= MAX_PREVIEW_LINES {
                self.partial.clear();
                self.capped = true;
                break;
            }
            match find_byte(&slice[pos..], b'\n') {
                Some(rel) => {
                    let end = pos + rel;
                    let seg = &slice[pos..end];
                    let mut line = if self.partial.is_empty() {
                        seg.to_vec()
                    } else {
                        let mut buf = std::mem::take(&mut self.partial);
                        buf.extend_from_slice(seg);
                        buf
                    };
                    if line.last() == Some(&b'\r') {
                        line.pop();
                    }
                    self.lines.push(line);
                    self.dirty = true;
                    pos = end + 1;
                }
                None => {
                    self.partial.extend_from_slice(&slice[pos..]);
                    self.dirty = true;
                    break;
                }
            }
        }

        if self.lines.len() >= MAX_PREVIEW_LINES || self.total_bytes >= MAX_PREVIEW_BYTES {
            self.capped = true;
        }
    }

    fn snapshot_running(&self, generation: u64) -> PreviewSnapshot {
        let mut lines = self.lines.clone();
        if !self.partial.is_empty() && lines.len() < MAX_PREVIEW_LINES {
            let mut tail = self.partial.clone();
            if tail.last() == Some(&b'\r') {
                tail.pop();
            }
            lines.push(tail);
        }
        PreviewSnapshot {
            generation,
            lines,
            running: true,
        }
    }

    fn finish(mut self, generation: u64) -> PreviewSnapshot {
        if !self.partial.is_empty() && self.lines.len() < MAX_PREVIEW_LINES {
            if self.partial.last() == Some(&b'\r') {
                self.partial.pop();
            }
            self.lines.push(self.partial);
        }
        PreviewSnapshot {
            generation,
            lines: self.lines,
            running: false,
        }
    }
}

#[cfg(unix)]
type PreviewPipe = std::fs::File;

#[cfg(not(unix))]
type PreviewPipe = std::process::ChildStdout;

#[cfg(unix)]
fn spawn_preview_child(command: &str) -> io::Result<(Child, PreviewPipe)> {
    let (read_file, write_fd) = create_cloexec_pipe()?;
    let write_err = write_fd.try_clone()?;

    let mut cmd = shell_command(command);
    cmd.stdin(Stdio::null())
        .stdout(Stdio::from(write_fd))
        .stderr(Stdio::from(write_err));
    set_new_process_group(&mut cmd);

    // Dropping `cmd` before returning closes the parent's write-end descriptors
    // so `read_file` observes EOF as soon as the child exits.
    let child = cmd.spawn()?;
    drop(cmd);
    Ok((child, read_file))
}

#[cfg(not(unix))]
fn spawn_preview_child(command: &str) -> io::Result<(Child, PreviewPipe)> {
    let mut cmd = shell_command(command);
    cmd.stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null());
    set_new_process_group(&mut cmd);
    let mut child = cmd.spawn()?;
    let stdout = child.stdout.take().ok_or_else(|| {
        let _ = child.kill();
        let _ = child.wait();
        io::Error::new(io::ErrorKind::Other, "preview stdout pipe missing")
    })?;
    Ok((child, stdout))
}

fn worker_loop(shared: Arc<WorkerShared>) {
    loop {
        let (seq, req) = {
            let (lock, cvar) = &shared.slot;
            let mut guard = lock.lock().expect("preview slot mutex poisoned");
            loop {
                if guard.shutdown {
                    return;
                }
                if let Some(item) = guard.pending.take() {
                    break item;
                }
                guard = cvar.wait(guard).expect("preview slot mutex poisoned");
            }
        };

        if is_stale(&shared, seq, req.generation) {
            continue;
        }

        run_preview_command(&shared, seq, req);
    }
}

fn run_preview_command(shared: &WorkerShared, seq: u64, req: PreviewRequest) {
    let (mut child, mut pipe) = match spawn_preview_child(&req.command) {
        Ok(pair) => pair,
        Err(err) => {
            if !is_stale(shared, seq, req.generation) {
                publish_snapshot(
                    shared,
                    seq,
                    PreviewSnapshot {
                        generation: req.generation,
                        lines: vec![format!("preview error: {}", err).into_bytes()],
                        running: false,
                    },
                );
            }
            return;
        }
    };

    let child_pid = child.id();
    let pgid = i32::try_from(child_pid).unwrap_or(0);

    // Dekker store-load barrier with `submit`/`cancel`/`drop`: either the caller
    // observes `active_pgid` and kills `-pgid`, or we observe the updated `run_seq`
    // immediately below and kill `-pgid` ourselves.
    shared.active_pgid.store(pgid, Ordering::SeqCst);

    let mut collector = LineCollector::new();
    let mut cancelled = is_stale_seqcst(shared, seq, req.generation);

    if !cancelled {
        let mut buf = [0u8; READ_BUF_BYTES];
        let mut published_once = false;
        let mut last_publish = Instant::now();

        loop {
            if is_stale(shared, seq, req.generation) {
                cancelled = true;
                break;
            }

            #[cfg(unix)]
            {
                use std::os::fd::AsRawFd;
                match poll_readable(pipe.as_raw_fd(), POLL_TIMEOUT_MS) {
                    Ok(PollOutcome::Ready) => {}
                    Ok(PollOutcome::Timeout | PollOutcome::Interrupted) => {
                        if collector.dirty && last_publish.elapsed() >= PUBLISH_INTERVAL {
                            publish_snapshot(
                                shared,
                                seq,
                                collector.snapshot_running(req.generation),
                            );
                            collector.dirty = false;
                            published_once = true;
                            last_publish = Instant::now();
                        }
                        continue;
                    }
                    Ok(PollOutcome::Closed) | Err(_) => break,
                }
            }

            match pipe.read(&mut buf) {
                Ok(0) => break,
                Ok(n) => {
                    collector.push_chunk(&buf[..n]);
                    if collector.is_capped() {
                        break;
                    }
                    if collector.dirty
                        && (!published_once || last_publish.elapsed() >= PUBLISH_INTERVAL)
                    {
                        publish_snapshot(shared, seq, collector.snapshot_running(req.generation));
                        collector.dirty = false;
                        published_once = true;
                        last_publish = Instant::now();
                    }
                }
                Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
                Err(err) => {
                    collector.push_chunk(format!("\npreview read error: {err}\n").as_bytes());
                    break;
                }
            }
        }
    }

    if !cancelled && is_stale(shared, seq, req.generation) {
        cancelled = true;
    }

    let terminated_early = cancelled || collector.is_capped();
    if terminated_early {
        kill_process_group(child_pid);
        let _ = child.kill();
    }

    drop(pipe);

    // When `terminated_early` is true, SIGKILL has already been delivered so clear
    // `active_pgid` before `child.wait()` to prevent a concurrent cancel from signaling a
    // reused PID after reap. On normal EOF, keep `active_pgid` published across `child.wait()`
    // so a supersede can still kill a child that closed stdout/stderr before exiting.
    if terminated_early {
        let _ = shared
            .active_pgid
            .compare_exchange(pgid, 0, Ordering::SeqCst, Ordering::Relaxed);
    }

    let _ = child.wait();

    if !terminated_early {
        let _ = shared
            .active_pgid
            .compare_exchange(pgid, 0, Ordering::SeqCst, Ordering::Relaxed);
    }

    if !cancelled && !is_stale(shared, seq, req.generation) {
        publish_snapshot(shared, seq, collector.finish(req.generation));
    }
}

/// Deterministic in-memory `PreviewRunner` for headless TUI and unit tests.
#[derive(Debug, Default)]
pub struct MockPreviewRunner {
    pub submitted: Vec<PreviewRequest>,
    pub cancel_count: usize,
    pub scripted_snapshots: VecDeque<PreviewSnapshot>,
}

impl MockPreviewRunner {
    pub fn with_snapshots(snapshots: impl IntoIterator<Item = PreviewSnapshot>) -> Self {
        Self {
            submitted: Vec::new(),
            cancel_count: 0,
            scripted_snapshots: snapshots.into_iter().collect(),
        }
    }
}

impl PreviewRunner for MockPreviewRunner {
    fn submit(&mut self, req: PreviewRequest) {
        self.submitted.push(req);
    }

    fn cancel(&mut self) {
        self.cancel_count += 1;
    }

    fn poll_update(&mut self) -> Option<PreviewSnapshot> {
        self.scripted_snapshots.pop_front()
    }
}
