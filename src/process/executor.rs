use std::collections::VecDeque;
#[cfg(unix)]
use std::fs::OpenOptions;
use std::io;
#[cfg(not(unix))]
use std::io::Read;
use std::process::{ChildStdout, ExitStatus, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{mpsc, Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant};

use crate::domain::WalkedBatch;
use crate::matcher::simd::find_byte;
use crate::ports::ActionExecutor;
#[cfg(unix)]
use crate::process::reconnect_stdin_to_tty;
use crate::process::{
    set_new_process_group, shell_command, ManagedProcessGroup, ProcessGroupRegistry,
};
#[cfg(unix)]
use crate::sys_poll::{poll_readable, read_fd, PollOutcome};

const RELOAD_CHANNEL_CAPACITY: usize = 16;
const RELOAD_READ_BUF_BYTES: usize = 64 * 1024;
const RELOAD_BATCH_MAX_BYTES: usize = 64 * 1024;
const RELOAD_BATCH_MAX_LINES: usize = 2048;
const RELOAD_FLUSH_TIMEOUT: Duration = Duration::from_millis(10);
#[cfg(unix)]
const RELOAD_POLL_TIMEOUT_MS: i32 = 10;

fn exit_status_code(status: ExitStatus) -> i32 {
    if let Some(code) = status.code() {
        return code;
    }
    #[cfg(unix)]
    {
        use std::os::unix::process::ExitStatusExt;
        if let Some(sig) = status.signal() {
            return 128 + sig;
        }
    }
    1
}

/// Sends `batch` over the bounded reload channel while polling `cancel` and `group.is_killed()`.
fn send_reload_batch(
    tx: &mpsc::SyncSender<WalkedBatch>,
    mut batch: WalkedBatch,
    cancel: &AtomicBool,
    group: &ManagedProcessGroup,
) -> bool {
    loop {
        if cancel.load(Ordering::Acquire) || group.is_killed() {
            return false;
        }
        match tx.try_send(batch) {
            Ok(()) => return true,
            Err(mpsc::TrySendError::Full(b)) => {
                batch = b;
                thread::sleep(Duration::from_millis(1));
            }
            Err(mpsc::TrySendError::Disconnected(_)) => return false,
        }
    }
}

/// Accumulates delimiter-separated records from a reload subprocess into bounded `WalkedBatch`es.
struct ReloadBatcher<'a> {
    batch: WalkedBatch,
    carry: Vec<u8>,
    delimiter: u8,
    batch_start: Option<Instant>,
    cancel: &'a AtomicBool,
    group: &'a ManagedProcessGroup,
    tx: &'a mpsc::SyncSender<WalkedBatch>,
}

impl<'a> ReloadBatcher<'a> {
    fn new(
        delimiter: u8,
        cancel: &'a AtomicBool,
        group: &'a ManagedProcessGroup,
        tx: &'a mpsc::SyncSender<WalkedBatch>,
    ) -> Self {
        Self {
            batch: WalkedBatch::with_capacity(4096, 64),
            carry: Vec::new(),
            delimiter,
            batch_start: None,
            cancel,
            group,
            tx,
        }
    }

    #[inline]
    fn is_aborted(&self) -> bool {
        self.cancel.load(Ordering::Acquire) || self.group.is_killed()
    }

    #[inline]
    fn should_flush_timeout(&self) -> bool {
        self.batch_start
            .map(|t| t.elapsed() >= RELOAD_FLUSH_TIMEOUT)
            .unwrap_or(false)
    }

    #[cfg(unix)]
    fn next_poll_timeout_ms(&self) -> i32 {
        match self.batch_start {
            Some(start) => {
                let rem = RELOAD_FLUSH_TIMEOUT.saturating_sub(start.elapsed());
                if rem.is_zero() {
                    0
                } else {
                    (rem.as_millis() as i32).clamp(1, RELOAD_POLL_TIMEOUT_MS)
                }
            }
            None => RELOAD_POLL_TIMEOUT_MS,
        }
    }

    fn flush(&mut self) -> bool {
        self.batch_start = None;
        if self.batch.is_empty() {
            return !self.is_aborted();
        }
        let mut ready = std::mem::replace(&mut self.batch, WalkedBatch::with_capacity(4096, 64));
        if ready.slab.len().saturating_mul(2) < ready.slab.capacity() {
            ready.slab.shrink_to_fit();
        }
        if ready.spans.len().saturating_mul(2) < ready.spans.capacity() {
            ready.spans.shrink_to_fit();
        }
        send_reload_batch(self.tx, ready, self.cancel, self.group)
    }

    fn push_record(&mut self, record: &[u8]) -> bool {
        let len = record.len();
        if len > u32::MAX as usize {
            return true;
        }
        let cur_bytes = self.batch.slab.len();
        if !self.batch.is_empty()
            && (cur_bytes.saturating_add(len) > RELOAD_BATCH_MAX_BYTES
                || cur_bytes.saturating_add(len) > u32::MAX as usize)
            && !self.flush()
        {
            return false;
        }
        if self.batch.is_empty() {
            self.batch_start = Some(Instant::now());
        }
        let off = self.batch.slab.len() as u32;
        self.batch.slab.extend_from_slice(record);
        self.batch.spans.push((off, len as u32));
        if self.batch.spans.len() >= RELOAD_BATCH_MAX_LINES
            || self.batch.slab.len() >= RELOAD_BATCH_MAX_BYTES
        {
            return self.flush();
        }
        true
    }

    fn ingest(&mut self, chunk: &[u8]) -> bool {
        let mut pos = 0usize;
        while pos < chunk.len() {
            match find_byte(&chunk[pos..], self.delimiter) {
                Some(rel) => {
                    let end = pos + rel;
                    let seg = &chunk[pos..end];
                    if self.carry.is_empty() {
                        if !self.push_record(seg) {
                            return false;
                        }
                    } else {
                        self.carry.extend_from_slice(seg);
                        let record = std::mem::take(&mut self.carry);
                        let ok = self.push_record(&record);
                        self.carry = record;
                        self.carry.clear();
                        if !ok {
                            return false;
                        }
                    }
                    pos = end + 1;
                }
                None => {
                    self.carry.extend_from_slice(&chunk[pos..]);
                    break;
                }
            }
        }
        true
    }

    fn finish(&mut self) -> bool {
        if !self.carry.is_empty() {
            let record = std::mem::take(&mut self.carry);
            if !self.push_record(&record) {
                return false;
            }
        }
        self.flush()
    }
}

/// Streams a reload child's stdout pipe into `tx`.
///
/// Returns `true` strictly on natural EOF with all records delivered; returns `false` on
/// cancellation, receiver disconnect, or any `poll`/`read` error so the caller kills the
/// process group before reaping instead of waiting indefinitely.
#[cfg(unix)]
fn stream_reload_stdout(
    stdout: ChildStdout,
    delimiter: u8,
    cancel: &AtomicBool,
    group: &ManagedProcessGroup,
    tx: &mpsc::SyncSender<WalkedBatch>,
) -> bool {
    use std::os::fd::AsRawFd;

    let fd = stdout.as_raw_fd();
    let mut read_buf = vec![1u8; RELOAD_READ_BUF_BYTES].into_boxed_slice();
    let mut batcher = ReloadBatcher::new(delimiter, cancel, group, tx);

    let finished_normally = loop {
        if batcher.is_aborted() {
            break false;
        }
        if batcher.should_flush_timeout() && !batcher.flush() {
            break false;
        }
        match poll_readable(fd, batcher.next_poll_timeout_ms()) {
            Ok(PollOutcome::Ready) => {}
            Ok(PollOutcome::Interrupted) => continue,
            Ok(PollOutcome::Timeout) => {
                if !batcher.batch.is_empty() && !batcher.flush() {
                    break false;
                }
                continue;
            }
            Ok(PollOutcome::Closed) | Err(_) => {
                let _ = batcher.flush();
                break false;
            }
        }

        let n = match read_fd(fd, &mut read_buf) {
            Ok(0) => break batcher.finish(),
            Ok(n) => n,
            Err(e)
                if e.kind() == io::ErrorKind::Interrupted
                    || e.kind() == io::ErrorKind::WouldBlock =>
            {
                continue;
            }
            Err(_) => {
                let _ = batcher.flush();
                break false;
            }
        };

        if !batcher.ingest(&read_buf[..n]) {
            break false;
        }
        if batcher.should_flush_timeout() && !batcher.flush() {
            break false;
        }
    };

    drop(stdout);
    finished_normally
}

#[cfg(not(unix))]
fn stream_reload_stdout(
    mut stdout: ChildStdout,
    delimiter: u8,
    cancel: &AtomicBool,
    group: &ManagedProcessGroup,
    tx: &mpsc::SyncSender<WalkedBatch>,
) -> bool {
    let mut read_buf = vec![1u8; RELOAD_READ_BUF_BYTES].into_boxed_slice();
    let mut batcher = ReloadBatcher::new(delimiter, cancel, group, tx);

    loop {
        if batcher.is_aborted() {
            return false;
        }
        match stdout.read(&mut read_buf) {
            Ok(0) => return batcher.finish(),
            Ok(n) => {
                if !batcher.ingest(&read_buf[..n]) {
                    return false;
                }
                if batcher.should_flush_timeout() && !batcher.flush() {
                    return false;
                }
            }
            Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
            Err(_) => {
                let _ = batcher.flush();
                return false;
            }
        }
    }
}

/// POSIX implementation of `ActionExecutor` for `--bind` shell actions and `FZP_DEFAULT_COMMAND`.
#[derive(Debug, Default, Clone)]
pub struct PosixActionExecutor {
    active_reloads: Arc<ProcessGroupRegistry>,
}

impl PosixActionExecutor {
    pub fn new() -> Self {
        Self::default()
    }
}

impl ActionExecutor for PosixActionExecutor {
    fn execute_foreground(&self, cmd: &str) -> io::Result<i32> {
        let mut command = shell_command(cmd);

        // Attach interactive foreground commands directly to `/dev/tty` so tools
        // like `$EDITOR` work even when `fzp`'s stdin/stdout are pipes.
        #[cfg(unix)]
        if let Ok(tty) = OpenOptions::new().read(true).write(true).open("/dev/tty") {
            if let (Ok(tty_in), Ok(tty_out)) = (tty.try_clone(), tty.try_clone()) {
                command
                    .stdin(Stdio::from(tty_in))
                    .stdout(Stdio::from(tty_out))
                    .stderr(Stdio::from(tty));
            }
        }

        let status = command.status()?;
        Ok(exit_status_code(status))
    }

    fn execute_silent(&self, cmd: &str) -> io::Result<i32> {
        let status = shell_command(cmd)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status()?;
        Ok(exit_status_code(status))
    }

    fn exec_become(&self, cmd: &str) -> io::Result<()> {
        #[cfg(unix)]
        {
            use std::os::unix::process::CommandExt;
            reconnect_stdin_to_tty();
            Err(shell_command(cmd).exec())
        }
        #[cfg(not(unix))]
        {
            let code = self.execute_foreground(cmd)?;
            std::process::exit(code);
        }
    }

    fn spawn_reload(
        &self,
        cmd: &str,
        delimiter: u8,
        cancel: Arc<AtomicBool>,
    ) -> io::Result<mpsc::Receiver<WalkedBatch>> {
        if cancel.load(Ordering::Acquire) {
            let (_tx, rx) = mpsc::sync_channel(1);
            return Ok(rx);
        }

        let mut command = shell_command(cmd);
        command
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::null());
        set_new_process_group(&mut command);

        let mut child = command.spawn()?;
        let group = self.active_reloads.register(child.id());

        let stdout = match child.stdout.take() {
            Some(s) => s,
            None => {
                group.reap(&mut child, true, || true);
                self.active_reloads.unregister(&group);
                return Err(io::Error::other("reload stdout pipe missing"));
            }
        };

        if cancel.load(Ordering::Acquire) || group.is_killed() {
            drop(stdout);
            group.reap(&mut child, true, || true);
            self.active_reloads.unregister(&group);
            let (_tx, rx) = mpsc::sync_channel(1);
            return Ok(rx);
        }

        let (tx, rx) = mpsc::sync_channel::<WalkedBatch>(RELOAD_CHANNEL_CAPACITY);

        let child_slot = Arc::new(Mutex::new(Some((child, stdout))));
        let child_for_thread = Arc::clone(&child_slot);
        let group_for_thread = Arc::clone(&group);
        let registry_for_thread = Arc::clone(&self.active_reloads);

        let spawn_res = thread::Builder::new()
            .name("fzp-reload".to_string())
            .spawn(move || {
                let (mut child, stdout) = child_for_thread
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .take()
                    .expect("reload child moved to worker thread");

                let finished_normally =
                    stream_reload_stdout(stdout, delimiter, &cancel, &group_for_thread, &tx);

                // Signal stream EOF to the consumer before reaping the child.
                drop(tx);

                let force_kill = !finished_normally || cancel.load(Ordering::Acquire);
                group_for_thread.reap(&mut child, force_kill, || cancel.load(Ordering::Acquire));
                registry_for_thread.unregister(&group_for_thread);
            });

        if let Err(err) = spawn_res {
            if let Some((mut child, stdout)) = child_slot
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .take()
            {
                drop(stdout);
                group.reap(&mut child, true, || true);
            }
            self.active_reloads.unregister(&group);
            return Err(err);
        }

        Ok(rx)
    }

    fn cancel_reloads(&self) {
        self.active_reloads.kill_all();
    }
}

/// Action invocation recorded by `MockActionExecutor`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RecordedAction {
    Foreground(String),
    Silent(String),
    Become(String),
    Reload { cmd: String, delimiter: u8 },
}

/// Deterministic in-memory `ActionExecutor` for headless TUI and unit tests.
#[derive(Debug, Default)]
pub struct MockActionExecutor {
    actions: Mutex<Vec<RecordedAction>>,
    reload_batches: Mutex<VecDeque<Vec<WalkedBatch>>>,
}

impl MockActionExecutor {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn push_reload_batches(&self, batches: Vec<WalkedBatch>) {
        self.reload_batches.lock().unwrap().push_back(batches);
    }

    pub fn recorded_actions(&self) -> Vec<RecordedAction> {
        self.actions.lock().unwrap().clone()
    }
}

impl ActionExecutor for MockActionExecutor {
    fn execute_foreground(&self, cmd: &str) -> io::Result<i32> {
        self.actions
            .lock()
            .unwrap()
            .push(RecordedAction::Foreground(cmd.to_string()));
        Ok(0)
    }

    fn execute_silent(&self, cmd: &str) -> io::Result<i32> {
        self.actions
            .lock()
            .unwrap()
            .push(RecordedAction::Silent(cmd.to_string()));
        Ok(0)
    }

    fn exec_become(&self, cmd: &str) -> io::Result<()> {
        self.actions
            .lock()
            .unwrap()
            .push(RecordedAction::Become(cmd.to_string()));
        Ok(())
    }

    fn spawn_reload(
        &self,
        cmd: &str,
        delimiter: u8,
        cancel: Arc<AtomicBool>,
    ) -> io::Result<mpsc::Receiver<WalkedBatch>> {
        self.actions.lock().unwrap().push(RecordedAction::Reload {
            cmd: cmd.to_string(),
            delimiter,
        });
        let (tx, rx) = mpsc::channel();
        if let Some(batches) = self.reload_batches.lock().unwrap().pop_front() {
            for batch in batches {
                if cancel.load(Ordering::Acquire) {
                    break;
                }
                if tx.send(batch).is_err() {
                    break;
                }
            }
        }
        Ok(rx)
    }
}
