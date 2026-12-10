use std::io::{self, Cursor, Read};
use std::sync::atomic::AtomicBool;
use std::sync::{mpsc, Arc};

use crate::domain::{
    FieldDelimiter, FieldTransform, ScoreScheme, SearchConfig, TiebreakCriterion, WalkedBatch,
};
use crate::ingest::chunk::{ItemChunk, CHUNK_MAX_BYTES, CHUNK_MAX_LINES};
use crate::ingest::corpus::CorpusArena;
use crate::ingest::projection::{ChunkProjection, NthIndex};
use crate::ingest::stream::stream_reader_to_sender;
use crate::matcher::{FzfQueryCompiler, FzfV2Evaluator};
use crate::ports::{CorpusStore, MatcherScratch, PlanEvaluator, QueryCompiler};
use crate::text::ansi::strip_ansi_into;
use crate::text::ansi_fields::apply_with_nth_ansi_into;
use crate::text::fields::{
    apply_with_nth_into, eval_plan_on_nth, eval_plan_on_precomputed_ranges, parse_field_ranges,
    rune_offset,
};

/// Reader returning fixed small chunks so every boundary exercises `carry` + bulk copy.
struct ChunkedReader<'a> {
    data: &'a [u8],
    pos: usize,
    step: usize,
}

impl Read for ChunkedReader<'_> {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        if self.pos >= self.data.len() {
            return Ok(0);
        }
        let n = (self.data.len() - self.pos).min(self.step).min(buf.len());
        buf[..n].copy_from_slice(&self.data[self.pos..self.pos + n]);
        self.pos += n;
        Ok(n)
    }
}

#[test]
fn stream_reader_enforces_uniform_sep_pad_across_carry_and_bulk_copy() {
    let mut raw = Vec::new();
    let expected: Vec<String> = (0..500).map(|i| format!("record-{i:04}-payload")).collect();
    for line in &expected {
        raw.extend_from_slice(line.as_bytes());
        raw.push(b'\n');
    }
    raw.extend_from_slice(b"trailing_no_delim");

    // Odd 13-byte read steps force carry completion + bulk copy in the same batch repeatedly.
    let mut reader = ChunkedReader {
        data: &raw,
        pos: 0,
        step: 13,
    };
    let (tx, rx) = mpsc::sync_channel::<WalkedBatch>(128);
    let cancel = AtomicBool::new(false);
    assert!(stream_reader_to_sender(&mut reader, b'\n', &cancel, &tx));
    drop(tx);

    let mut got = Vec::new();
    for batch in rx {
        assert!(batch.len() <= CHUNK_MAX_LINES);
        // Every multi-record batch from stream.rs must have uniform sep_pad == 1 (zero-copy ingest).
        let chunks = ItemChunk::from_walked_batch(batch);
        assert_eq!(chunks.len(), 1);
        if chunks[0].len() > 1 {
            assert_eq!(chunks[0].sep_pad(), 1);
        }
        for i in 0..chunks[0].len() {
            got.push(String::from_utf8(chunks[0].get(i).to_vec()).unwrap());
        }
    }

    let mut all_expected = expected;
    all_expected.push("trailing_no_delim".to_string());
    assert_eq!(got, all_expected);
}

#[test]
fn stream_reader_256kib_of_newlines_caps_every_batch_at_chunk_max_lines() {
    let data = vec![b'\n'; 256 * 1024];
    let (tx, rx) = mpsc::sync_channel::<WalkedBatch>(128);
    let cancel = AtomicBool::new(false);
    let mut cur = Cursor::new(data);
    assert!(stream_reader_to_sender(&mut cur, b'\n', &cancel, &tx));
    drop(tx);

    let mut total = 0usize;
    for batch in rx {
        assert!(!batch.is_empty());
        assert!(batch.len() <= CHUNK_MAX_LINES);
        let chunks = ItemChunk::from_walked_batch(batch);
        assert_eq!(chunks.len(), 1);
        assert_eq!(chunks[0].sep_pad(), 1);
        assert!(chunks[0].all_ascii());
        for i in 0..chunks[0].len() {
            assert!(chunks[0].get(i).is_empty());
        }
        total += chunks[0].len();
    }
    assert_eq!(total, 256 * 1024);
}

#[test]
fn stream_reader_handles_giant_single_line_over_256kib_without_truncation() {
    let giant = vec![b'x'; CHUNK_MAX_BYTES + 12_345];
    let mut raw = Vec::new();
    raw.extend_from_slice(b"before\n");
    raw.extend_from_slice(&giant);
    raw.push(b'\n');
    raw.extend_from_slice(b"after\n");

    let (tx, rx) = mpsc::sync_channel::<WalkedBatch>(16);
    let cancel = AtomicBool::new(false);
    let mut reader = ChunkedReader {
        data: &raw,
        pos: 0,
        step: 65_536,
    };
    assert!(stream_reader_to_sender(&mut reader, b'\n', &cancel, &tx));
    drop(tx);

    let mut lines = Vec::new();
    for batch in rx {
        let chunks = ItemChunk::from_walked_batch(batch);
        for c in chunks {
            for i in 0..c.len() {
                lines.push(c.get(i).to_vec());
            }
        }
    }
    assert_eq!(lines.len(), 3);
    assert_eq!(lines[0], b"before");
    assert_eq!(lines[1], giant);
    assert_eq!(lines[2], b"after");
}

#[test]
fn from_walked_batch_defensively_splits_oversized_and_compacts_non_uniform_batches() {
    // 1. Oversized batch (> CHUNK_MAX_LINES) must split cleanly into chunks <= CHUNK_MAX_LINES.
    let mut huge = WalkedBatch::with_capacity(6000 * 4, 6000);
    for i in 0..6000u32 {
        let off = huge.slab.len() as u32;
        let s = format!("{i:04}");
        huge.slab.extend_from_slice(s.as_bytes());
        huge.spans.push((off, 4));
    }
    let chunks = ItemChunk::from_walked_batch(huge);
    assert_eq!(chunks.len(), 2);
    assert_eq!(chunks[0].len(), CHUNK_MAX_LINES);
    assert_eq!(chunks[1].len(), 6000 - CHUNK_MAX_LINES);
    assert_eq!(chunks[0].get(0), b"0000");
    assert_eq!(chunks[1].get(chunks[1].len() - 1), b"5999");

    // 2. Non-uniform gaps in synthetic batch must compact safely with sep_pad = 0.
    let synthetic = WalkedBatch {
        slab: b"aaaXXXbb\ncc".to_vec(),
        spans: vec![(0, 3), (6, 2), (9, 2)],
    };
    let compacted = ItemChunk::from_walked_batch(synthetic);
    assert_eq!(compacted.len(), 1);
    assert_eq!(compacted[0].sep_pad(), 0);
    assert_eq!(compacted[0].get(0), b"aaa");
    assert_eq!(compacted[0].get(1), b"bb");
    assert_eq!(compacted[0].get(2), b"cc");
}

#[test]
fn corpus_snapshot_header_lines_strip_and_sealed_plus_tail_lookup() {
    let arena = CorpusArena::from_bytes(b"H1\nH2\na\nb\nc\n".to_vec());
    let (mut snap, headers) = arena.into_snapshot(b'\n', 2, 7);
    assert_eq!(headers, vec![b"H1".to_vec(), b"H2".to_vec()]);
    assert_eq!(snap.corpus_epoch, 7);
    assert_eq!(snap.total_items(), 3);
    assert_eq!(snap.get_by_seq(0), Some(b"a".as_slice()));
    assert_eq!(snap.get_by_seq(2), Some(b"c".as_slice()));
    assert_eq!(snap.get_by_seq(3), None);

    // Add unsealed live tail and verify CorpusStore + locate_seq + replace tail.
    let tail_batch = WalkedBatch {
        slab: b"d\ne\n".to_vec(),
        spans: vec![(0, 1), (2, 1)],
    };
    let tail_chunk = Arc::new(ItemChunk::from_walked_batch(tail_batch).pop().unwrap());
    snap.set_tail(Some(tail_chunk));
    assert_eq!(snap.total_items(), 5);
    assert_eq!(snap.get_by_seq(3), Some(b"d".as_slice()));
    assert_eq!(snap.get_by_seq(4), Some(b"e".as_slice()));
    let sp4 = snap.span_for_seq(4).unwrap();
    assert_eq!(snap.get_bytes(sp4), b"e");

    // Strip leading records zero-copy.
    let stripped = ItemChunk::from_walked_batch(WalkedBatch {
        slab: "hdr\nα\nbeta\n".as_bytes().to_vec(),
        spans: vec![(0, 3), (4, 2), (7, 4)],
    })
    .pop()
    .unwrap()
    .strip_leading_records(1)
    .unwrap();
    assert_eq!(stripped.len(), 2);
    assert!(!stripped.all_ascii());
    assert!(!stripped.is_ascii(0));
    assert!(stripped.is_ascii(1));
    assert_eq!(stripped.get(0), "α".as_bytes());
    assert_eq!(stripped.get(1), b"beta");
}

#[test]
fn chunk_projection_matches_scalar_transforms_across_all_seven_combinations() {
    let lines: &[&[u8]] = &[
        b"\x1b[1;31msrc\x1b[0m:10:  fn main()",
        b"\x1b]8;;https://example.com\x07docs\x1b]8;;\x07:20:guide/readme.md",
        b"plain:30:alpha",
        b"onlyone",
        "漢:40:日本語/main.rs".as_bytes(),
        b"\xc3\x1b[32m\xa9:50:badutf8/tail\x1b[0m",
        b"",
    ];
    let mut batch = WalkedBatch::with_capacity(512, lines.len());
    for line in lines {
        let off = batch.slab.len() as u32;
        batch.slab.extend_from_slice(line);
        batch.slab.push(b'\n');
        batch.spans.push((off, line.len() as u32));
    }
    let base_chunk = ItemChunk::from_walked_batch(batch).pop().unwrap();

    let compiler = FzfQueryCompiler;
    let evaluator = FzfV2Evaluator;
    let tiebreaks = [
        TiebreakCriterion::Pathname,
        TiebreakCriterion::Begin,
        TiebreakCriterion::End,
        TiebreakCriterion::Length,
    ];
    let combos: [(bool, &str, &str); 7] = [
        (true, "", ""),
        (false, "2..", ""),
        (false, "", "3"),
        (true, "2..", ""),
        (true, "", "1,3"),
        (false, "2..", "2"),
        (true, "2..", "2"),
    ];

    for (ansi, with_nth_spec, nth_spec) in combos {
        let cfg = SearchConfig {
            ansi,
            field_transform: FieldTransform {
                delimiter: FieldDelimiter::Byte(b':'),
                with_nth: if with_nth_spec.is_empty() {
                    Vec::new()
                } else {
                    parse_field_ranges(with_nth_spec).unwrap()
                },
                nth: if nth_spec.is_empty() {
                    Vec::new()
                } else {
                    parse_field_ranges(nth_spec).unwrap()
                },
            },
            ..Default::default()
        };
        let proj: ChunkProjection = base_chunk.build_projection(&cfg, &tiebreaks).unwrap();

        let mut ansi_buf = Vec::new();
        let mut raw_buf = Vec::new();
        let mut disp_buf = Vec::new();
        let mut tok_buf = Vec::new();
        let mut rng_buf = Vec::new();
        let mut scratch = MatcherScratch::default();

        for query in ["main", "alpha", "!plain", "guide | tail"] {
            let plan = compiler.compile(query, &cfg);
            for i in 0..base_chunk.len() {
                let raw = base_chunk.get(i);

                // Scalar reference via apply_with_nth_ansi_into / strip_ansi_into / apply_with_nth_into.
                let ref_view: &[u8] = if ansi && !cfg.field_transform.with_nth.is_empty() {
                    apply_with_nth_ansi_into(
                        raw,
                        &cfg.field_transform.delimiter,
                        &cfg.field_transform.with_nth,
                        &mut raw_buf,
                        &mut disp_buf,
                    );
                    &disp_buf
                } else {
                    let clean = if ansi {
                        strip_ansi_into(raw, &mut ansi_buf)
                    } else {
                        raw
                    };
                    if !cfg.field_transform.with_nth.is_empty() {
                        apply_with_nth_into(
                            clean,
                            &cfg.field_transform,
                            &mut tok_buf,
                            &mut disp_buf,
                        )
                    } else {
                        clean
                    }
                };
                assert_eq!(proj.view_line(&base_chunk, i), ref_view);

                let ref_tm = eval_plan_on_nth(
                    &plan,
                    ref_view,
                    &cfg.field_transform,
                    ScoreScheme::Default,
                    &evaluator,
                    &mut scratch,
                    &mut tok_buf,
                    &mut rng_buf,
                );

                // Projected evaluation matching the batch hot path (including NthIndex::Single shift).
                let view_line = proj.view_line(&base_chunk, i);
                let view_ascii = proj.view_is_ascii(&base_chunk, i);
                let got_tm = match &proj.nth {
                    None => {
                        evaluator.eval_plan(&plan, view_line, ScoreScheme::Default, &mut scratch)
                    }
                    Some(NthIndex::Single { ranges }) => {
                        let (lo, hi) = ranges[i];
                        let slice = &view_line[lo as usize..hi as usize];
                        evaluator
                            .eval_plan(&plan, slice, ScoreScheme::Default, &mut scratch)
                            .map(|mut tm| {
                                if lo != 0 && tm.begin < tm.end {
                                    let r_off = if view_ascii {
                                        lo
                                    } else {
                                        rune_offset(view_line, lo as usize) as u32
                                    };
                                    tm.begin = tm.begin.saturating_add(r_off);
                                    tm.end = tm.end.saturating_add(r_off);
                                    tm.min_end = tm.min_end.saturating_add(r_off);
                                }
                                tm
                            })
                    }
                    Some(nth @ NthIndex::Multi { .. }) => eval_plan_on_precomputed_ranges(
                        &plan,
                        view_line,
                        nth.multi_ranges(i),
                        ScoreScheme::Default,
                        &evaluator,
                        &mut scratch,
                        &mut rng_buf,
                    ),
                };

                assert_eq!(
                    got_tm, ref_tm,
                    "mismatch for combo=({ansi}, '{with_nth_spec}', '{nth_spec}') query='{query}' line={i}"
                );
            }
        }
    }
}
