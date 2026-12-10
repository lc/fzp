//! Cache budget boundary, refinement-lattice, and differential parity tests for
//! `QueryChunkCache` and `SearchCore`.

use std::collections::BTreeSet;
use std::sync::Arc;

use crate::domain::{
    FieldDelimiter, FieldTransform, ScoreScheme, SearchConfig, TiebreakCriterion, WalkedBatch,
};
use crate::ingest::{CorpusArena, CorpusSnapshot, ItemChunk};
use crate::matcher::{AutomatonPrefixPruner, FzfQueryCompiler, FzfV2Evaluator};
use crate::pipeline::filter::FilterPipeline;
use crate::pipeline::interactive::cache::{
    ActiveMatches, ChunkMatches, ChunkPayload, QueryChunkCache, CHUNK_ENTRY_OVERHEAD_BYTES,
};
use crate::pipeline::interactive::matches::SlimMatch;
use crate::pipeline::interactive::search::SearchCore;
use crate::pipeline::pool::CancelEpoch;
use crate::ports::QueryCompiler;
use crate::ranker::{BucketRanker, TopKRanker};
use crate::text::fields::parse_field_ranges;

fn make_slim_chunk(count: usize) -> Arc<ChunkMatches> {
    if count == 0 {
        return Arc::new(ChunkMatches::empty());
    }
    let items: Vec<SlimMatch> = (0..count)
        .map(|i| SlimMatch {
            score: 100 - (i as i32),
            sort_len: 10,
            local_idx: i as u16,
            has_positive_span: 1,
            _pad: 0,
        })
        .collect();
    Arc::new(ChunkMatches {
        payload: ChunkPayload::Slim(items.into()),
        max_score: 100,
        min_score: 100 - (count as i32 - 1),
        all_match_end_zero: false,
    })
}

#[test]
fn query_chunk_cache_budget_boundaries_and_pinned_plan_invariants() {
    let compiler = FzfQueryCompiler;
    let cfg = SearchConfig::default();
    let p_a = compiler.compile("a", &cfg);
    let p_b = compiler.compile("b", &cfg);

    // 1. max_bytes == 0: every insert returns false and used_bytes stays 0.
    let mut c0 = QueryChunkCache::new(0, 8);
    let pid0 = c0.get_or_create_plan(&p_a);
    assert!(!c0.insert_chunk(pid0, 0, make_slim_chunk(0)));
    assert_eq!(c0.used_bytes(), 0);

    // 2. max_bytes == overhead - 1: even an empty ChunkMatches (overhead > max_bytes) rejected.
    let mut c_under = QueryChunkCache::new(CHUNK_ENTRY_OVERHEAD_BYTES - 1, 8);
    let pid_u = c_under.get_or_create_plan(&p_a);
    assert!(!c_under.insert_chunk(pid_u, 0, make_slim_chunk(0)));
    assert_eq!(c_under.used_bytes(), 0);

    // 3. cost == max_bytes: exact boundary fits; an oversized entry afterwards must NOT evict it.
    let mut c_exact = QueryChunkCache::new(CHUNK_ENTRY_OVERHEAD_BYTES, 8);
    let pid_e = c_exact.get_or_create_plan(&p_a);
    assert!(c_exact.insert_chunk(pid_e, 0, make_slim_chunk(0)));
    assert_eq!(c_exact.used_bytes(), CHUNK_ENTRY_OVERHEAD_BYTES);
    // Inserting a chunk with 1 SlimMatch (cost > max_bytes) returns false WITHOUT evicting chunk 0!
    assert!(!c_exact.insert_chunk(pid_e, 1, make_slim_chunk(1)));
    assert!(c_exact.peek_chunk(pid_e, 0).is_some());
    assert_eq!(c_exact.used_bytes(), CHUNK_ENTRY_OVERHEAD_BYTES);

    // 4. pinned_plan is never recycled even when its own earlier chunks are evicted under tight cap.
    let cap = CHUNK_ENTRY_OVERHEAD_BYTES * 2;
    let mut c_pin = QueryChunkCache::new(cap, 8);
    let pid_a = c_pin.get_or_create_plan(&p_a);
    c_pin.pin_plan(pid_a);
    for cid in 0..5u32 {
        assert!(c_pin.insert_chunk(pid_a, cid, make_slim_chunk(0)));
        assert!(c_pin.used_bytes() <= cap);
    }
    assert_eq!(c_pin.live_plan_count(), 1);
    assert!(c_pin.peek_chunk(pid_a, 3).is_some());
    assert!(c_pin.peek_chunk(pid_a, 4).is_some());
    assert!(c_pin.peek_chunk(pid_a, 0).is_none());
    c_pin.unpin_plan();

    // 5. Plan slot eviction at max_plans == 2 preserves pinned plan.
    let mut c_slots = QueryChunkCache::new(1024 * 1024, 2);
    let pa = c_slots.get_or_create_plan(&p_a);
    let pb = c_slots.get_or_create_plan(&p_b);
    c_slots.insert_chunk(pa, 0, make_slim_chunk(1));
    c_slots.insert_chunk(pb, 0, make_slim_chunk(1));
    c_slots.pin_plan(pa);
    let p_c = compiler.compile("c", &cfg);
    let pc = c_slots.get_or_create_plan(&p_c);
    assert_eq!(c_slots.live_plan_count(), 2);
    assert_ne!(pc, pa);
    assert!(c_slots.peek_chunk(pa, 0).is_some());
    c_slots.unpin_plan();
}

fn filter_reference_lines(raw: &[u8], query: &str, cfg: &SearchConfig) -> Vec<Vec<u8>> {
    let pipe = FilterPipeline::new(
        Arc::new(FzfQueryCompiler),
        Arc::new(FzfV2Evaluator),
        Arc::new(BucketRanker),
        Arc::new(|plan| Arc::new(AutomatonPrefixPruner::new(plan))),
    );
    let arena = CorpusArena::from_bytes(raw.to_vec());
    let mut sink = crate::ingest::VecSink::new();
    pipe.filter_corpus(&arena, query, cfg, true, &mut sink)
        .unwrap();
    let out = sink.into_bytes();
    if out.is_empty() {
        return Vec::new();
    }
    out.split(|&b| b == cfg.output_delimiter)
        .filter(|s| !s.is_empty())
        .map(|s| s.to_vec())
        .collect()
}

fn eval_search_core_lines(
    core: &mut SearchCore,
    snapshot: &CorpusSnapshot,
    query: &str,
    cfg: &SearchConfig,
    desired_k: usize,
) -> (usize, Vec<Vec<u8>>) {
    let plan = FzfQueryCompiler.compile(query, cfg);
    let cancel = Arc::new(CancelEpoch::new());
    let epoch = cancel.current();
    let active = core
        .evaluate(snapshot, &plan, desired_k, &cancel, epoch)
        .expect("uncancelled");
    let total = active.len();
    let take = desired_k.min(total);
    let mut out = Vec::with_capacity(take);
    for rank in 0..take {
        let seq = active.seq_at(rank, cfg.tac).unwrap();
        let bytes = snapshot.get_by_seq(seq).unwrap();
        let formatted = if cfg.ansi {
            crate::text::ansi::strip_ansi_cow(bytes).into_owned()
        } else {
            bytes.to_vec()
        };
        out.push(formatted);
    }
    (total, out)
}

#[test]
fn search_core_matches_bucket_ranker_across_tiebreaks_transforms_and_refinements() {
    // Build a multi-chunk corpus with varied ASCII, UTF-8, paths, leading whitespace, and ANSI.
    let mut raw = Vec::new();
    for i in 0..900usize {
        let line = match i % 6 {
            0 => format!("src/module_{i}/handler_main.rs\n"),
            1 => format!("  \x1b[31mapp\x1b[0m:{i}:foo/bar_baz_{i}.txt\n"),
            2 => format!("docs/guide_{i}:alpha:beta_main\n"),
            3 => format!("tests/test_{i}:skip_me:other\n"),
            4 => format!("pkg/漢字_{i}:path/main_util.rs\n"),
            _ => format!("lib/bar_{i}:foo/item_{i}\n"),
        };
        raw.extend_from_slice(line.as_bytes());
    }

    // Build fresh multi-chunk snapshots (~120 lines/chunk) per session config so each
    // session's `OnceLock<ChunkProjection>` initializes independently for its `SearchConfig`.
    let all_lines: Vec<&[u8]> = raw
        .split(|&b| b == b'\n')
        .filter(|s| !s.is_empty())
        .collect();
    let build_snapshot = || {
        let mut chunks = Vec::new();
        for group in all_lines.chunks(120) {
            let mut batch = WalkedBatch::with_capacity(4096, group.len());
            for line in group {
                let off = batch.slab.len() as u32;
                batch.slab.extend_from_slice(line);
                batch.slab.push(b'\n');
                batch.spans.push((off, line.len() as u32));
            }
            chunks.extend(
                ItemChunk::from_walked_batch(batch)
                    .into_iter()
                    .map(Arc::new),
            );
        }
        CorpusSnapshot::from_sealed(1, chunks, true)
    };
    let snapshot = build_snapshot();

    let tiebreak_cases: &[Vec<TiebreakCriterion>] = &[
        vec![TiebreakCriterion::Length],
        vec![TiebreakCriterion::Pathname, TiebreakCriterion::Length],
        vec![TiebreakCriterion::Begin],
        vec![TiebreakCriterion::End],
        vec![TiebreakCriterion::Index],
    ];

    let queries = [
        "",
        "a",
        "a a",
        "a a ",
        "foo bar",
        "bar foo",
        "foo | bar",
        "bar | foo",
        "!test",
        "!te",
        "!t",
        "Main",
        "main | !test",
        "src main",
        "a", // Backspace revisit exact cache hit
    ];

    for tiebreaks in tiebreak_cases {
        for &tac in &[false, true] {
            for &sort in &[true, false] {
                let cfg = SearchConfig {
                    tiebreaks: tiebreaks.clone(),
                    tac,
                    sort,
                    scheme: ScoreScheme::Default,
                    ..Default::default()
                };
                let mut core = SearchCore::new(
                    Arc::new(FzfQueryCompiler),
                    Arc::new(FzfV2Evaluator),
                    Arc::new(TopKRanker),
                    cfg.clone(),
                    tiebreaks.clone(),
                    4,
                );

                for &q in &queries {
                    let expected = filter_reference_lines(&raw, q, &cfg);
                    // Top-50 (L1 heap path)
                    let (total_top, got_top) =
                        eval_search_core_lines(&mut core, &snapshot, q, &cfg, 50);
                    assert_eq!(
                        total_top,
                        expected.len(),
                        "count mismatch q='{q}' tac={tac} sort={sort} tb={tiebreaks:?}"
                    );
                    assert_eq!(
                        got_top,
                        expected[..50.min(expected.len())],
                        "top-50 mismatch q='{q}' tac={tac} sort={sort} tb={tiebreaks:?}"
                    );
                    // Full rank (>512 path)
                    let (total_full, got_full) =
                        eval_search_core_lines(&mut core, &snapshot, q, &cfg, usize::MAX);
                    assert_eq!(total_full, expected.len());
                    assert_eq!(
                        got_full, expected,
                        "full mismatch q='{q}' tac={tac} sort={sort} tb={tiebreaks:?}"
                    );
                }
            }
        }
    }

    // Verify `--ansi --with-nth --nth` (single and multi) parity.
    for (ansi, with_nth, nth) in [
        (true, "2..", ""),
        (true, "2..", "2"),
        (true, "", "1,3"),
        (false, "3..", "1"),
    ] {
        let cfg = SearchConfig {
            ansi,
            field_transform: FieldTransform {
                delimiter: FieldDelimiter::Byte(b':'),
                with_nth: if with_nth.is_empty() {
                    Vec::new()
                } else {
                    parse_field_ranges(with_nth).unwrap()
                },
                nth: if nth.is_empty() {
                    Vec::new()
                } else {
                    parse_field_ranges(nth).unwrap()
                },
            },
            tiebreaks: vec![TiebreakCriterion::Pathname, TiebreakCriterion::Length],
            ..Default::default()
        };
        let mut core = SearchCore::new(
            Arc::new(FzfQueryCompiler),
            Arc::new(FzfV2Evaluator),
            Arc::new(TopKRanker),
            cfg.clone(),
            cfg.tiebreaks.clone(),
            4,
        );
        let snap_tx = build_snapshot();
        for q in ["main", "bar", "!skip", "foo | util", "main"] {
            let expected = filter_reference_lines(&raw, q, &cfg);
            let (total, got) = eval_search_core_lines(&mut core, &snap_tx, q, &cfg, usize::MAX);
            assert_eq!(
                total,
                expected.len(),
                "transform count mismatch ({ansi},{with_nth},{nth}) q='{q}'"
            );
            assert_eq!(
                got, expected,
                "transform order mismatch ({ansi},{with_nth},{nth}) q='{q}'"
            );
        }
    }
}

#[test]
fn search_core_streaming_mixed_or_unsealed_tail_eviction_and_deselect_probe() {
    let cfg = SearchConfig {
        tiebreaks: vec![TiebreakCriterion::Length],
        ..Default::default()
    };

    // Tiny budget forces evictions while evaluating across 6 sealed chunks + unsealed tail.
    let mut core = SearchCore::with_cache_budget(
        Arc::new(FzfQueryCompiler),
        Arc::new(FzfV2Evaluator),
        Arc::new(TopKRanker),
        cfg.clone(),
        cfg.tiebreaks.clone(),
        2,
        CHUNK_ENTRY_OVERHEAD_BYTES * 3 + 256,
        4,
    );

    let mut snap = CorpusSnapshot::empty(1, false);
    let make_chunk = |lines: &[&str]| {
        let mut b = WalkedBatch::with_capacity(256, lines.len());
        for s in lines {
            let off = b.slab.len() as u32;
            b.slab.extend_from_slice(s.as_bytes());
            b.slab.push(b'\n');
            b.spans.push((off, s.len() as u32));
        }
        Arc::new(ItemChunk::from_walked_batch(b).pop().unwrap())
    };

    // Mixed OR (`pos | !neg`) starts with score==0 items only, then receives score>0 items.
    snap.push_sealed_chunk(make_chunk(&["alpha_plain", "beta_neg_skip", "gamma_plain"]));
    let q = "pos | !neg";
    let (t1, l1) = eval_search_core_lines(&mut core, &snap, q, &cfg, 50);
    assert_eq!(t1, 2);
    assert_eq!(l1, vec![b"alpha_plain".to_vec(), b"gamma_plain".to_vec()]);

    // Attach unsealed tail containing a positive-scoring match (`pos_hit`); must appear once.
    snap.set_tail(Some(make_chunk(&["pos_hit"])));
    let (t2, l2) = eval_search_core_lines(&mut core, &snap, q, &cfg, 50);
    assert_eq!(t2, 3);
    assert_eq!(l2[0], b"pos_hit");

    // Grow tail and then seal it permanently; CachedTopK must NEVER duplicate `pos_hit`.
    snap.set_tail(Some(make_chunk(&["pos_hit", "another_pos_match"])));
    let (t3, _) = eval_search_core_lines(&mut core, &snap, q, &cfg, 50);
    assert_eq!(t3, 4);

    snap.set_tail(None);
    snap.push_sealed_chunk(make_chunk(&["pos_hit", "another_pos_match"]));
    snap.stream_done = true;

    let (t4, l4) = eval_search_core_lines(&mut core, &snap, q, &cfg, usize::MAX);
    assert_eq!(t4, 4);
    assert_eq!(l4[0], b"pos_hit");
    assert_eq!(l4[1], b"another_pos_match");
    assert_eq!(l4[2], b"alpha_plain");
    assert_eq!(l4[3], b"gamma_plain");

    // Evicted chunk transparency: push extra chunks and verify full re-scan + DeselectAll probe.
    for i in 0..5 {
        snap.push_sealed_chunk(make_chunk(&[
            &format!("extra_{i}_plain"),
            &format!("extra_{i}_neg"),
        ]));
    }
    let plan = FzfQueryCompiler.compile(q, &cfg);
    let cancel = Arc::new(CancelEpoch::new());
    let full = core
        .evaluate(&snap, &plan, usize::MAX, &cancel, cancel.current())
        .unwrap();
    assert!(matches!(full, ActiveMatches::Ranked { total: 9, .. }));

    // Direct DeselectAll probe works even when chunks were evicted from cache.
    let selected: BTreeSet<u32> = (0..snap.total_items).collect();
    let matched = core.filter_matching_seqs(&snap, &plan, &selected);
    assert_eq!(matched.len(), 9);
    assert!(!matched.contains(&1)); // "beta_neg_skip" excluded
}
