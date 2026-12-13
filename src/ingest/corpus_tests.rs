use std::io::{self, Cursor, Read, Write};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{mpsc, Arc};

use crate::ingest::corpus::{
    partition_delimited_ranges, read_delimited_slab_bounded, stream_reader_passthrough,
    BufferedStdoutSink, CorpusArena, VecSink, MAX_DIRECT_WRITE_BYTES,
};
use crate::ingest::stream::stream_reader_to_sender;
use crate::ports::{CorpusStore, ResultSink};
use crate::walker::WalkedBatch;

#[cfg(any(
    target_os = "macos",
    all(
        target_os = "linux",
        any(
            target_arch = "x86_64",
            target_arch = "aarch64",
            target_arch = "riscv64"
        )
    )
))]
use crate::domain::ItemSpan;
#[cfg(any(
    target_os = "macos",
    all(
        target_os = "linux",
        any(
            target_arch = "x86_64",
            target_arch = "aarch64",
            target_arch = "riscv64"
        )
    )
))]
use crate::ingest::mmap::ReadOnlyMmap;
#[cfg(any(
    target_os = "macos",
    all(
        target_os = "linux",
        any(
            target_arch = "x86_64",
            target_arch = "aarch64",
            target_arch = "riscv64"
        )
    )
))]
use std::fs::{self, File};
#[cfg(any(
    target_os = "macos",
    all(
        target_os = "linux",
        any(
            target_arch = "x86_64",
            target_arch = "aarch64",
            target_arch = "riscv64"
        )
    )
))]
use std::time::{SystemTime, UNIX_EPOCH};

fn parse_records(bytes: &[u8], delim: u8) -> Vec<&[u8]> {
    if bytes.is_empty() {
        return Vec::new();
    }
    let trimmed = if bytes.last() == Some(&delim) {
        &bytes[..bytes.len() - 1]
    } else {
        bytes
    };
    trimmed.split(|&b| b == delim).collect()
}

#[test]
fn partition_delimited_ranges_all_edge_cases() {
    assert!(partition_delimited_ranges(b"", b'\n', 0).is_empty());
    assert!(partition_delimited_ranges(b"", b'\n', 8).is_empty());
    assert_eq!(partition_delimited_ranges(b"abc", b'\n', 0), vec![(0, 3)]);
    assert_eq!(partition_delimited_ranges(b"abc", b'\n', 1), vec![(0, 3)]);
    assert_eq!(partition_delimited_ranges(b"abc", b'\n', 8), vec![(0, 3)]);

    let cases: &[(&[u8], u8)] = &[
        (b"a\nb\nc\n", b'\n'),
        (b"a\nb\nc", b'\n'),
        (b"\n\n\n\n", b'\n'),
        (b"\n", b'\n'),
        (b"single_huge_line_without_any_delimiter_at_all", b'\n'),
        (
            b"very_long_first_line_1234567890_abcdef\nx\ny\nz\nw\n",
            b'\n',
        ),
        (b"a\nb\n\nc\n\n\nd", b'\n'),
        (b"foo\0bar\0\0baz\0", b'\0'),
        (b"foo\0bar\0baz", b'\0'),
    ];

    for &(data, delim) in cases {
        let expected = parse_records(data, delim);
        for parts in 0..=16 {
            let ranges = partition_delimited_ranges(data, delim, parts);
            assert!(!ranges.is_empty());
            assert!(ranges.len() <= parts.max(1));
            assert_eq!(ranges[0].0, 0);
            assert_eq!(ranges.last().unwrap().1, data.len());

            let mut combined = Vec::new();
            for (idx, &(s, e)) in ranges.iter().enumerate() {
                assert!(s < e, "empty range in {ranges:?}");
                if idx + 1 < ranges.len() {
                    assert_eq!(e, ranges[idx + 1].0);
                    assert_eq!(
                        data[e - 1],
                        delim,
                        "internal split not on delimiter for {data:?} parts={parts}"
                    );
                }
                combined.extend(parse_records(&data[s..e], delim));
            }
            assert_eq!(
                combined, expected,
                "record mismatch for {data:?} parts={parts} ranges={ranges:?}"
            );
        }
    }
}

/// Reader yielding at most 3 bytes per `read` call (simulates fragmented pipe reads).
struct TrickleReader<'a> {
    data: &'a [u8],
    pos: usize,
}

impl<'a> Read for TrickleReader<'a> {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        if self.pos >= self.data.len() {
            return Ok(0);
        }
        let n = buf.len().min(3).min(self.data.len() - self.pos);
        buf[..n].copy_from_slice(&self.data[self.pos..self.pos + n]);
        self.pos += n;
        Ok(n)
    }
}

#[test]
fn corpus_arena_from_reader_preserves_lines_across_slabs() {
    let input = b"short\nthis_is_a_much_longer_line_than_slab\na\n\nb\nlast_no_nl";
    for slab_target in [4usize, 8, 16, 64, 1024] {
        let arena = CorpusArena::from_reader_with_slab_size(
            TrickleReader {
                data: input,
                pos: 0,
            },
            b'\n',
            slab_target,
        )
        .unwrap();
        assert_eq!(arena.total_bytes(), input.len());
        assert!(!arena.is_mmap());

        let mut reconstructed = Vec::new();
        for s in 0..arena.slab_count() {
            let bytes = arena.slab_bytes(s);
            assert!(!bytes.is_empty());
            if s + 1 < arena.slab_count() {
                assert_eq!(
                    bytes.last(),
                    Some(&b'\n'),
                    "non-final slab split mid-line (target={slab_target})"
                );
            }
            reconstructed.extend_from_slice(bytes);
        }
        assert_eq!(reconstructed.as_slice(), input);
    }

    let empty = CorpusArena::from_reader(Cursor::new(b""), b'\n').unwrap();
    assert_eq!(empty.total_bytes(), 0);
    assert_eq!(empty.slab_count(), 0);
}

#[test]
fn corpus_arena_from_walked_batches_roundtrip() {
    let mut b1 = WalkedBatch::default();
    b1.slab.extend_from_slice(b"alpha.rsbeta.rs");
    b1.spans.push((0, 8));
    b1.spans.push((8, 7));

    let b_empty = WalkedBatch::default();

    let mut b2 = WalkedBatch::default();
    b2.slab.extend_from_slice(b"src/gamma.rs");
    b2.spans.push((0, 12));

    let (mut arena, spans) = CorpusArena::from_walked_batches(vec![b1, b_empty, b2]);
    assert_eq!(arena.slab_count(), 2);
    assert_eq!(spans.len(), 3);
    assert_eq!(arena.get_bytes(spans[0]), b"alpha.rs");
    assert_eq!(arena.get_bytes(spans[1]), b"beta.rs");
    assert_eq!(arena.get_bytes(spans[2]), b"src/gamma.rs");
    assert_eq!(spans[0].index, 0);
    assert_eq!(spans[1].index, 1);
    assert_eq!(spans[2].index, 2);

    let mut b3 = WalkedBatch::default();
    b3.slab.extend_from_slice(b"delta.rs");
    b3.spans.push((0, 8));
    let mut next_idx = 3u32;
    let more = arena.push_walked_batch(b3, &mut next_idx);
    assert_eq!(more.len(), 1);
    assert_eq!(next_idx, 4);
    assert_eq!(arena.get_bytes(more[0]), b"delta.rs");
}

#[cfg(any(
    target_os = "macos",
    all(
        target_os = "linux",
        any(
            target_arch = "x86_64",
            target_arch = "aarch64",
            target_arch = "riscv64"
        )
    )
))]
#[test]
fn read_only_mmap_regular_empty_and_dir() {
    static CTR: AtomicUsize = AtomicUsize::new(0);
    let id = CTR.fetch_add(1, Ordering::Relaxed);
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_nanos();
    let dir = std::env::temp_dir().join(format!(
        "fzp_mmap_test_{}_{}_{}",
        std::process::id(),
        nanos,
        id
    ));
    fs::create_dir_all(&dir).unwrap();

    let content = b"line1\nline2\nline3\n";
    let fpath = dir.join("data.txt");
    fs::write(&fpath, content).unwrap();
    let file = File::open(&fpath).unwrap();
    let mmap = ReadOnlyMmap::from_file(&file).expect("regular non-empty file should mmap");
    assert_eq!(&*mmap, content);
    assert_eq!(mmap.len(), content.len());

    let arena = CorpusArena::from_mmap(mmap);
    assert!(arena.is_mmap());
    assert_eq!(arena.slab_count(), 1);
    assert_eq!(arena.slab_bytes(0), content);
    assert_eq!(
        arena.get_bytes(ItemSpan {
            slab_id: 0,
            offset: 6,
            len: 5,
            index: 1,
        }),
        b"line2"
    );

    // Empty file returns None.
    let epath = dir.join("empty.txt");
    fs::write(&epath, b"").unwrap();
    let efile = File::open(&epath).unwrap();
    assert!(ReadOnlyMmap::from_file(&efile).is_none());

    // Directory returns None (not S_ISREG).
    let dfile = File::open(&dir).unwrap();
    assert!(ReadOnlyMmap::from_file(&dfile).is_none());

    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn buffered_stdout_sink_and_vec_sink() {
    let mut sink = BufferedStdoutSink::with_capacity(Vec::<u8>::new(), 10);
    sink.write_item(b"abc", b'\n').unwrap();
    sink.write_item(b"defgh", b'\n').unwrap();
    // Item larger than buffer capacity bypasses buffer cleanly after flushing.
    sink.write_item(b"0123456789abcdef", b'\n').unwrap();
    sink.write_raw(b"tail").unwrap();
    let out = sink.into_inner().unwrap();
    assert_eq!(out, b"abc\ndefgh\n0123456789abcdef\ntail");

    let default_sink = BufferedStdoutSink::new(Vec::<u8>::new());
    assert_eq!(default_sink.buffer_capacity(), 512 * 1024);

    let mut vs = VecSink::new();
    vs.write_item(b"one", b'\0').unwrap();
    vs.write_raw(b"two").unwrap();
    vs.flush().unwrap();
    assert_eq!(vs.as_bytes(), b"one\0two");
}

/// Writer recording the exact size of every underlying `write` call.
struct ChunkRecordingWriter {
    chunk_sizes: Vec<usize>,
    data: Vec<u8>,
}

impl Write for ChunkRecordingWriter {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        self.chunk_sizes.push(buf.len());
        self.data.extend_from_slice(buf);
        Ok(buf.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

#[test]
fn buffered_stdout_sink_caps_direct_write_raw_at_2_mib() {
    let payload_len = 5 * 1024 * 1024 + 123; // 5 MiB + 123 bytes
    let payload: Vec<u8> = (0..payload_len).map(|i| (i % 251) as u8).collect();

    let recorder = ChunkRecordingWriter {
        chunk_sizes: Vec::new(),
        data: Vec::new(),
    };
    let mut sink = BufferedStdoutSink::new(recorder);
    sink.write_raw(b"hdr\n").unwrap();
    sink.write_raw(&payload).unwrap();
    let recorder = sink.into_inner().unwrap();

    assert_eq!(
        recorder.chunk_sizes,
        vec![
            4,
            MAX_DIRECT_WRITE_BYTES,
            MAX_DIRECT_WRITE_BYTES,
            1024 * 1024 + 123
        ]
    );
    assert!(recorder
        .chunk_sizes
        .iter()
        .all(|&sz| sz <= MAX_DIRECT_WRITE_BYTES));
    assert_eq!(&recorder.data[..4], b"hdr\n");
    assert_eq!(&recorder.data[4..], payload.as_slice());
}

/// Reader that injects `EINTR` between fragmented reads.
struct EintrTrickleReader<'a> {
    data: &'a [u8],
    pos: usize,
    step: usize,
}

impl<'a> Read for EintrTrickleReader<'a> {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        self.step += 1;
        if self.step % 2 == 1 {
            return Err(io::Error::new(
                io::ErrorKind::Interrupted,
                "simulated EINTR",
            ));
        }
        if self.pos >= self.data.len() {
            return Ok(0);
        }
        let n = buf.len().min(7).min(self.data.len() - self.pos);
        buf[..n].copy_from_slice(&self.data[self.pos..self.pos + n]);
        self.pos += n;
        Ok(n)
    }
}

#[test]
fn stream_passthrough_empty_trailing_delim_nul_translation_and_eintr() {
    let mut sink = VecSink::new();
    let rc = stream_reader_passthrough(Cursor::new(b""), b'\n', b'\n', &mut sink).unwrap();
    assert_eq!(rc, 0);
    assert!(sink.as_bytes().is_empty());

    let mut sink = VecSink::new();
    let rc =
        stream_reader_passthrough(Cursor::new(b"alpha\nbeta\n"), b'\n', b'\n', &mut sink).unwrap();
    assert_eq!(rc, 1);
    assert_eq!(sink.as_bytes(), b"alpha\nbeta\n");

    let mut sink = VecSink::new();
    let r = EintrTrickleReader {
        data: b"alpha\nbeta\ngamma_no_nl",
        pos: 0,
        step: 0,
    };
    let rc = stream_reader_passthrough(r, b'\n', b'\n', &mut sink).unwrap();
    assert_eq!(rc, 1);
    assert_eq!(sink.as_bytes(), b"alpha\nbeta\ngamma_no_nl\n");

    // NUL-to-newline translation (--read0 without --print0), with and without trailing NUL.
    let mut sink = VecSink::new();
    let r = EintrTrickleReader {
        data: b"foo\0bar\0baz",
        pos: 0,
        step: 0,
    };
    let rc = stream_reader_passthrough(r, b'\0', b'\n', &mut sink).unwrap();
    assert_eq!(rc, 1);
    assert_eq!(sink.as_bytes(), b"foo\nbar\nbaz\n");

    let mut sink = VecSink::new();
    let rc =
        stream_reader_passthrough(Cursor::new(b"foo\0bar\0"), b'\0', b'\n', &mut sink).unwrap();
    assert_eq!(rc, 1);
    assert_eq!(sink.as_bytes(), b"foo\nbar\n");

    // NUL input ending with literal '\n' (not NUL) must still get a trailing '\n'.
    let mut sink = VecSink::new();
    let rc =
        stream_reader_passthrough(Cursor::new(b"line_with_nl\n"), b'\0', b'\n', &mut sink).unwrap();
    assert_eq!(rc, 1);
    assert_eq!(sink.as_bytes(), b"line_with_nl\n\n");

    // Multi-chunk (> 16 KiB) streaming with NUL translation.
    let mut big = Vec::with_capacity(40_000);
    for i in 0..2000u32 {
        big.extend_from_slice(format!("entry_{i:04}").as_bytes());
        big.push(b'\0');
    }
    big.extend_from_slice(b"tail_item");
    let mut expected: Vec<u8> = big
        .iter()
        .map(|&b| if b == b'\0' { b'\n' } else { b })
        .collect();
    expected.push(b'\n');

    let mut sink = VecSink::new();
    let rc = stream_reader_passthrough(Cursor::new(&big), b'\0', b'\n', &mut sink).unwrap();
    assert_eq!(rc, 1);
    assert_eq!(sink.as_bytes(), expected.as_slice());
}

#[cfg(any(
    target_os = "macos",
    all(
        target_os = "linux",
        any(
            target_arch = "x86_64",
            target_arch = "aarch64",
            target_arch = "riscv64"
        )
    )
))]
#[test]
fn read_only_mmap_maps_multipage_file_accurately() {
    static CTR: AtomicUsize = AtomicUsize::new(0);
    let id = CTR.fetch_add(1, Ordering::Relaxed);
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_nanos();
    let path = std::env::temp_dir().join(format!(
        "fzp_mmap_multipage_test_{}_{}_{}.bin",
        std::process::id(),
        nanos,
        id
    ));

    let mut content = vec![b'A'; 64 * 1024];
    content[0] = b'X';
    content[32 * 1024] = b'Y';
    content[64 * 1024 - 1] = b'Z';
    fs::write(&path, &content).unwrap();

    let file = File::open(&path).unwrap();
    let mmap = ReadOnlyMmap::from_file(&file).expect("should mmap multi-page regular file");
    assert!(!mmap.is_empty());
    assert_eq!(mmap.len(), content.len());
    assert_eq!(mmap[0], b'X');
    assert_eq!(mmap[32 * 1024], b'Y');
    assert_eq!(mmap[64 * 1024 - 1], b'Z');
    assert_eq!(&*mmap, content.as_slice());

    drop(mmap);
    drop(file);
    let _ = fs::remove_file(&path);
}

#[test]
fn growing_slab_splits_after_last_complete_record_and_preserves_carry() {
    let mut reader = Cursor::new(b"cdefghij\0k\0more");
    let mut slab = b"ab".to_vec();
    let mut carry = Vec::new();
    let mut buf = [0; 3];
    let eof = read_delimited_slab_bounded(&mut reader, 0, 8, 32, &mut buf, &mut slab, &mut carry)
        .unwrap();
    assert!(!eof);
    assert_eq!(slab, b"abcdefghij\0k\0");
    assert_eq!(carry, b"mor");
    assert_eq!(&reader.get_ref()[reader.position() as usize..], b"e");
}

#[test]
fn read_delimited_slab_rejects_oversized_single_record_and_accepts_exact_limit() {
    let mut read_buf = [0u8; 8];

    // Exact-limit record ending at EOF succeeds without truncation.
    let mut slab = Vec::new();
    let mut carry = Vec::new();
    let exact = vec![b'a'; 32];
    let hit_eof = read_delimited_slab_bounded(
        &mut Cursor::new(&exact),
        b'\n',
        16,
        32,
        &mut read_buf,
        &mut slab,
        &mut carry,
    )
    .unwrap();
    assert!(hit_eof);
    assert_eq!(slab, exact);
    assert!(carry.is_empty());

    // Exact-limit record followed immediately by delimiter succeeds and preserves subsequent lines.
    let mut exact_delim = vec![b'b'; 32];
    exact_delim.push(b'\n');
    exact_delim.extend_from_slice(b"next\n");
    let mut cursor = Cursor::new(&exact_delim);
    slab.clear();
    carry.clear();
    let hit_eof = read_delimited_slab_bounded(
        &mut cursor,
        b'\n',
        16,
        32,
        &mut read_buf,
        &mut slab,
        &mut carry,
    )
    .unwrap();
    assert!(!hit_eof);
    assert_eq!(slab.len(), 32);
    assert!(carry.is_empty());

    // Single record exceeding max_slab returns InvalidData instead of truncating u32 offsets.
    slab.clear();
    carry.clear();
    let too_long = vec![b'c'; 33];
    let err = read_delimited_slab_bounded(
        &mut Cursor::new(&too_long),
        b'\n',
        16,
        32,
        &mut read_buf,
        &mut slab,
        &mut carry,
    )
    .unwrap_err();
    assert_eq!(err.kind(), io::ErrorKind::InvalidData);
}

#[test]
fn push_walked_batch_saturates_item_index_at_u32_max() {
    let mut arena = CorpusArena::empty();
    let mut batch = WalkedBatch::default();
    batch.slab.extend_from_slice(b"ab");
    batch.spans.push((0, 1));
    batch.spans.push((1, 1));

    let mut next_index = u32::MAX;
    let spans = arena.push_walked_batch(batch, &mut next_index);
    assert_eq!(spans[0].index, u32::MAX);
    assert_eq!(spans[1].index, u32::MAX);
    assert_eq!(next_index, u32::MAX);
}

#[test]
fn buffered_stdout_sink_clears_buffer_on_flush_error_so_drop_does_not_retry() {
    struct CountingFailWriter {
        write_calls: Arc<AtomicUsize>,
    }
    impl Write for CountingFailWriter {
        fn write(&mut self, _buf: &[u8]) -> io::Result<usize> {
            self.write_calls.fetch_add(1, Ordering::SeqCst);
            Err(io::Error::new(io::ErrorKind::BrokenPipe, "broken pipe"))
        }
        fn flush(&mut self) -> io::Result<()> {
            Ok(())
        }
    }

    let calls = Arc::new(AtomicUsize::new(0));
    {
        let mut sink = BufferedStdoutSink::with_capacity(
            CountingFailWriter {
                write_calls: calls.clone(),
            },
            64,
        );
        sink.write_item(b"hello", b'\n').unwrap();
        let err = sink.flush().unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::BrokenPipe);
        assert_eq!(calls.load(Ordering::SeqCst), 1);
    }
    // Dropping after failed flush must not issue a second write attempt.
    assert_eq!(calls.load(Ordering::SeqCst), 1);
}

#[test]
fn stream_reader_flushes_trailing_partial_record_on_read_error() {
    struct PartialThenErrorReader {
        sent_first: bool,
    }
    impl Read for PartialThenErrorReader {
        fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
            if !self.sent_first {
                self.sent_first = true;
                let data = b"first_line\ntrailing_without_nl";
                buf[..data.len()].copy_from_slice(data);
                return Ok(data.len());
            }
            Err(io::Error::new(io::ErrorKind::BrokenPipe, "peer closed"))
        }
    }

    let (tx, rx) = mpsc::sync_channel::<WalkedBatch>(8);
    let cancel = AtomicBool::new(false);
    let mut reader = PartialThenErrorReader { sent_first: false };
    assert!(stream_reader_to_sender(&mut reader, b'\n', &cancel, &tx));
    drop(tx);

    let mut lines = Vec::new();
    for batch in rx {
        for i in 0..batch.len() {
            lines.push(String::from_utf8(batch.get(i).to_vec()).unwrap());
        }
    }
    assert_eq!(lines, vec!["first_line", "trailing_without_nl"]);
}
