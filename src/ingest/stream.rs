use std::io;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{mpsc, Arc};
use std::thread;
use std::time::{Duration, Instant};

use crate::domain::WalkedBatch;
use crate::matcher::simd::find_byte;
#[cfg(unix)]
use crate::sys_poll::{poll_readable, read_fd, PollOutcome};

const STREAM_READ_BUF_BYTES: usize = 64 * 1024;
const STREAM_BATCH_MAX_BYTES: usize = 64 * 1024;
const STREAM_BATCH_MAX_LINES: usize = 2048;
const STREAM_CHANNEL_CAPACITY: usize = 16;
const FLUSH_TIMEOUT: Duration = Duration::from_millis(10);
#[cfg(unix)]
const POLL_TIMEOUT_MS: i32 = 10;

/// Allocates a 64 KiB read buffer with every page faulted into RAM eagerly.
/// Non-zero fill prevents lazy zero-page `calloc` mappings that trigger minor
/// page faults inside XNU `copyout` while holding `PIPE_LOCK`.
fn prefaulted_read_buf() -> Box<[u8]> {
    vec![1u8; STREAM_READ_BUF_BYTES].into_boxed_slice()
}

/// Sends `batch` with backpressure while polling `cancel` so cancellation cannot
/// deadlock when a bounded channel is full and the consumer has not dropped `rx`.
fn send_batch(
    tx: &mpsc::SyncSender<WalkedBatch>,
    mut batch: WalkedBatch,
    cancel: &AtomicBool,
) -> bool {
    loop {
        if cancel.load(Ordering::Acquire) {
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

/// Splits raw byte chunks strictly on `delimiter` into contiguous `WalkedBatch`es,
/// carrying incomplete trailing records across chunk boundaries.
struct BatchAccumulator {
    batch: WalkedBatch,
    carry: Vec<u8>,
    delimiter: u8,
    batch_start: Option<Instant>,
}

impl BatchAccumulator {
    fn new(delimiter: u8) -> Self {
        Self {
            batch: WalkedBatch::with_capacity(4096, 64),
            carry: Vec::new(),
            delimiter,
            batch_start: None,
        }
    }

    #[cfg(unix)]
    #[inline]
    fn has_pending(&self) -> bool {
        !self.batch.is_empty()
    }

    #[inline]
    fn should_flush_timeout(&self) -> bool {
        self.batch_start
            .map(|t| t.elapsed() >= FLUSH_TIMEOUT)
            .unwrap_or(false)
    }

    #[cfg(unix)]
    fn next_poll_timeout_ms(&self) -> i32 {
        match self.batch_start {
            Some(start) => {
                let rem = FLUSH_TIMEOUT.saturating_sub(start.elapsed());
                if rem.is_zero() {
                    0
                } else {
                    (rem.as_millis() as i32).clamp(1, POLL_TIMEOUT_MS)
                }
            }
            None => POLL_TIMEOUT_MS,
        }
    }

    fn flush(&mut self, tx: &mpsc::SyncSender<WalkedBatch>, cancel: &AtomicBool) -> bool {
        self.batch_start = None;
        if self.batch.is_empty() {
            return !cancel.load(Ordering::Acquire);
        }
        let mut ready = std::mem::replace(&mut self.batch, WalkedBatch::with_capacity(4096, 64));
        // Compact sparse slabs flushed early during slow-producer pauses so the
        // interactive arena does not retain unused capacity per small batch.
        if ready.slab.len().saturating_mul(2) < ready.slab.capacity() {
            ready.slab.shrink_to_fit();
        }
        if ready.spans.len().saturating_mul(2) < ready.spans.capacity() {
            ready.spans.shrink_to_fit();
        }
        send_batch(tx, ready, cancel)
    }

    fn push_record(
        &mut self,
        record: &[u8],
        tx: &mpsc::SyncSender<WalkedBatch>,
        cancel: &AtomicBool,
    ) -> bool {
        let len = record.len();
        if len > u32::MAX as usize {
            return true;
        }
        let cur_bytes = self.batch.slab.len();
        if !self.batch.is_empty()
            && (cur_bytes.saturating_add(len) > STREAM_BATCH_MAX_BYTES
                || cur_bytes.saturating_add(len) > u32::MAX as usize)
            && !self.flush(tx, cancel)
        {
            return false;
        }
        if self.batch.is_empty() {
            self.batch_start = Some(Instant::now());
        }
        let off = self.batch.slab.len() as u32;
        self.batch.slab.extend_from_slice(record);
        self.batch.spans.push((off, len as u32));
        if self.batch.spans.len() >= STREAM_BATCH_MAX_LINES
            || self.batch.slab.len() >= STREAM_BATCH_MAX_BYTES
        {
            return self.flush(tx, cancel);
        }
        true
    }

    fn ingest_chunk(
        &mut self,
        chunk: &[u8],
        tx: &mpsc::SyncSender<WalkedBatch>,
        cancel: &AtomicBool,
    ) -> bool {
        let mut pos = 0usize;
        while pos < chunk.len() {
            match find_byte(&chunk[pos..], self.delimiter) {
                Some(rel) => {
                    let end = pos + rel;
                    let seg = &chunk[pos..end];
                    if self.carry.is_empty() {
                        if !self.push_record(seg, tx, cancel) {
                            return false;
                        }
                    } else {
                        self.carry.extend_from_slice(seg);
                        let record = std::mem::take(&mut self.carry);
                        let ok = self.push_record(&record, tx, cancel);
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

    fn finish(&mut self, tx: &mpsc::SyncSender<WalkedBatch>, cancel: &AtomicBool) -> bool {
        if !self.carry.is_empty() {
            let record = std::mem::take(&mut self.carry);
            if !self.push_record(&record, tx, cancel) {
                return false;
            }
        }
        self.flush(tx, cancel)
    }
}

/// Streams delimiter-separated batches from a raw Unix file descriptor without
/// taking ownership of `fd`. Returns `true` on natural EOF/error, or `false` if
/// aborted by `cancel` or receiver disconnection.
#[cfg(unix)]
pub(crate) fn stream_unix_fd_to_sender(
    fd: std::ffi::c_int,
    delimiter: u8,
    cancel: &AtomicBool,
    tx: &mpsc::SyncSender<WalkedBatch>,
) -> bool {
    let mut read_buf = prefaulted_read_buf();
    let mut acc = BatchAccumulator::new(delimiter);

    loop {
        if cancel.load(Ordering::Acquire) {
            return false;
        }

        if acc.should_flush_timeout() && !acc.flush(tx, cancel) {
            return false;
        }

        let timeout_ms = acc.next_poll_timeout_ms();
        match poll_readable(fd, timeout_ms) {
            Ok(PollOutcome::Ready) => {}
            Ok(PollOutcome::Interrupted) => continue,
            Ok(PollOutcome::Timeout) => {
                if acc.has_pending() && !acc.flush(tx, cancel) {
                    return false;
                }
                continue;
            }
            Ok(PollOutcome::Closed) | Err(_) => return acc.finish(tx, cancel),
        }

        let n = match read_fd(fd, &mut read_buf) {
            Ok(0) => return acc.finish(tx, cancel),
            Ok(n) => n,
            Err(e)
                if e.kind() == io::ErrorKind::Interrupted
                    || e.kind() == io::ErrorKind::WouldBlock =>
            {
                continue;
            }
            Err(_) => return acc.finish(tx, cancel),
        };

        if !acc.ingest_chunk(&read_buf[..n], tx, cancel) {
            return false;
        }
        if acc.should_flush_timeout() && !acc.flush(tx, cancel) {
            return false;
        }
    }
}

/// Streams delimiter-separated batches from an arbitrary `io::Read` source.
/// Returns `true` on natural EOF/error, or `false` if aborted by `cancel` or
/// receiver disconnection.
pub(crate) fn stream_reader_to_sender<R: io::Read>(
    reader: &mut R,
    delimiter: u8,
    cancel: &AtomicBool,
    tx: &mpsc::SyncSender<WalkedBatch>,
) -> bool {
    let mut read_buf = prefaulted_read_buf();
    let mut acc = BatchAccumulator::new(delimiter);

    loop {
        if cancel.load(Ordering::Acquire) {
            return false;
        }
        match reader.read(&mut read_buf) {
            Ok(0) => return acc.finish(tx, cancel),
            Ok(n) => {
                if !acc.ingest_chunk(&read_buf[..n], tx, cancel) {
                    return false;
                }
                if acc.should_flush_timeout() && !acc.flush(tx, cancel) {
                    return false;
                }
            }
            Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
            Err(_) => return acc.finish(tx, cancel),
        }
    }
}

/// Spawns a background thread streaming delimiter-separated `WalkedBatch`es from
/// stdin (fd 0). On Unix, polls fd 0 with a 10 ms flush timeout so slow pipe
/// producers render initial results promptly without waiting for EOF.
pub fn spawn_stdin_stream(
    delimiter: u8,
    cancel: Arc<AtomicBool>,
) -> (mpsc::Receiver<WalkedBatch>, thread::JoinHandle<()>) {
    #[cfg(unix)]
    {
        let (tx, rx) = mpsc::sync_channel::<WalkedBatch>(STREAM_CHANNEL_CAPACITY);
        let handle = thread::spawn(move || {
            let _ = stream_unix_fd_to_sender(0, delimiter, &cancel, &tx);
        });
        (rx, handle)
    }
    #[cfg(not(unix))]
    {
        spawn_reader_stream(io::stdin(), delimiter, cancel)
    }
}

/// Spawns a background thread streaming delimiter-separated `WalkedBatch`es from
/// any `io::Read` source, carrying partial records across reads and honoring `cancel`.
pub fn spawn_reader_stream<R: io::Read + Send + 'static>(
    mut reader: R,
    delimiter: u8,
    cancel: Arc<AtomicBool>,
) -> (mpsc::Receiver<WalkedBatch>, thread::JoinHandle<()>) {
    let (tx, rx) = mpsc::sync_channel::<WalkedBatch>(STREAM_CHANNEL_CAPACITY);
    let handle = thread::spawn(move || {
        let _ = stream_reader_to_sender(&mut reader, delimiter, &cancel, &tx);
    });
    (rx, handle)
}
