use std::io::{self, Read, Write};
use std::sync::Arc;

use crate::domain::ItemSpan;
use crate::ingest::chunk::{ChunkBytes, CorpusSnapshot, ItemChunk};
use crate::ingest::mmap::{fd_is_at_start, ReadOnlyMmap};
use crate::ports::{CorpusStore, ResultSink};
use crate::walker::WalkedBatch;

/// Default slab chunk size when reading piped stdin (4 MiB).
pub const STDIN_SLAB_BYTES: usize = 4 * 1024 * 1024;
/// Reusable read buffer size for piped stdin ingestion (256 KiB).
const STDIN_READ_BUF_BYTES: usize = 256 * 1024;
/// Default output buffer capacity for `BufferedStdoutSink` (512 KiB).
pub const STDOUT_BUFFER_BYTES: usize = 512 * 1024;
/// Maximum single direct-write chunk size for `BufferedStdoutSink::write_raw` (2 MiB).
/// Chunking huge single slices (e.g., multi-hundred-MiB `mmap` passthrough) avoids macOS APFS
/// large-write cluster-allocation stalls while keeping syscall overhead negligible.
pub const MAX_DIRECT_WRITE_BYTES: usize = 2 * 1024 * 1024;
/// Stack buffer size for zero-heap-allocation piped stdin passthrough (16 KiB).
const STREAM_PASSTHROUGH_BUF_BYTES: usize = 16 * 1024;

#[derive(Debug)]
enum ArenaBacking {
    Mmap(ReadOnlyMmap),
    Slabs(Vec<Vec<u8>>),
}

/// Zero-copy candidate corpus arena supporting either a single read-only `mmap`
/// slab (for regular-file stdin) or contiguous 4 MiB byte slabs (for piped stdin
/// or parallel directory walker batches).
#[derive(Debug)]
pub struct CorpusArena {
    backing: ArenaBacking,
    total_bytes: usize,
}

impl CorpusArena {
    pub fn empty() -> Self {
        Self {
            backing: ArenaBacking::Slabs(Vec::new()),
            total_bytes: 0,
        }
    }

    pub fn from_mmap(mmap: ReadOnlyMmap) -> Self {
        let total_bytes = mmap.len();
        Self {
            backing: ArenaBacking::Mmap(mmap),
            total_bytes,
        }
    }

    pub fn from_bytes(bytes: Vec<u8>) -> Self {
        if bytes.is_empty() {
            return Self::empty();
        }
        let total_bytes = bytes.len();
        Self {
            backing: ArenaBacking::Slabs(vec![bytes]),
            total_bytes,
        }
    }

    pub fn from_slabs(slabs: Vec<Vec<u8>>) -> Self {
        let total_bytes: usize = slabs.iter().map(|s| s.len()).sum();
        Self {
            backing: ArenaBacking::Slabs(slabs),
            total_bytes,
        }
    }

    /// Attempts to zero-copy `mmap` stdin (fd 0) if it is a regular file at offset 0 with size
    /// in `1..=u32::MAX`. Returns `None` for pipes, sockets, empty files, or non-zero offsets.
    pub fn try_mmap_stdin() -> Option<Self> {
        if fd_is_at_start(0) {
            if let Some(mmap) = ReadOnlyMmap::from_raw_fd(0) {
                return Some(Self::from_mmap(mmap));
            }
        }
        None
    }

    #[inline]
    pub fn is_mmap(&self) -> bool {
        matches!(self.backing, ArenaBacking::Mmap(_))
    }

    /// Ingests standard input (fd 0): maps regular files positioned at byte 0 via `ReadOnlyMmap`,
    /// or otherwise reads into 4 MiB slabs aligned on `delimiter` boundaries.
    pub fn from_stdin(delimiter: u8) -> io::Result<Self> {
        if let Some(arena) = Self::try_mmap_stdin() {
            return Ok(arena);
        }
        let stdin = io::stdin();
        let locked = stdin.lock();
        Self::from_reader(locked, delimiter)
    }

    /// Reads an arbitrary `Read` source into 4 MiB slabs without splitting any
    /// `delimiter`-terminated record across slab boundaries.
    pub fn from_reader<R: Read>(reader: R, delimiter: u8) -> io::Result<Self> {
        Self::from_reader_with_slab_size(reader, delimiter, STDIN_SLAB_BYTES)
    }

    /// Reads an arbitrary `Read` source into slabs targeting `slab_target` bytes each,
    /// carrying incomplete trailing records into the next slab.
    pub fn from_reader_with_slab_size<R: Read>(
        mut reader: R,
        delimiter: u8,
        slab_target: usize,
    ) -> io::Result<Self> {
        let base_target = slab_target.max(1);
        let mut slabs: Vec<Vec<u8>> = Vec::new();
        let mut carry: Vec<u8> = Vec::new();
        let mut read_buf = vec![0u8; STDIN_READ_BUF_BYTES.min(base_target.max(4096))];
        let mut total_bytes = 0usize;

        loop {
            let mut buf = std::mem::take(&mut carry);
            let hit_eof = read_delimited_slab(
                &mut reader,
                delimiter,
                base_target,
                &mut read_buf,
                &mut buf,
                &mut carry,
            )?;

            if !buf.is_empty() {
                total_bytes += buf.len();
                slabs.push(buf);
            }

            if hit_eof {
                break;
            }
        }

        Ok(Self {
            backing: ArenaBacking::Slabs(slabs),
            total_bytes,
        })
    }

    /// Consumes parallel walker `WalkedBatch`es with zero byte copies, storing each
    /// non-empty slab directly and producing deterministic sequential `ItemSpan`s.
    pub fn from_walked_batches(batches: Vec<WalkedBatch>) -> (Self, Vec<ItemSpan>) {
        let total_spans: usize = batches.iter().map(|b| b.spans.len()).sum();
        let mut slabs = Vec::with_capacity(batches.len());
        let mut spans = Vec::with_capacity(total_spans);
        let mut total_bytes = 0usize;
        let mut next_index = 0u32;

        for batch in batches {
            if batch.spans.is_empty() {
                continue;
            }
            let slab_id = slabs.len() as u32;
            total_bytes += batch.slab.len();
            slabs.push(batch.slab);
            append_batch_spans(slab_id, batch.spans, &mut next_index, &mut spans);
        }

        (
            Self {
                backing: ArenaBacking::Slabs(slabs),
                total_bytes,
            },
            spans,
        )
    }

    /// Appends a single `WalkedBatch` into a slab-backed arena (for streaming TUI ingestion),
    /// returning the assigned `ItemSpan`s starting at `*next_index`.
    /// Returns an empty `Vec` if `batch` is empty or the arena is mmap-backed.
    pub fn push_walked_batch(&mut self, batch: WalkedBatch, next_index: &mut u32) -> Vec<ItemSpan> {
        if batch.spans.is_empty() {
            return Vec::new();
        }
        let ArenaBacking::Slabs(ref mut slabs) = self.backing else {
            return Vec::new();
        };
        let slab_id = slabs.len() as u32;
        self.total_bytes += batch.slab.len();
        slabs.push(batch.slab);

        let mut out = Vec::with_capacity(batch.spans.len());
        append_batch_spans(slab_id, batch.spans, next_index, &mut out);
        out
    }

    /// Consumes this arena into an immutable `CorpusSnapshot` (`<= 256 KiB`, `<= 4096` lines per
    /// chunk) plus extracted `--header-lines` with zero byte copies.
    pub fn into_snapshot(
        self,
        delimiter: u8,
        header_lines: usize,
        corpus_epoch: u64,
    ) -> (CorpusSnapshot, Vec<Vec<u8>>) {
        let mut header_remaining = header_lines;
        let mut header_out = Vec::with_capacity(header_lines);
        let mut sealed: Vec<Arc<ItemChunk>> = Vec::new();

        match self.backing {
            ArenaBacking::Mmap(mmap) => {
                let mmap = Arc::new(mmap);
                let chunks = ItemChunk::from_delimited_backing(
                    mmap.as_slice(),
                    delimiter,
                    &mut header_remaining,
                    &mut header_out,
                    |start, len| ChunkBytes::MmapSlice {
                        mmap: Arc::clone(&mmap),
                        start,
                        len,
                    },
                );
                sealed.extend(chunks.into_iter().map(Arc::new));
            }
            ArenaBacking::Slabs(slabs) => {
                for slab in slabs {
                    if slab.is_empty() {
                        continue;
                    }
                    let shared = Arc::new(slab);
                    let chunks = ItemChunk::from_delimited_backing(
                        shared.as_slice(),
                        delimiter,
                        &mut header_remaining,
                        &mut header_out,
                        |start, len| ChunkBytes::SharedSlice {
                            buf: Arc::clone(&shared),
                            start,
                            len,
                        },
                    );
                    sealed.extend(chunks.into_iter().map(Arc::new));
                }
            }
        }

        (
            CorpusSnapshot::from_sealed(corpus_epoch, sealed, true),
            header_out,
        )
    }
}

#[inline]
fn append_batch_spans(
    slab_id: u32,
    batch_spans: Vec<(u32, u32)>,
    next_index: &mut u32,
    out: &mut Vec<ItemSpan>,
) {
    for (offset, len) in batch_spans {
        out.push(ItemSpan {
            slab_id,
            offset,
            len,
            index: *next_index,
        });
        *next_index = next_index.saturating_add(1);
    }
}

/// Reads the next `delimiter`-aligned slab from `reader` into `slab`, carrying any incomplete
/// trailing record across calls in `carry`.
///
/// Preconditions: `slab` holds any carry bytes from the previous call (which contain no
/// `delimiter`), and `carry` is empty on entry.
///
/// Returns `Ok(true)` if EOF was reached, `Ok(false)` if more input may remain, or
/// `Err(InvalidData)` if a single record exceeds `u32::MAX` bytes. Retries `EINTR` transparently
/// and grows `slab` past `slab_target` when a single record exceeds it.
pub fn read_delimited_slab<R: Read>(
    reader: &mut R,
    delimiter: u8,
    slab_target: usize,
    read_buf: &mut [u8],
    slab: &mut Vec<u8>,
    carry: &mut Vec<u8>,
) -> io::Result<bool> {
    read_delimited_slab_bounded(
        reader,
        delimiter,
        slab_target,
        u32::MAX as usize,
        read_buf,
        slab,
        carry,
    )
}

pub(crate) fn read_delimited_slab_bounded<R: Read>(
    reader: &mut R,
    delimiter: u8,
    slab_target: usize,
    max_slab_bytes: usize,
    read_buf: &mut [u8],
    slab: &mut Vec<u8>,
    carry: &mut Vec<u8>,
) -> io::Result<bool> {
    let max_slab = max_slab_bytes.max(1);
    if slab.len() > max_slab {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "single delimited record exceeds maximum slab size",
        ));
    }
    let base_target = slab_target.clamp(1, max_slab);
    let mut target = base_target.max(slab.len().saturating_add(1)).min(max_slab);
    if slab.capacity() < target {
        slab.reserve(target - slab.len());
    }

    loop {
        // Carry and earlier growth steps contain no delimiter. Scanning the prefix
        // again on each growth step would make long records quadratic.
        let scan_start = slab.len();
        while slab.len() < target {
            let to_read = (target - slab.len()).min(read_buf.len());
            match reader.read(&mut read_buf[..to_read]) {
                Ok(0) => return Ok(true),
                Ok(n) => slab.extend_from_slice(&read_buf[..n]),
                Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
                Err(e) => return Err(e),
            }
        }

        // Split on the last delimiter so neither a record nor a UTF-8 sequence crosses slabs.
        if let Some(last_delim) = crate::matcher::simd::rfind_byte(&slab[scan_start..], delimiter) {
            let split_at = scan_start + last_delim + 1;
            if split_at < slab.len() {
                carry.extend_from_slice(&slab[split_at..]);
                slab.truncate(split_at);
            }
            return Ok(false);
        }

        if slab.len() >= max_slab {
            // Probe one byte to distinguish an exact-limit record from an oversized one.
            let mut probe = [0u8; 1];
            loop {
                match reader.read(&mut probe) {
                    Ok(0) => return Ok(true),
                    Ok(_) if probe[0] == delimiter => return Ok(false),
                    Ok(_) => {
                        return Err(io::Error::new(
                            io::ErrorKind::InvalidData,
                            "single delimited record exceeds maximum slab size",
                        ));
                    }
                    Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
                    Err(e) => return Err(e),
                }
            }
        }

        // Single record exceeds current slab target: grow up to `max_slab` until delimiter or EOF.
        let next_target = slab.len().saturating_add(base_target).min(max_slab);
        slab.reserve(next_target - slab.len());
        target = next_target;
    }
}

impl CorpusStore for CorpusArena {
    #[inline]
    fn get_bytes(&self, span: ItemSpan) -> &[u8] {
        let slab = self.slab_bytes(span.slab_id as usize);
        let start = span.offset as usize;
        &slab[start..start + span.len as usize]
    }

    #[inline]
    fn total_bytes(&self) -> usize {
        self.total_bytes
    }

    #[inline]
    fn slab_count(&self) -> usize {
        match &self.backing {
            ArenaBacking::Mmap(_) => 1,
            ArenaBacking::Slabs(v) => v.len(),
        }
    }

    #[inline]
    fn slab_bytes(&self, slab_id: usize) -> &[u8] {
        match &self.backing {
            ArenaBacking::Mmap(m) => {
                assert_eq!(slab_id, 0, "mmap-backed corpus has only slab 0");
                m.as_slice()
            }
            ArenaBacking::Slabs(v) => &v[slab_id],
        }
    }
}

/// Splits `data` into up to `parts` non-overlapping, non-empty `(start, end)` byte ranges
/// strictly aligned on `delimiter` boundaries in O(parts * avg_line_len) time.
///
/// Guarantees for non-empty `data`:
/// - `ranges[0].0 == 0` and `ranges.last().unwrap().1 == data.len()`
/// - `ranges[i].0 < ranges[i].1` for all `i`
/// - `ranges[i].1 == ranges[i + 1].0` for all `i + 1 < ranges.len()`
/// - `data[ranges[i].1 - 1] == delimiter` for every internal split `i + 1 < ranges.len()`
/// - Returns empty `Vec` iff `data.is_empty()`.
pub fn partition_delimited_ranges(data: &[u8], delimiter: u8, parts: usize) -> Vec<(usize, usize)> {
    let len = data.len();
    if len == 0 {
        return Vec::new();
    }
    let parts = parts.max(1);
    if parts == 1 {
        return vec![(0, len)];
    }

    let mut ranges = Vec::with_capacity(parts);
    let mut cursor = 0usize;

    while cursor < len {
        let remaining_parts = parts - ranges.len();
        if remaining_parts <= 1 {
            ranges.push((cursor, len));
            break;
        }
        let remaining_bytes = len - cursor;
        let step = remaining_bytes / remaining_parts;
        let search_start = cursor + step;
        if search_start >= len {
            ranges.push((cursor, len));
            break;
        }
        match data[search_start..].iter().position(|&b| b == delimiter) {
            Some(rel) => {
                let end = search_start + rel + 1;
                ranges.push((cursor, end));
                cursor = end;
            }
            None => {
                ranges.push((cursor, len));
                break;
            }
        }
    }

    ranges
}

/// Buffered `ResultSink` (default 512 KiB buffer) batching output writes.
pub struct BufferedStdoutSink<W: Write> {
    writer: Option<W>,
    buf: Vec<u8>,
    cap: usize,
}

impl<W: Write> BufferedStdoutSink<W> {
    pub fn new(writer: W) -> Self {
        Self::with_capacity(writer, STDOUT_BUFFER_BYTES)
    }

    pub fn with_capacity(writer: W, capacity: usize) -> Self {
        let cap = capacity.max(1);
        Self {
            writer: Some(writer),
            buf: Vec::with_capacity(cap),
            cap,
        }
    }

    #[inline]
    pub fn buffer_capacity(&self) -> usize {
        self.cap
    }

    #[inline]
    pub fn get_ref(&self) -> &W {
        self.writer
            .as_ref()
            .expect("BufferedStdoutSink inner writer already taken")
    }

    #[inline]
    pub fn get_mut(&mut self) -> &mut W {
        self.writer
            .as_mut()
            .expect("BufferedStdoutSink inner writer already taken")
    }

    /// Flushes any buffered bytes and returns the underlying writer.
    pub fn into_inner(mut self) -> io::Result<W> {
        self.flush()?;
        Ok(self
            .writer
            .take()
            .expect("BufferedStdoutSink inner writer already taken"))
    }
}

impl<W: Write> ResultSink for BufferedStdoutSink<W> {
    #[inline]
    fn write_item(&mut self, bytes: &[u8], delimiter: u8) -> io::Result<()> {
        let needed = bytes.len().saturating_add(1);
        if self.buf.len().saturating_add(needed) > self.cap {
            self.flush()?;
        }
        if needed > self.cap {
            let w = self.get_mut();
            for chunk in bytes.chunks(MAX_DIRECT_WRITE_BYTES) {
                w.write_all(chunk)?;
            }
            w.write_all(&[delimiter])?;
            return Ok(());
        }
        self.buf.extend_from_slice(bytes);
        self.buf.push(delimiter);
        Ok(())
    }

    #[inline]
    fn write_raw(&mut self, bytes: &[u8]) -> io::Result<()> {
        if self.buf.len().saturating_add(bytes.len()) > self.cap {
            self.flush()?;
        }
        if bytes.len() > self.cap {
            let w = self.get_mut();
            for chunk in bytes.chunks(MAX_DIRECT_WRITE_BYTES) {
                w.write_all(chunk)?;
            }
            return Ok(());
        }
        self.buf.extend_from_slice(bytes);
        Ok(())
    }

    fn flush(&mut self) -> io::Result<()> {
        if let Some(ref mut w) = self.writer {
            if !self.buf.is_empty() {
                let res = w.write_all(&self.buf);
                self.buf.clear();
                res?;
            }
            w.flush()?;
        }
        Ok(())
    }
}

impl<W: Write> Drop for BufferedStdoutSink<W> {
    fn drop(&mut self) {
        if let Some(ref mut w) = self.writer {
            if !self.buf.is_empty() {
                let _ = w.write_all(&self.buf);
                self.buf.clear();
                let _ = w.flush();
            }
        }
    }
}

/// In-memory `ResultSink` capturing written output bytes (for unit/integration tests).
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct VecSink {
    pub bytes: Vec<u8>,
}

impl VecSink {
    pub fn new() -> Self {
        Self { bytes: Vec::new() }
    }

    #[inline]
    pub fn as_bytes(&self) -> &[u8] {
        &self.bytes
    }

    #[inline]
    pub fn into_bytes(self) -> Vec<u8> {
        self.bytes
    }
}

impl ResultSink for VecSink {
    #[inline]
    fn write_item(&mut self, bytes: &[u8], delimiter: u8) -> io::Result<()> {
        self.bytes.extend_from_slice(bytes);
        self.bytes.push(delimiter);
        Ok(())
    }

    #[inline]
    fn write_raw(&mut self, bytes: &[u8]) -> io::Result<()> {
        self.bytes.extend_from_slice(bytes);
        Ok(())
    }

    #[inline]
    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

/// Streams an arbitrary `Read` source directly into `sink` using a fixed 16 KiB stack buffer
/// (zero heap allocations), translating `delimiter` to `output_delimiter` when they differ,
/// retrying `EINTR`, and appending a trailing `output_delimiter` if the final input byte was
/// not `delimiter`.
///
/// Returns `Ok(1)` if any bytes were written, or `Ok(0)` if the input stream was empty.
pub fn stream_reader_passthrough<R: Read>(
    mut reader: R,
    delimiter: u8,
    output_delimiter: u8,
    sink: &mut dyn ResultSink,
) -> io::Result<usize> {
    let mut buf = [0u8; STREAM_PASSTHROUGH_BUF_BYTES];
    let mut last_input_byte: Option<u8> = None;

    loop {
        let n = match reader.read(&mut buf) {
            Ok(0) => break,
            Ok(n) => n,
            Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
            Err(e) => return Err(e),
        };
        last_input_byte = Some(buf[n - 1]);
        if delimiter != output_delimiter {
            for b in &mut buf[..n] {
                if *b == delimiter {
                    *b = output_delimiter;
                }
            }
        }
        sink.write_raw(&buf[..n])?;
    }

    if let Some(last) = last_input_byte {
        if last != delimiter {
            sink.write_raw(&[output_delimiter])?;
        }
        sink.flush()?;
        Ok(1)
    } else {
        Ok(0)
    }
}

/// Streams piped stdin directly to `sink` using a fixed 16 KiB stack buffer,
/// retrying `EINTR` and appending a trailing `output_delimiter` if missing.
/// Returns `1` if any bytes were written, or `0` if stdin was empty.
pub fn stream_stdin_passthrough(
    delimiter: u8,
    output_delimiter: u8,
    sink: &mut dyn ResultSink,
) -> io::Result<usize> {
    let stdin = io::stdin();
    let locked = stdin.lock();
    stream_reader_passthrough(locked, delimiter, output_delimiter, sink)
}
