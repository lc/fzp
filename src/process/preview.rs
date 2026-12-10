use std::collections::VecDeque;
use std::io::{self, Read};
use std::process::{Child, Stdio};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use crate::matcher::simd::find_byte;
use crate::ports::{PreviewRequest, PreviewRunner, PreviewSnapshot};
#[cfg(unix)]
use crate::process::create_cloexec_pipe;
use crate::process::{set_new_process_group, shell_command, ProcessGroupRegistry};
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
    groups: ProcessGroupRegistry,
    shutdown: AtomicBool,
    snapshot: Mutex<Option<(u64, PreviewSnapshot)>>,
    on_update: Mutex<Option<Arc<dyn Fn() + Send + Sync>>>,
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
            groups: ProcessGroupRegistry::new(),
            shutdown: AtomicBool::new(false),
            snapshot: Mutex::new(None),
            on_update: Mutex::new(None),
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

        self.shared.groups.kill_all();

        *self
            .shared
            .snapshot
            .lock()
            .expect("preview snapshot mutex poisoned") = None;

        let (lock, cvar) = &self.shared.slot;
        let mut guard = lock.lock().expect("preview slot mutex poisoned");
        guard.pending = Some((seq, req));
        cvar.notify_one();
    }

    fn cancel(&mut self) {
        self.shared.latest_gen.fetch_add(1, Ordering::SeqCst);
        self.shared.run_seq.fetch_add(1, Ordering::SeqCst);

        self.shared.groups.kill_all();

        *self
            .shared
            .snapshot
            .lock()
            .expect("preview snapshot mutex poisoned") = None;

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

    fn set_on_update(&mut self, on_update: Option<Arc<dyn Fn() + Send + Sync>>) {
        *self
            .shared
            .on_update
            .lock()
            .unwrap_or_else(|e| e.into_inner()) = on_update;
    }
}

impl Drop for AsyncPreviewRunner {
    fn drop(&mut self) {
        self.shared.shutdown.store(true, Ordering::SeqCst);
        self.shared.run_seq.fetch_add(1, Ordering::SeqCst);

        self.shared.groups.kill_all();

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
    let mut published = false;
    {
        let mut guard = shared
            .snapshot
            .lock()
            .expect("preview snapshot mutex poisoned");
        if !is_stale(shared, seq, snap.generation) {
            *guard = Some((seq, snap));
            published = true;
        }
    }
    if published {
        let cb = shared
            .on_update
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone();
        if let Some(wake) = cb {
            wake();
        }
    }
}

#[inline]
fn utf8_lead_len(b: u8) -> Option<usize> {
    if b < 0x80 {
        Some(1)
    } else if (0xC2..=0xDF).contains(&b) {
        Some(2)
    } else if (0xE0..=0xEF).contains(&b) {
        Some(3)
    } else if (0xF0..=0xF4).contains(&b) {
        Some(4)
    } else {
        None
    }
}

/// Walks back at most 3 bytes from `limit` so `&buf[..cut]` does not end mid-UTF-8 sequence.
fn floor_utf8_boundary(buf: &[u8], limit: usize) -> usize {
    let limit = limit.min(buf.len());
    if limit == 0 {
        return 0;
    }
    let lookback = limit.min(3);
    for back in 1..=lookback {
        let idx = limit - back;
        let b = buf[idx];
        if (b & 0xC0) == 0x80 {
            continue;
        }
        if let Some(expected_len) = utf8_lead_len(b) {
            if idx + expected_len > limit {
                return idx;
            }
        }
        break;
    }
    limit
}

/// Bounded line accumulator for streaming preview output.
///
/// Enforces `MAX_PREVIEW_BYTES` (at a UTF-8 boundary) and `MAX_PREVIEW_LINES`, interprets bare
/// `\r` as an in-place progress-bar overwrite while preserving `\r\n` line endings across chunk
/// boundaries, and gates intermediate snapshots on `dirty`.
pub(crate) struct LineCollector {
    lines: Vec<Vec<u8>>,
    partial: Vec<u8>,
    pending_cr: bool,
    total_bytes: usize,
    capped: bool,
    dirty: bool,
}

impl LineCollector {
    pub(crate) fn new() -> Self {
        Self {
            lines: Vec::new(),
            partial: Vec::new(),
            pending_cr: false,
            total_bytes: 0,
            capped: false,
            dirty: false,
        }
    }

    #[inline]
    pub(crate) fn is_capped(&self) -> bool {
        self.capped
    }

    fn push_segment(&mut self, mut seg: &[u8]) {
        while !seg.is_empty() {
            if let Some(cr) = find_byte(seg, b'\r') {
                let before = &seg[..cr];
                if !before.is_empty() {
                    if self.pending_cr {
                        self.partial.clear();
                        self.pending_cr = false;
                    }
                    self.partial.extend_from_slice(before);
                    self.dirty = true;
                }
                self.pending_cr = true;
                seg = &seg[cr + 1..];
            } else {
                if self.pending_cr {
                    self.partial.clear();
                    self.pending_cr = false;
                }
                self.partial.extend_from_slice(seg);
                self.dirty = true;
                break;
            }
        }
    }

    pub(crate) fn push_chunk(&mut self, data: &[u8]) {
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
            let cut = floor_utf8_boundary(data, remaining);
            &data[..cut]
        } else {
            data
        };
        self.total_bytes += slice.len();

        let mut pos = 0usize;
        while pos < slice.len() {
            if self.lines.len() >= MAX_PREVIEW_LINES {
                self.partial.clear();
                self.pending_cr = false;
                self.capped = true;
                break;
            }
            match find_byte(&slice[pos..], b'\n') {
                Some(rel) => {
                    let end = pos + rel;
                    let seg = &slice[pos..end];
                    if self.partial.is_empty()
                        && !self.pending_cr
                        && find_byte(seg, b'\r').is_none()
                    {
                        self.lines.push(seg.to_vec());
                    } else {
                        self.push_segment(seg);
                        self.pending_cr = false;
                        self.lines.push(std::mem::take(&mut self.partial));
                    }
                    self.dirty = true;
                    pos = end + 1;
                }
                None => {
                    self.push_segment(&slice[pos..]);
                    break;
                }
            }
        }

        if self.lines.len() >= MAX_PREVIEW_LINES || self.total_bytes >= MAX_PREVIEW_BYTES {
            self.capped = true;
        }

        // Also guard against a multi-byte UTF-8 sequence split across the previous chunk boundary.
        if self.capped && !self.partial.is_empty() {
            let clean = floor_utf8_boundary(&self.partial, self.partial.len());
            if clean < self.partial.len() {
                self.partial.truncate(clean);
            }
        }
    }

    /// Appends a diagnostic error line even when the normal byte/line cap has been reached.
    pub(crate) fn push_error_line(&mut self, msg: Vec<u8>) {
        if !self.partial.is_empty() && self.lines.len() < MAX_PREVIEW_LINES {
            self.pending_cr = false;
            self.lines.push(std::mem::take(&mut self.partial));
        }
        self.lines.push(msg);
        self.dirty = true;
    }

    /// Returns a running snapshot only if new bytes arrived since the previous snapshot.
    pub(crate) fn snapshot_if_dirty(&mut self, generation: u64) -> Option<PreviewSnapshot> {
        if !self.dirty {
            return None;
        }
        self.dirty = false;
        let mut lines = self.lines.clone();
        if !self.partial.is_empty() && lines.len() < MAX_PREVIEW_LINES {
            lines.push(self.partial.clone());
        }
        Some(PreviewSnapshot {
            generation,
            lines,
            running: true,
        })
    }

    pub(crate) fn finish(mut self, generation: u64) -> PreviewSnapshot {
        if !self.partial.is_empty() && self.lines.len() < MAX_PREVIEW_LINES {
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
        io::Error::other("preview stdout pipe missing")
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

    // Register before the SeqCst staleness check: any concurrent `submit`/`cancel`/`drop`
    // updates `run_seq`/`shutdown` before `groups.kill_all()`, so either it kills `group`
    // directly or we observe staleness immediately below and kill before reaping.
    let group = shared.groups.register(child.id());

    let mut collector = LineCollector::new();
    let mut cancelled = is_stale_seqcst(shared, seq, req.generation) || group.is_killed();
    let mut read_errored = false;

    if !cancelled {
        let mut buf = [0u8; READ_BUF_BYTES];
        let mut published_once = false;
        let mut last_publish = Instant::now();

        loop {
            if is_stale(shared, seq, req.generation) || group.is_killed() {
                cancelled = true;
                break;
            }

            #[cfg(unix)]
            {
                use std::os::fd::AsRawFd;
                match poll_readable(pipe.as_raw_fd(), POLL_TIMEOUT_MS) {
                    Ok(PollOutcome::Ready) => {}
                    Ok(PollOutcome::Timeout | PollOutcome::Interrupted) => {
                        if last_publish.elapsed() >= PUBLISH_INTERVAL
                            && !is_stale(shared, seq, req.generation)
                        {
                            if let Some(snap) = collector.snapshot_if_dirty(req.generation) {
                                publish_snapshot(shared, seq, snap);
                                published_once = true;
                                last_publish = Instant::now();
                            }
                        }
                        continue;
                    }
                    Ok(PollOutcome::Closed) | Err(_) => {
                        read_errored = true;
                        break;
                    }
                }
            }

            match pipe.read(&mut buf) {
                Ok(0) => break,
                Ok(n) => {
                    collector.push_chunk(&buf[..n]);
                    if collector.is_capped() {
                        break;
                    }
                    if (!published_once || last_publish.elapsed() >= PUBLISH_INTERVAL)
                        && !is_stale(shared, seq, req.generation)
                    {
                        if let Some(snap) = collector.snapshot_if_dirty(req.generation) {
                            publish_snapshot(shared, seq, snap);
                            published_once = true;
                            last_publish = Instant::now();
                        }
                    }
                }
                Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
                Err(err) => {
                    collector.push_error_line(format!("preview read error: {err}").into_bytes());
                    read_errored = true;
                    break;
                }
            }
        }
    }

    if !cancelled && (is_stale(shared, seq, req.generation) || group.is_killed()) {
        cancelled = true;
    }

    let terminated_early = cancelled || collector.is_capped() || read_errored;
    drop(pipe);

    group.reap(&mut child, terminated_early, || {
        is_stale(shared, seq, req.generation)
    });
    shared.groups.unregister(&group);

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
