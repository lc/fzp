use std::io;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{mpsc, Arc};
use std::thread;
use std::time::{Duration, Instant};

use crate::domain::WalkedBatch;
use crate::matcher::simd::{find_byte, rfind_byte};
#[cfg(unix)]
use crate::sys_poll::{poll_readable, read_fd, PollOutcome};

pub(crate) const STREAM_READ_BUF_BYTES: usize = 256 * 1024;
pub(crate) const STREAM_BATCH_MAX_BYTES: usize = 256 * 1024;
pub(crate) const STREAM_BATCH_MAX_LINES: usize = 4096;
pub(crate) const STREAM_CHANNEL_CAPACITY: usize = 64;
const FLUSH_TIMEOUT: Duration = Duration::from_millis(10);
#[cfg(unix)]
const POLL_TIMEOUT_MS: i32 = 10;
const FULL_SEND_YIELD_SPINS: u8 = 4;

/// Allocates a read buffer with every page faulted into RAM eagerly.
/// Non-zero fill prevents lazy zero-page `calloc` mappings that trigger minor
/// page faults inside XNU `copyout` while holding `PIPE_LOCK`.
pub(crate) fn prefaulted_read_buf() -> Box<[u8]> {
    vec![1u8; STREAM_READ_BUF_BYTES].into_boxed_slice()
}

/// Sends `batch` with backpressure while polling `is_aborted` so cancellation cannot
/// deadlock when a bounded channel is full and the consumer has not dropped `rx`.
pub(crate) fn send_batch_while<F: Fn() -> bool>(
    tx: &mpsc::SyncSender<WalkedBatch>,
    mut batch: WalkedBatch,
    is_aborted: &F,
) -> bool {
    let mut yields: u8 = 0;
    loop {
        if is_aborted() {
            return false;
        }
        match tx.try_send(batch) {
            Ok(()) => return true,
            Err(mpsc::TrySendError::Full(b)) => {
                batch = b;
                if yields < FULL_SEND_YIELD_SPINS {
                    yields += 1;
                    thread::yield_now();
                } else {
                    thread::sleep(Duration::from_millis(1));
                }
            }
            Err(mpsc::TrySendError::Disconnected(_)) => return false,
        }
    }
}

/// Splits raw byte chunks strictly on `delimiter` into contiguous `WalkedBatch`es,
/// carrying incomplete trailing records across chunk boundaries.
///
/// Producer invariants enforced on every emitted batch:
/// - `batch.spans.len() <= STREAM_BATCH_MAX_LINES` (4096, guaranteed `<= u16::MAX`).
/// - Every multi-record batch has uniform `sep_pad = 1` (each record is followed by
///   one `delimiter` byte in `slab`), so `ItemChunk::from_walked_batch` ingests it zero-copy.
/// - Oversized records (`>= STREAM_BATCH_MAX_BYTES`, up to `u32::MAX`) emit as singleton
///   batches (`spans.len() == 1`) by moving `carry` directly without double-copying.
pub(crate) struct BatchAccumulator {
    batch: WalkedBatch,
    carry: Vec<u8>,
    delimiter: u8,
    batch_start: Option<Instant>,
    ema_span_cap: usize,
}

impl BatchAccumulator {
    pub(crate) fn new(delimiter: u8) -> Self {
        Self {
            batch: WalkedBatch::with_capacity(4096, 64),
            carry: Vec::new(),
            delimiter,
            batch_start: None,
            ema_span_cap: 64,
        }
    }

    #[cfg(unix)]
    #[inline]
    pub(crate) fn has_pending(&self) -> bool {
        !self.batch.is_empty()
    }

    #[inline]
    pub(crate) fn should_flush_timeout(&self) -> bool {
        self.batch_start
            .map(|t| t.elapsed() >= FLUSH_TIMEOUT)
            .unwrap_or(false)
    }

    #[cfg(unix)]
    pub(crate) fn next_poll_timeout_ms(&self) -> i32 {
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

    fn flush_with_mode<F: Fn() -> bool>(
        &mut self,
        tx: &mpsc::SyncSender<WalkedBatch>,
        is_aborted: &F,
        full_batch: bool,
    ) -> bool {
        self.batch_start = None;
        if self.batch.is_empty() {
            return !is_aborted();
        }
        let ready_lines = self.batch.spans.len();
        let next = if full_batch {
            let est = ready_lines.saturating_add(ready_lines / 8);
            self.ema_span_cap = est.clamp(64, STREAM_BATCH_MAX_LINES);
            WalkedBatch::with_capacity(STREAM_BATCH_MAX_BYTES, self.ema_span_cap)
        } else {
            WalkedBatch::with_capacity(4096, 64)
        };
        let mut ready = std::mem::replace(&mut self.batch, next);
        // Compact sparse slabs flushed early during slow-producer pauses so the
        // chunk store does not retain unused capacity per trickle batch.
        if ready.slab.len().saturating_mul(2) < ready.slab.capacity() {
            ready.slab.shrink_to_fit();
        }
        if ready.spans.len().saturating_mul(2) < ready.spans.capacity() {
            ready.spans.shrink_to_fit();
        }
        send_batch_while(tx, ready, is_aborted)
    }

    pub(crate) fn flush<F: Fn() -> bool>(
        &mut self,
        tx: &mpsc::SyncSender<WalkedBatch>,
        is_aborted: &F,
    ) -> bool {
        self.flush_with_mode(tx, is_aborted, false)
    }

    /// Emits an owned giant record (`>= STREAM_BATCH_MAX_BYTES`, `<= u32::MAX`) as a
    /// zero-copy singleton batch so `carry` neither double-copies nor pins huge capacity.
    fn emit_owned_giant<F: Fn() -> bool>(
        &mut self,
        slab: Vec<u8>,
        tx: &mpsc::SyncSender<WalkedBatch>,
        is_aborted: &F,
    ) -> bool {
        let len = slab.len();
        if len > u32::MAX as usize {
            return !is_aborted();
        }
        if !self.batch.is_empty() && !self.flush_with_mode(tx, is_aborted, true) {
            return false;
        }
        let singleton = WalkedBatch {
            slab,
            spans: vec![(0, len as u32)],
        };
        send_batch_while(tx, singleton, is_aborted)
    }

    fn push_record<F: Fn() -> bool>(
        &mut self,
        record: &[u8],
        tx: &mpsc::SyncSender<WalkedBatch>,
        is_aborted: &F,
    ) -> bool {
        let len = record.len();
        if len > u32::MAX as usize {
            return true;
        }
        if len >= STREAM_BATCH_MAX_BYTES {
            return self.emit_owned_giant(record.to_vec(), tx, is_aborted);
        }
        let needed = len + 1;
        let cur_bytes = self.batch.slab.len();
        if !self.batch.is_empty()
            && (cur_bytes.saturating_add(needed) > STREAM_BATCH_MAX_BYTES
                || cur_bytes.saturating_add(needed) > u32::MAX as usize
                || self.batch.spans.len() >= STREAM_BATCH_MAX_LINES)
            && !self.flush_with_mode(tx, is_aborted, true)
        {
            return false;
        }
        if self.batch.is_empty() {
            self.batch_start = Some(Instant::now());
        }
        let off = self.batch.slab.len() as u32;
        self.batch.slab.extend_from_slice(record);
        self.batch.slab.push(self.delimiter);
        self.batch.spans.push((off, len as u32));
        if self.batch.spans.len() >= STREAM_BATCH_MAX_LINES
            || self.batch.slab.len() >= STREAM_BATCH_MAX_BYTES
        {
            return self.flush_with_mode(tx, is_aborted, true);
        }
        true
    }

    pub(crate) fn ingest_chunk<F: Fn() -> bool>(
        &mut self,
        chunk: &[u8],
        tx: &mpsc::SyncSender<WalkedBatch>,
        is_aborted: &F,
    ) -> bool {
        let mut pos = 0usize;
        if !self.carry.is_empty() {
            match find_byte(chunk, self.delimiter) {
                Some(rel) => {
                    self.carry.extend_from_slice(&chunk[..rel]);
                    if self.carry.len() >= STREAM_BATCH_MAX_BYTES {
                        let owned = std::mem::take(&mut self.carry);
                        if !self.emit_owned_giant(owned, tx, is_aborted) {
                            return false;
                        }
                    } else {
                        let record = std::mem::take(&mut self.carry);
                        let ok = self.push_record(&record, tx, is_aborted);
                        self.carry = record;
                        self.carry.clear();
                        if !ok {
                            return false;
                        }
                    }
                    pos = rel + 1;
                }
                None => {
                    self.carry.extend_from_slice(chunk);
                    return true;
                }
            }
        }

        if pos >= chunk.len() {
            return true;
        }
        let rem = &chunk[pos..];
        let Some(last_delim) = rfind_byte(rem, self.delimiter) else {
            self.carry.extend_from_slice(rem);
            return true;
        };

        let complete = &rem[..last_delim + 1];
        let tail = &rem[last_delim + 1..];

        // Bulk-copy complete delimited segments while strictly enforcing both
        // `STREAM_BATCH_MAX_BYTES` and `STREAM_BATCH_MAX_LINES` (4096) with uniform `sep_pad = 1`.
        let mut slice_start = 0usize;
        while slice_start < complete.len() {
            if (self.batch.spans.len() >= STREAM_BATCH_MAX_LINES
                || self.batch.slab.len() >= STREAM_BATCH_MAX_BYTES)
                && !self.flush_with_mode(tx, is_aborted, true)
            {
                return false;
            }
            let rem_lines = STREAM_BATCH_MAX_LINES - self.batch.spans.len();
            let rem_bytes = STREAM_BATCH_MAX_BYTES.saturating_sub(self.batch.slab.len());
            let base_off = self.batch.slab.len() as u32;
            let batch_was_empty = self.batch.is_empty();

            let mut cur = slice_start;
            let mut count = 0usize;
            let mut skipped_oversized = false;
            while cur < complete.len() && count < rem_lines {
                let rel = match find_byte(&complete[cur..], self.delimiter) {
                    Some(r) => r,
                    None => break,
                };
                let next_cur = cur + rel + 1;
                if rel > u32::MAX as usize {
                    if count == 0 {
                        slice_start = next_cur;
                        skipped_oversized = true;
                    }
                    break;
                }
                let span_bytes = next_cur - slice_start;
                if span_bytes > rem_bytes && (!batch_was_empty || count > 0) {
                    break;
                }
                let rec_off = base_off + (cur - slice_start) as u32;
                self.batch.spans.push((rec_off, rel as u32));
                cur = next_cur;
                count += 1;
                if span_bytes >= rem_bytes {
                    break;
                }
            }

            if skipped_oversized {
                continue;
            }
            if count == 0 {
                // Non-empty batch could not fit the next record; flush and retry into a fresh batch.
                if !self.flush_with_mode(tx, is_aborted, true) {
                    return false;
                }
                continue;
            }
            if batch_was_empty {
                self.batch_start = Some(Instant::now());
            }
            self.batch
                .slab
                .extend_from_slice(&complete[slice_start..cur]);
            slice_start = cur;
            if (self.batch.spans.len() >= STREAM_BATCH_MAX_LINES
                || self.batch.slab.len() >= STREAM_BATCH_MAX_BYTES)
                && !self.flush_with_mode(tx, is_aborted, true)
            {
                return false;
            }
        }

        if !tail.is_empty() {
            self.carry.extend_from_slice(tail);
        }
        true
    }

    pub(crate) fn finish<F: Fn() -> bool>(
        &mut self,
        tx: &mpsc::SyncSender<WalkedBatch>,
        is_aborted: &F,
    ) -> bool {
        if !self.carry.is_empty() {
            let owned = std::mem::take(&mut self.carry);
            if owned.len() >= STREAM_BATCH_MAX_BYTES {
                if !self.emit_owned_giant(owned, tx, is_aborted) {
                    return false;
                }
            } else if !self.push_record(&owned, tx, is_aborted) {
                return false;
            }
        }
        self.flush(tx, is_aborted)
    }
}

/// Streams delimiter-separated batches from a raw Unix file descriptor without
/// taking ownership of `fd`.
///
/// When `finish_on_error` is `true`, poll/read errors flush any trailing carry and return
/// `acc.finish(..)`; when `false` (subprocess reload pipes), errors flush pending records
/// and return `false` so the caller force-kills the child process group.
#[cfg(unix)]
pub(crate) fn stream_unix_fd_while<F: Fn() -> bool>(
    fd: std::ffi::c_int,
    delimiter: u8,
    finish_on_error: bool,
    is_aborted: &F,
    tx: &mpsc::SyncSender<WalkedBatch>,
) -> bool {
    let mut read_buf = prefaulted_read_buf();
    let mut acc = BatchAccumulator::new(delimiter);

    loop {
        if is_aborted() {
            return false;
        }

        if acc.should_flush_timeout() && !acc.flush(tx, is_aborted) {
            return false;
        }

        let timeout_ms = acc.next_poll_timeout_ms();
        match poll_readable(fd, timeout_ms) {
            Ok(PollOutcome::Ready) => {}
            Ok(PollOutcome::Interrupted) => continue,
            Ok(PollOutcome::Timeout) => {
                if acc.has_pending() && !acc.flush(tx, is_aborted) {
                    return false;
                }
                continue;
            }
            Ok(PollOutcome::Closed) | Err(_) => {
                return if finish_on_error {
                    acc.finish(tx, is_aborted)
                } else {
                    let _ = acc.flush(tx, is_aborted);
                    false
                };
            }
        }

        let n = match read_fd(fd, &mut read_buf) {
            Ok(0) => return acc.finish(tx, is_aborted),
            Ok(n) => n,
            Err(e)
                if e.kind() == io::ErrorKind::Interrupted
                    || e.kind() == io::ErrorKind::WouldBlock =>
            {
                continue;
            }
            Err(_) => {
                return if finish_on_error {
                    acc.finish(tx, is_aborted)
                } else {
                    let _ = acc.flush(tx, is_aborted);
                    false
                };
            }
        };

        if !acc.ingest_chunk(&read_buf[..n], tx, is_aborted) {
            return false;
        }
        if acc.should_flush_timeout() && !acc.flush(tx, is_aborted) {
            return false;
        }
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
    let is_aborted = || cancel.load(Ordering::Acquire);
    stream_unix_fd_while(fd, delimiter, true, &is_aborted, tx)
}

/// Streams delimiter-separated batches from an arbitrary `io::Read` source while
/// polling `is_aborted`.
pub(crate) fn stream_reader_while<R: io::Read, F: Fn() -> bool>(
    reader: &mut R,
    delimiter: u8,
    finish_on_error: bool,
    is_aborted: &F,
    tx: &mpsc::SyncSender<WalkedBatch>,
) -> bool {
    let mut read_buf = prefaulted_read_buf();
    let mut acc = BatchAccumulator::new(delimiter);

    loop {
        if is_aborted() {
            return false;
        }
        match reader.read(&mut read_buf) {
            Ok(0) => return acc.finish(tx, is_aborted),
            Ok(n) => {
                if !acc.ingest_chunk(&read_buf[..n], tx, is_aborted) {
                    return false;
                }
                if acc.should_flush_timeout() && !acc.flush(tx, is_aborted) {
                    return false;
                }
            }
            Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
            Err(_) => {
                return if finish_on_error {
                    acc.finish(tx, is_aborted)
                } else {
                    let _ = acc.flush(tx, is_aborted);
                    false
                };
            }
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
    let is_aborted = || cancel.load(Ordering::Acquire);
    stream_reader_while(reader, delimiter, true, &is_aborted, tx)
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
