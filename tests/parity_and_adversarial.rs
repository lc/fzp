use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{mpsc, Arc, Mutex};

use fzp::cli::parse_args;
use fzp::domain::{
    CaseMode, DirEntryKind, QueryPlan, RefinementRelation, ScoreScheme, ScoredItem, SearchConfig,
    TiebreakCriterion, WalkerConfig,
};
use fzp::ingest::{CorpusArena, VecSink};
use fzp::matcher::simd::{find_byte_or_non_ascii, trimmed_char_len};
use fzp::matcher::{AutomatonPrefixPruner, FzfQueryCompiler, FzfV2Evaluator};
use fzp::pipeline::{
    FilterPipeline, InteractiveConfig, InteractiveController, InteractiveOutcome, LayoutMode,
    PrunerFactory,
};
use fzp::ports::{
    DirBatchStatus, DirHandle, KeyCode, OsDirReader, PrefixPruner, QueryCompiler, ResultRanker,
    StatInfo, TermEvent,
};
use fzp::ranker::{compare_scored_items, BucketRanker, TopKRanker};
use fzp::tui::MockTerminalBackend;
use fzp::walker::{default_os_dir_reader, WalkedBatch};

fn make_pipeline() -> FilterPipeline {
    let pruner_factory: PrunerFactory =
        Arc::new(|plan: &QueryPlan| Arc::new(AutomatonPrefixPruner::new(plan)) as Arc<dyn PrefixPruner>);
    FilterPipeline::new(
        Arc::new(FzfQueryCompiler),
        Arc::new(FzfV2Evaluator),
        Arc::new(BucketRanker),
        pruner_factory,
    )
}

#[test]
fn simd_find_byte_or_non_ascii_matches_reference_all_lengths_and_lanes() {
    fn reference(hay: &[u8], needle: u8, cs: bool, check_non_ascii: bool) -> Option<usize> {
        let ci_letter = !cs && needle.is_ascii_alphabetic();
        let target = if ci_letter {
            needle.to_ascii_lowercase()
        } else {
            needle
        };
        for (i, &b) in hay.iter().enumerate() {
            if check_non_ascii && b >= 0x80 {
                return Some(i);
            }
            let eq = if ci_letter {
                (b | 0x20) == target
            } else {
                b == target
            };
            if eq {
                return Some(i);
            }
        }
        None
    }

    for len in 0..=80usize {
        let mut buf = vec![b'a'; len];
        for pos in 0..=len {
            if pos < len {
                buf[pos] = b'Z';
            }
            for &needle in &[b'z', b'Z', b'.', b'0', b'q'] {
                for &cs in &[false, true] {
                    for &check_na in &[false, true] {
                        assert_eq!(
                            find_byte_or_non_ascii(&buf, needle, cs, check_na),
                            reference(&buf, needle, cs, check_na),
                            "mismatch len={len} pos={pos} needle={needle} cs={cs} check_na={check_na}"
                        );
                    }
                }
            }
            if pos < len {
                // Test non-ASCII byte at exact lane `pos`
                for &non_ascii in &[0x80u8, 0xC3, 0xF0, 0xFF] {
                    buf[pos] = non_ascii;
                    assert_eq!(
                        find_byte_or_non_ascii(&buf, b'z', false, true),
                        Some(pos),
                        "failed to detect non-ascii 0x{non_ascii:02x} at pos={pos} len={len}"
                    );
                    assert_eq!(
                        find_byte_or_non_ascii(&buf, b'z', false, false),
                        None,
                        "false positive on non-ascii 0x{non_ascii:02x} when check_non_ascii=false"
                    );
                }
                buf[pos] = b'a';
            }
        }
    }
}

#[test]
fn trimmed_char_len_handles_ascii_whitespace_and_multibyte_utf8() {
    assert_eq!(trimmed_char_len(b""), 0);
    assert_eq!(trimmed_char_len(b"   \t  "), 0);
    assert_eq!(trimmed_char_len(b"  abc  "), 3);
    assert_eq!(trimmed_char_len(b"src/main.rs"), 11);
    // 4-byte UTF-8 math italic pi (`\xf0\x9d\x9c\x8b`) + "thon" = 5 chars (8 bytes)
    let pi_thon = "/a/\u{1D70B}thon".as_bytes();
    assert_eq!(pi_thon.len(), 11);
    assert_eq!(trimmed_char_len(pi_thon), 8);
    assert_eq!(trimmed_char_len("  café  ".as_bytes()), 4);
}

#[test]
fn rare_jump_and_unicode_diacritics_zero_false_negatives() {
    let pipe = make_pipeline();
    let lines = [
        "alpha/beta/café.txt",
        "alpha/beta/Çargo.toml",
        "alpha/beta/Cargo.toml",
        "alpha/beta/zebra_123.rs",
        "alpha/beta/no_match_here.md",
        "   spaced_Z_item   ",
    ];
    let data = lines.join("\n").into_bytes();
    let arena = CorpusArena::from_bytes(data);

    // Case-sensitive 'C' with Latin normalization must still match `Çargo.toml` via the non-ASCII path.
    for (query, literal, expected_contains) in [
        ("Cargo", false, vec!["Cargo.toml", "Çargo.toml"]),
        ("Cargo", true, vec!["Cargo.toml"]),
        ("cafe", false, vec!["café.txt"]),
        ("Z", false, vec!["spaced_Z_item"]),
        ("z123", false, vec!["zebra_123.rs"]),
    ] {
        let cfg = SearchConfig {
            literal,
            matcher_threads: Some(2),
            ..Default::default()
        };
        let mut sink = VecSink::new();
        pipe.filter_corpus(&arena, query, &cfg, false, &mut sink)
            .unwrap();
        let out = String::from_utf8(sink.into_bytes()).unwrap();
        for exp in expected_contains {
            assert!(
                out.contains(exp),
                "query={query:?} literal={literal} missing {exp:?} in output:\n{out}"
            );
        }
    }
}

#[test]
fn bucket_ranker_adversarial_unsorted_pure_negation_and_long_lines() {
    // 1. Unsorted item_index input with Length tiebreak (cannot assume input is index-sorted).
    let mut items = Vec::with_capacity(6000);
    for i in 0..6000u32 {
        items.push(ScoredItem {
            score: 50 + (i % 5) as i32,
            match_begin: 0,
            match_end: 2,
            item_len: 10 + (i % 7),
            sort_len: 10 + (i % 7),
            pathname_len: 5,
            item_index: 5999 - i, // reverse index order
            slab_id: 0,
            offset: i,
        });
    }
    let mut expected = items.clone();
    expected.sort_by(|a, b| compare_scored_items(a, b, &[TiebreakCriterion::Length]));
    BucketRanker.rank_all(&mut items, &[TiebreakCriterion::Length], true);
    assert_eq!(items, expected);

    // 2. Pure-negation (`score == 0 && match_end == 0`) with Length tiebreak must preserve item_index order.
    let mut neg_items = Vec::with_capacity(5000);
    for i in 0..5000u32 {
        neg_items.push(ScoredItem {
            score: 0,
            match_begin: 0,
            match_end: 0,
            item_len: 500 - (i % 300),
            sort_len: 500 - (i % 300),
            pathname_len: 10,
            item_index: i,
            slab_id: 0,
            offset: i,
        });
    }
    let expected_neg = neg_items.clone();
    BucketRanker.rank_all(&mut neg_items, &[TiebreakCriterion::Length], true);
    assert_eq!(neg_items, expected_neg);

    // 3. Long lines (`sort_len >= 2048`) trigger comparison fallback cleanly
    let mut long_items = Vec::with_capacity(5000);
    for i in 0..5000u32 {
        let sl = if i % 10 == 0 { 5000 - (i % 500) } else { 20 + (i % 40) };
        long_items.push(ScoredItem {
            score: 40 + (i % 3) as i32,
            match_begin: 0,
            match_end: 1,
            item_len: sl,
            sort_len: sl,
            pathname_len: 10,
            item_index: i,
            slab_id: 0,
            offset: i,
        });
    }
    let mut expected_long = long_items.clone();
    expected_long.sort_by(|a, b| compare_scored_items(a, b, &[TiebreakCriterion::Length]));
    BucketRanker.rank_all(&mut long_items, &[TiebreakCriterion::Length], true);
    assert_eq!(long_items, expected_long);
}

#[test]
fn interactive_controller_monotone_refinement_and_non_monotone_widening() {
    let items_text = [
        "src/main.rs",
        "src/matcher/simd.rs",
        "src/matcher/smith_waterman.rs",
        "src/tests/unit.rs",
        "docs/readme.md",
        "benches/compare.py",
    ]
    .join("\n")
    .into_bytes();

    // Scenario A: Narrowing 's' -> 'sr' -> 'src' -> 'srcm' hits the incremental refinement cache.
    let events = vec![
        TermEvent::Key(KeyCode::Char('s')),
        TermEvent::Key(KeyCode::Char('r')),
        TermEvent::Key(KeyCode::Char('c')),
        TermEvent::Key(KeyCode::Char('m')),
        TermEvent::Key(KeyCode::Enter),
    ];
    let mut mock_tty = MockTerminalBackend::new(80, 24, events);
    let mut ctrl = InteractiveController::new(
        Arc::new(FzfQueryCompiler),
        Arc::new(FzfV2Evaluator),
        Arc::new(TopKRanker),
    );
    let outcome = ctrl
        .run_static(
            &mut mock_tty,
            CorpusArena::from_bytes(items_text.clone()),
            &SearchConfig::default(),
            &InteractiveConfig::default(),
        )
        .unwrap();
    assert!(
        ctrl.refinement_cache_hits >= 3,
        "expected >= 3 refinement cache hits on s->sr->src->srcm, got {}",
        ctrl.refinement_cache_hits
    );
    assert_eq!(
        outcome,
        InteractiveOutcome::Selected(vec![b"src/main.rs".to_vec()])
    );
    assert!(!mock_tty.raw_mode_active, "must restore terminal raw mode");
    assert!(!mock_tty.frames.is_empty());

    // Scenario B: Extending a negated term (`!t` -> `!te`) widens the match set.
    // `src/matcher/simd.rs` contains 't' (excluded by `!t`) but not 'te' (included by `!te`).
    let events_neg = vec![
        TermEvent::Key(KeyCode::Char('!')),
        TermEvent::Key(KeyCode::Char('t')),
        TermEvent::Key(KeyCode::Char('e')),
        TermEvent::Key(KeyCode::Char(' ')),
        TermEvent::Key(KeyCode::Char('s')),
        TermEvent::Key(KeyCode::Char('i')),
        TermEvent::Key(KeyCode::Char('m')),
        TermEvent::Key(KeyCode::Char('d')),
        TermEvent::Key(KeyCode::Enter),
    ];
    let mut mock_tty2 = MockTerminalBackend::new(80, 24, events_neg);
    let mut ctrl2 = InteractiveController::new(
        Arc::new(FzfQueryCompiler),
        Arc::new(FzfV2Evaluator),
        Arc::new(TopKRanker),
    );
    let outcome2 = ctrl2
        .run_static(
            &mut mock_tty2,
            CorpusArena::from_bytes(items_text.clone()),
            &SearchConfig::default(),
            &InteractiveConfig::default(),
        )
        .unwrap();
    assert_eq!(
        outcome2,
        InteractiveOutcome::Selected(vec![b"src/matcher/simd.rs".to_vec()]),
        "extending `!t` -> `!te` MUST rescan full corpus and recover `src/matcher/simd.rs`"
    );

    // Scenario C: Disjunction widening (`main` -> `main | readme`) cannot reuse the previous match set.
    let compiler = FzfQueryCompiler;
    let p1 = compiler.compile("main", &SearchConfig::default());
    let p2 = compiler.compile("main | readme", &SearchConfig::default());
    assert_eq!(
        compiler.refinement_relation(&p1, &p2),
        RefinementRelation::General
    );

    // Scenario D: Multi-select with Tab in reverse layout
    let events_multi = vec![
        TermEvent::Key(KeyCode::Tab), // selects item 0, moves to 1
        TermEvent::Key(KeyCode::Tab), // selects item 1, moves to 2
        TermEvent::Key(KeyCode::Enter),
    ];
    let mut mock_tty3 = MockTerminalBackend::new(80, 24, events_multi);
    let mut ctrl3 = InteractiveController::new(
        Arc::new(FzfQueryCompiler),
        Arc::new(FzfV2Evaluator),
        Arc::new(TopKRanker),
    );
    let ui_multi = InteractiveConfig {
        multi: true,
        layout: LayoutMode::Reverse,
        ..Default::default()
    };
    let outcome3 = ctrl3
        .run_static(
            &mut mock_tty3,
            CorpusArena::from_bytes(items_text),
            &SearchConfig::default(),
            &ui_multi,
        )
        .unwrap();
    assert_eq!(
        outcome3,
        InteractiveOutcome::Selected(vec![
            b"src/main.rs".to_vec(),
            b"src/matcher/simd.rs".to_vec(),
        ])
    );
}

#[test]
fn interactive_controller_streaming_and_abort() {
    let (tx, rx) = mpsc::channel();
    let cancel = Arc::new(AtomicBool::new(false));
    let mut batch = WalkedBatch::with_capacity(64, 2);
    batch.slab.extend_from_slice(b"alpha/one.rs");
    batch.spans.push((0, 12));
    let off2 = batch.slab.len() as u32;
    batch.slab.extend_from_slice(b"beta/two.rs");
    batch.spans.push((off2, 11));
    tx.send(batch).unwrap();
    drop(tx);

    let events = vec![
        TermEvent::Key(KeyCode::Char('t')),
        TermEvent::Key(KeyCode::Char('w')),
        TermEvent::Key(KeyCode::Char('o')),
        TermEvent::Key(KeyCode::Enter),
    ];
    let mut mock = MockTerminalBackend::new(80, 20, events);
    let mut ctrl = InteractiveController::new(
        Arc::new(FzfQueryCompiler),
        Arc::new(FzfV2Evaluator),
        Arc::new(TopKRanker),
    );
    let out = ctrl
        .run_streaming(
            &mut mock,
            rx,
            cancel,
            &SearchConfig::default(),
            &InteractiveConfig::default(),
        )
        .unwrap();
    assert_eq!(out, InteractiveOutcome::Selected(vec![b"beta/two.rs".to_vec()]));

    // Esc aborts cleanly
    let mut mock_esc = MockTerminalBackend::new(80, 20, [TermEvent::Key(KeyCode::Esc)]);
    let out_esc = ctrl
        .run_static(
            &mut mock_esc,
            CorpusArena::from_bytes(b"a\nb\n".to_vec()),
            &SearchConfig::default(),
            &InteractiveConfig::default(),
        )
        .unwrap();
    assert_eq!(out_esc, InteractiveOutcome::Aborted);
}

/// In-memory `OsDirReader` mock used to verify that `FilterPipeline::filter_filesystem`
/// skips pruned subtrees and respects FD budgets without touching disk.
struct MockFsReader {
    tree: HashMap<String, Vec<(String, DirEntryKind)>>,
    handles: Mutex<HashMap<i64, (String, bool)>>,
    next_id: AtomicUsize,
    dirs_opened: AtomicUsize,
}

impl MockFsReader {
    fn new(tree: HashMap<String, Vec<(String, DirEntryKind)>>) -> Self {
        Self {
            tree,
            handles: Mutex::new(HashMap::new()),
            next_id: AtomicUsize::new(1),
            dirs_opened: AtomicUsize::new(0),
        }
    }
}

impl OsDirReader for MockFsReader {
    fn open_dir(&self, path: &[u8]) -> Option<DirHandle> {
        let p = String::from_utf8_lossy(path).into_owned();
        if !self.tree.contains_key(&p) {
            return None;
        }
        self.dirs_opened.fetch_add(1, Ordering::Relaxed);
        let id = self.next_id.fetch_add(1, Ordering::Relaxed) as i64;
        self.handles.lock().unwrap().insert(id, (p, false));
        Some(DirHandle(id))
    }

    fn open_child_dir(&self, parent: DirHandle, child_name: &[u8]) -> Option<DirHandle> {
        let base = {
            let g = self.handles.lock().unwrap();
            g.get(&parent.0)?.0.clone()
        };
        let child = String::from_utf8_lossy(child_name);
        let full = if base == "." {
            format!("./{child}")
        } else {
            format!("{base}/{child}")
        };
        self.open_dir(full.as_bytes())
    }

    fn close_dir(&self, handle: DirHandle) {
        self.handles.lock().unwrap().remove(&handle.0);
    }

    fn read_dir_batch(
        &self,
        handle: DirHandle,
        _buf: &mut [u8],
        _pos: &mut i64,
        on_entry: &mut dyn FnMut(&[u8], DirEntryKind),
    ) -> DirBatchStatus {
        let (path, already_read) = {
            let mut g = self.handles.lock().unwrap();
            let Some(slot) = g.get_mut(&handle.0) else {
                return DirBatchStatus::Error;
            };
            let prev = slot.1;
            slot.1 = true;
            (slot.0.clone(), prev)
        };
        if already_read {
            return DirBatchStatus::Eof;
        }
        if let Some(entries) = self.tree.get(&path) {
            for (name, kind) in entries {
                on_entry(name.as_bytes(), *kind);
            }
        }
        DirBatchStatus::More
    }

    fn stat_entry(
        &self,
        _parent: Option<DirHandle>,
        _path_or_name: &[u8],
        _follow: bool,
    ) -> Option<StatInfo> {
        None
    }

    fn stat_open_dir(&self, handle: DirHandle) -> Option<StatInfo> {
        Some(StatInfo {
            dev: 1,
            ino: handle.0 as u64,
            kind: DirEntryKind::Dir,
        })
    }

    fn recommended_walker_threads(&self) -> usize {
        2
    }

    fn fd_depth_budget(&self, _walker_threads: usize) -> usize {
        8
    }

    fn read_buffer_size(&self) -> usize {
        1024
    }
}

#[test]
fn dip_filter_filesystem_prunes_dead_subtrees_on_mock_os_reader() {
    let mut tree = HashMap::new();
    tree.insert(
        ".".into(),
        vec![
            ("src".into(), DirEntryKind::Dir),
            ("vendor".into(), DirEntryKind::Dir),
            ("secret".into(), DirEntryKind::Dir),
        ],
    );
    tree.insert(
        "./src".into(),
        vec![("main.rs".into(), DirEntryKind::File)],
    );
    tree.insert(
        "./vendor".into(),
        vec![("heavy".into(), DirEntryKind::Dir)],
    );
    tree.insert(
        "./vendor/heavy".into(),
        vec![("a.rs".into(), DirEntryKind::File)],
    );
    tree.insert(
        "./secret".into(),
        vec![("deep".into(), DirEntryKind::Dir)],
    );
    tree.insert(
        "./secret/deep".into(),
        vec![("main.rs".into(), DirEntryKind::File)],
    );

    let mock_fs = Arc::new(MockFsReader::new(tree));
    let pipe = make_pipeline();
    let mut sink = VecSink::new();
    let stats = pipe
        .filter_filesystem(
            mock_fs.clone(),
            &WalkerConfig::default(),
            "^src main",
            &SearchConfig::default(),
            false,
            &mut sink,
        )
        .unwrap();
    assert_eq!(stats.matched_count, 1);
    assert_eq!(sink.as_bytes(), b"src/main.rs\n");
    // Only `.` and `./src` should be opened; `vendor` and `secret` must be pruned before open.
    assert_eq!(
        mock_fs.dirs_opened.load(Ordering::Relaxed),
        2,
        "prefix pruner must skip opening vendor/ and secret/ entirely"
    );
}

#[test]
fn cli_flag_parser_covers_fzf_flags_and_rejects_invalid() {
    let opts = parse_args([
        "-f",
        "src .rs",
        "--scheme=path",
        "--tiebreak=pathname,length,end",
        "--walker=file,dir,hidden",
        "--walker-root",
        "/tmp",
        "/var",
        "--walker-skip=.git,target",
        "-e",
        "+i",
        "--literal",
        "--read0",
        "--print0",
        "--threads=4",
        "--walker-threads=3",
    ])
    .unwrap();
    assert_eq!(opts.filter.as_deref(), Some("src .rs"));
    assert_eq!(opts.search.scheme, ScoreScheme::Path);
    assert_eq!(opts.search.case_mode, CaseMode::Respect);
    assert!(opts.search.exact_default);
    assert!(opts.search.literal);
    assert_eq!(opts.search.delimiter, 0);
    assert_eq!(opts.search.output_delimiter, 0);
    assert_eq!(opts.walker.roots, vec!["/tmp", "/var"]);
    assert!(opts.walker.include_files && opts.walker.include_dirs && opts.walker.include_hidden);
    assert!(!opts.walker.follow_symlinks);
    assert_eq!(opts.search.matcher_threads, Some(4));
    assert_eq!(opts.walker.walker_threads, Some(3));

    assert!(parse_args(["--threads=0"]).is_err());
    assert!(parse_args(["--walker-threads=0"]).is_err());
    assert!(parse_args(["--scheme=invalid"]).is_err());
    assert!(parse_args(["--unknown-flag"]).is_err());
}

#[test]
fn real_filesystem_symlink_cycle_and_fzf_parity_integration() {
    let unique = format!(
        "fzp_integ_{}_{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    );
    let root = std::env::temp_dir().join(unique);
    std::fs::create_dir_all(root.join("src/nested")).unwrap();
    std::fs::create_dir_all(root.join("skipme/inner")).unwrap();
    std::fs::write(root.join("src/main.rs"), b"fn main() {}").unwrap();
    std::fs::write(root.join("src/nested/caf\u{00e9}.rs"), b"").unwrap();
    std::fs::write(root.join("skipme/inner/hidden.rs"), b"").unwrap();
    #[cfg(unix)]
    {
        // Create an adversarial symlink loop: src/nested/loop -> ../../src
        let _ = std::os::unix::fs::symlink(root.join("src"), root.join("src/nested/loop"));
    }

    let pipe = make_pipeline();
    let wcfg = WalkerConfig {
        roots: vec![root.to_string_lossy().into_owned()],
        skip_dirs: vec![b"skipme".to_vec()],
        ..Default::default()
    };
    let mut sink = VecSink::new();
    let stats = pipe
        .filter_filesystem(
            default_os_dir_reader(),
            &wcfg,
            "cafe",
            &SearchConfig::default(),
            false,
            &mut sink,
        )
        .unwrap();
    assert_eq!(stats.matched_count, 1);
    let out = String::from_utf8(sink.into_bytes()).unwrap();
    assert!(out.contains("caf\u{00e9}.rs"), "got: {out}");
    assert!(!out.contains("skipme"));

    // Clean up
    let _ = std::fs::remove_dir_all(&root);
}

#[test]
fn differential_parity_against_installed_fzf_binary() {
    // Only run if system `fzf` is available in PATH
    let fzf_ok = std::process::Command::new("fzf")
        .arg("--version")
        .output()
        .map(|o| o.status.success())
        .unwrap_or(false);
    if !fzf_ok {
        return;
    }

    let corpus_lines = [
        "src/main.rs",
        "src/lib.rs",
        "src/matcher/simd.rs",
        "src/matcher/smith_waterman.rs",
        "src/walker/os_darwin.rs",
        "tests/parity_and_adversarial.rs",
        "Cargo.toml",
        "README.md",
        "docs/LittleCMS2.10 API.pdf",
        "docs/Reporting and NEL",
        "vendor/fooBar/baz_qux.ts",
        "vendor/foo_bar/baz-qux.ts",
        "vendor/foo/bar/baz.ts",
        "unicode/caf\u{00e9}/file.txt",
        "unicode/bin/\u{1D70B}thon",
        "   spaced/trimmed.txt   ",
        "a/b/c",
        "abc",
        "ab_c",
        "xabcy",
        "x_a y a",
        "x/a y a",
        "xA y a",
        "x a",
        "/s/isrc",
        "/x/isrc",
        "/s1111111111111/isrc",
        "/s11111111111111/isrc",
        "/s11111111111111/isxrc",
        "/Users/coders/Documents/dev/weather/dist/server/_next/static/isr-cache-DG5Ckc2x.js",
        "/Users/coders/Documents/dev/boring/competition/raptor/ghostpdl/libpng/ci/.shellcheckrc",
    ];
    let input = format!("{}\n", corpus_lines.join("\n"));
    let fzp_bin = PathBuf::from(env!("CARGO_BIN_EXE_fzp"));

    let test_cases: &[&[&str]] = &[
        &["-f", ""],
        &["-f", "a"],
        &["-f", "abc"],
        &["-f", "srcmainrs"],
        &["-f", "Cargo.toml"],
        &["-f", "src .rs !test"],
        &["-f", ".rs$ | .md$"],
        &["-f", "^src"],
        &["-f", "'foo_bar"],
        &["-f", "!vendor !unicode"],
        &["-f", "!'src"],
        &["-f", "cafe"],
        &["-f", "cafe", "--literal"],
        &["-f", "fb", "--scheme=path"],
        &["-f", "a", "--scheme=path"],
        &["-f", "a", "--scheme=history"],
        &["-f", "src", "--tiebreak=begin"],
        &["-f", "src", "--tiebreak=end"],
        &["-f", "src", "--tiebreak=pathname,length"],
        &["-f", "src", "--no-sort"],
        &["-f", "Foo", "-i"],
        &["-f", "Foo", "+i"],
        &["-f", "bar", "-e"],
        &["-f", "zzzz_no_match"],
        &["-f", "a", "--tiebreak=begin"],
        &["-f", "a", "--tiebreak=end"],
        &["-f", "src", "--scheme=path"],
        &["-f", "src .rs$ !test"],
        &["-f", "src .rs | .md !test"],
        &["-f", "!vendor"],
        &["-f", "cargo", "-i", "--literal"],
        &["-f", "a e i o"],
    ];

    for &args in test_cases {
        use std::io::Write;
        use std::process::{Command, Stdio};

        let mut f_child = Command::new("fzf")
            .args(args)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .spawn()
            .unwrap();
        f_child.stdin.as_mut().unwrap().write_all(input.as_bytes()).unwrap();
        let f_out = f_child.wait_with_output().unwrap();

        let mut r_child = Command::new(&fzp_bin)
            .args(args)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .spawn()
            .unwrap();
        r_child.stdin.as_mut().unwrap().write_all(input.as_bytes()).unwrap();
        let r_out = r_child.wait_with_output().unwrap();

        assert_eq!(
            r_out.status.code(),
            f_out.status.code(),
            "exit code mismatch for args={args:?}"
        );
        assert_eq!(
            String::from_utf8_lossy(&r_out.stdout),
            String::from_utf8_lossy(&f_out.stdout),
            "stdout mismatch for args={args:?}"
        );
    }
}

#[test]
fn streaming_pipe_handles_fragmented_utf8_eintr_errors_recycling_and_matches_corpus() {
    use std::io::{self, Read};

    struct FragmentedEintrReader<'a> {
        data: &'a [u8],
        pos: usize,
        step: usize,
        fail_at: Option<usize>,
    }

    impl<'a> Read for FragmentedEintrReader<'a> {
        fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
            self.step += 1;
            if self.step % 7 == 0 {
                return Err(io::Error::new(io::ErrorKind::Interrupted, "synthetic EINTR"));
            }
            if let Some(limit) = self.fail_at {
                if self.pos >= limit {
                    return Err(io::Error::new(io::ErrorKind::Other, "synthetic read failure"));
                }
            }
            if self.pos >= self.data.len() {
                return Ok(0);
            }
            // Deliver erratic small chunks (1..=19 bytes) splitting multi-byte UTF-8 and lines
            let n = ((self.step % 19) + 1)
                .min(buf.len())
                .min(self.data.len() - self.pos);
            buf[..n].copy_from_slice(&self.data[self.pos..self.pos + n]);
            self.pos += n;
            Ok(n)
        }
    }

    // Build > 3 MiB input with zero-match, sparse-match (10%), and all-match bands plus UTF-8.
    let mut big = Vec::with_capacity(3_500_000);
    for i in 0..40_000usize {
        if i < 15_000 {
            // Non-matching band (exercises slab recycling).
            big.extend_from_slice(format!("miss/dir_{i:05}/unrelated_file_bbbbbbbbbbbb.dat\n").as_bytes());
        } else if i < 30_000 {
            if i % 10 == 0 {
                big.extend_from_slice(format!("src/mod_{i:05}/caf\u{00e9}_main.rs\n").as_bytes());
            } else {
                big.extend_from_slice(format!("other/dir_{i:05}/zzzzzzzzzzzzzzzzzzzz.txt\n").as_bytes());
            }
        } else {
            big.extend_from_slice(format!("src/dense_{i:05}/main_worker.rs\n").as_bytes());
        }
    }

    let pipe = make_pipeline();
    let cfg = SearchConfig {
        matcher_threads: Some(4),
        ..Default::default()
    };

    // Streaming pipe output must match single-slab corpus output byte for byte.
    let arena = CorpusArena::from_bytes(big.clone());
    for q in ["srcmainrs", "cafe", "zzzz_none", ""] {
        let mut expected = VecSink::new();
        pipe.filter_corpus(&arena, q, &cfg, false, &mut expected).unwrap();

        let mut actual = VecSink::new();
        let reader = FragmentedEintrReader {
            data: &big,
            pos: 0,
            step: 0,
            fail_at: None,
        };
        pipe.filter_reader_streaming(reader, q, &cfg, false, &mut actual)
            .unwrap();
        assert_eq!(
            actual.as_bytes(),
            expected.as_bytes(),
            "streaming pipe mismatch vs corpus for query={q:?}"
        );
    }

    // Real io::Error must propagate rather than silently truncating output.
    let failing = FragmentedEintrReader {
        data: &big,
        pos: 0,
        step: 0,
        fail_at: Some(256 * 1024),
    };
    let mut err_sink = VecSink::new();
    let err = pipe.filter_reader_streaming(failing, "srcmainrs", &cfg, false, &mut err_sink);
    assert!(err.is_err(), "expected io::Error propagation, got Ok");
}

#[test]
fn pipelined_wave_emit_cancels_cleanly_on_broken_pipe_without_deadlock() {
    use fzp::ports::ResultSink;
    use std::io;

    struct FailingSink {
        limit_bytes: usize,
        written: usize,
    }
    impl ResultSink for FailingSink {
        fn write_item(&mut self, bytes: &[u8], delim: u8) -> io::Result<()> {
            self.write_raw(bytes)?;
            self.write_raw(&[delim])
        }
        fn write_raw(&mut self, bytes: &[u8]) -> io::Result<()> {
            self.written += bytes.len();
            if self.written > self.limit_bytes {
                return Err(io::Error::new(io::ErrorKind::BrokenPipe, "broken pipe"));
            }
            Ok(())
        }
        fn flush(&mut self) -> io::Result<()> {
            Ok(())
        }
    }

    // More than 100k matching lines exercises multi-wave pipelined emission.
    let mut data = Vec::with_capacity(4_000_000);
    for i in 0..120_000usize {
        data.extend_from_slice(format!("src/pkg_{i:06}/main_module.rs\n").as_bytes());
    }
    let arena = CorpusArena::from_bytes(data);
    let pipe = make_pipeline();
    let cfg = SearchConfig {
        matcher_threads: Some(8),
        ..Default::default()
    };
    let mut failing = FailingSink {
        limit_bytes: 16 * 1024,
        written: 0,
    };
    let res = pipe.filter_corpus(&arena, "src", &cfg, false, &mut failing);
    assert!(res.is_err());
    assert_eq!(res.unwrap_err().kind(), io::ErrorKind::BrokenPipe);
}

