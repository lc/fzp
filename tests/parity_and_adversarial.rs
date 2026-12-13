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
    let pruner_factory: PrunerFactory = Arc::new(|plan: &QueryPlan| {
        Arc::new(AutomatonPrefixPruner::new(plan)) as Arc<dyn PrefixPruner>
    });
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
            for &needle in b"zZ.0q" {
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
    // "/a/" (3B) + 4-byte UTF-8 math italic pi (`\xf0\x9d\x9c\x8b`) + "thon" (4B) = 11 bytes, 8 chars.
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
            match_min_end: 2,
            match_end: 2,
            item_len: 10 + (i % 7),
            sort_len: 10 + (i % 7),
            pathname_base_start: 5 + (i % 7),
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
            match_min_end: 0,
            match_end: 0,
            item_len: 500 - (i % 300),
            sort_len: 500 - (i % 300),
            pathname_base_start: 490 - (i % 300),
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
        let sl = if i % 10 == 0 {
            5000 - (i % 500)
        } else {
            20 + (i % 40)
        };
        long_items.push(ScoredItem {
            score: 40 + (i % 3) as i32,
            match_begin: 0,
            match_min_end: 1,
            match_end: 1,
            item_len: sl,
            sort_len: sl,
            pathname_base_start: sl.saturating_sub(10),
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
    assert_eq!(
        out,
        InteractiveOutcome::Selected(vec![b"beta/two.rs".to_vec()])
    );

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
    cur_open: AtomicUsize,
    max_open: AtomicUsize,
}

impl MockFsReader {
    fn new(tree: HashMap<String, Vec<(String, DirEntryKind)>>) -> Self {
        Self {
            tree,
            handles: Mutex::new(HashMap::new()),
            next_id: AtomicUsize::new(1),
            dirs_opened: AtomicUsize::new(0),
            cur_open: AtomicUsize::new(0),
            max_open: AtomicUsize::new(0),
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
        let cur = self.cur_open.fetch_add(1, Ordering::AcqRel) + 1;
        self.max_open.fetch_max(cur, Ordering::AcqRel);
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
        if self.handles.lock().unwrap().remove(&handle.0).is_some() {
            self.cur_open.fetch_sub(1, Ordering::AcqRel);
        }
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
fn filter_filesystem_prunes_dead_subtrees_and_respects_fd_budget() {
    let mut tree = HashMap::new();
    tree.insert(
        ".".into(),
        vec![
            ("src".into(), DirEntryKind::Dir),
            ("vendor".into(), DirEntryKind::Dir),
            ("secret".into(), DirEntryKind::Dir),
        ],
    );
    tree.insert("./src".into(), vec![("main.rs".into(), DirEntryKind::File)]);
    tree.insert("./vendor".into(), vec![("heavy".into(), DirEntryKind::Dir)]);
    tree.insert(
        "./vendor/heavy".into(),
        vec![("a.rs".into(), DirEntryKind::File)],
    );
    tree.insert("./secret".into(), vec![("deep".into(), DirEntryKind::Dir)]);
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
    assert_eq!(
        mock_fs.cur_open.load(Ordering::Acquire),
        0,
        "all opened directory handles must be closed"
    );
    assert!(
        mock_fs.max_open.load(Ordering::Acquire) <= mock_fs.fd_depth_budget(2) * 2,
        "concurrent open directory handles exceeded FD budget"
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
fn real_filesystem_symlink_cycle_and_skip_dirs() {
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
        // Symlink cycle: src/nested/loop -> <root>/src
        std::os::unix::fs::symlink(root.join("src"), root.join("src/nested/loop")).unwrap();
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
            "'cafe",
            &SearchConfig::default(),
            false,
            &mut sink,
        )
        .unwrap();
    assert_eq!(stats.matched_count, 1);
    let out = String::from_utf8(sink.into_bytes()).unwrap();
    assert!(out.contains("caf\u{00e9}.rs"), "got: {out}");
    assert!(!out.contains("skipme"));

    let _ = std::fs::remove_dir_all(&root);
}

#[test]
fn differential_parity_against_installed_fzf_binary() {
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
        "/srv/repo/Workspace/archive/weather/dist/server/_next/static/isr-cache-DG5Ckc2x.js",
        "/srv/repo/Workspace/archive/boring/competition/raptor/ghostpdl/libpng/ci/.shellcheckrc",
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
        f_child
            .stdin
            .as_mut()
            .unwrap()
            .write_all(input.as_bytes())
            .unwrap();
        let f_out = f_child.wait_with_output().unwrap();

        let mut r_child = Command::new(&fzp_bin)
            .args(args)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .spawn()
            .unwrap();
        r_child
            .stdin
            .as_mut()
            .unwrap()
            .write_all(input.as_bytes())
            .unwrap();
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
            if self.step.is_multiple_of(7) {
                return Err(io::Error::new(
                    io::ErrorKind::Interrupted,
                    "synthetic EINTR",
                ));
            }
            if let Some(limit) = self.fail_at {
                if self.pos >= limit {
                    return Err(io::Error::other("synthetic read failure"));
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
            big.extend_from_slice(
                format!("miss/dir_{i:05}/unrelated_file_bbbbbbbbbbbb.dat\n").as_bytes(),
            );
        } else if i < 30_000 {
            if i % 10 == 0 {
                big.extend_from_slice(format!("src/mod_{i:05}/caf\u{00e9}_main.rs\n").as_bytes());
            } else {
                big.extend_from_slice(
                    format!("other/dir_{i:05}/zzzzzzzzzzzzzzzzzzzz.txt\n").as_bytes(),
                );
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
        pipe.filter_corpus(&arena, q, &cfg, false, &mut expected)
            .unwrap();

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
fn filter_emit_stops_cleanly_on_broken_pipe() {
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

    // Large match set exercises broken-pipe propagation during result emission.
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

#[test]
fn differential_ansi_field_and_tac_parity_against_installed_fzf() {
    use std::io::Write;
    use std::process::{Command, Stdio};

    let fzf_ok = Command::new("fzf")
        .arg("--version")
        .output()
        .map(|o| o.status.success())
        .unwrap_or(false);
    if !fzf_ok {
        return;
    }

    let fzp_bin = PathBuf::from(env!("CARGO_BIN_EXE_fzp"));
    let corpus = b"\x1b[1;34mHDR_COL1:HDR_COL2:HDR_COL3\x1b[0m\n\
\x1b[31malpha\x1b[0m:\x1b[32mbeta\x1b[0m:gamma\n\
one:two:three\n\
\x1b[38;5;208mfoo\x1b[0m:bar:baz\n\
zzzzzzzzzz:ab:end\n\
x:abcd:end\n\
  lead_ws   mid_tok   tail_tok  \n\
src/main.rs:42:fn main() {}\n\
src/lib.rs:10:pub mod cli;\n\
tests/test.rs:99:assert_eq!(1, 1);\n\
a1\n\
a2\n\
a3\n";

    let tmp_path = std::env::temp_dir().join(format!(
        "fzp_cli_diff_{}_{}.txt",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    ));
    std::fs::write(&tmp_path, corpus).unwrap();

    let cases: &[(&[&str], Option<&str>)] = &[
        (&["--ansi", "-f", "alpha"], None),
        (&["--ansi", "-f", "31m"], None),
        (&["--ansi", "-f", ""], None),
        (&["--ansi", "--header-lines=1", "--tac", "-f", ""], None),
        (&["-d", ":", "--nth=2", "-f", "beta"], None),
        (&["-d", ":", "--nth=2", "-f", ":"], None),
        (&["-d", ":", "--nth=1,3", "-f", "alpha gamma"], None),
        (&["-d", ":", "--nth=1,3", "-f", "ag"], None),
        (&["-d", ":", "--nth=1..2", "-f", "a:b"], None),
        (
            &["-d", ":", "--nth=2..", "-f", "a", "--tiebreak=length"],
            None,
        ),
        (
            &["-d", ":", "--with-nth=2", "-f", "a", "--tiebreak=length"],
            None,
        ),
        (&["-d", ":", "--with-nth=3,1", "-f", "beta"], None),
        (
            &["-d", ":", "--with-nth=3,1", "--nth=1", "-f", "gamma"],
            None,
        ),
        (
            &[
                "--ansi",
                "-d",
                ":",
                "--with-nth=2..",
                "--nth=1",
                "--tac",
                "-f",
                "a",
            ],
            None,
        ),
        (&["--ansi", "-d", ":", "--nth=2", "-f", "beta"], None),
        (&["--nth=2", "-f", "mid"], None),
        (&["-d", "[/:]", "--nth=2", "-f", "main"], None),
        (&["--tac", "-f", ""], None),
        (&["--tac", "--tiebreak=index", "-f", "a"], None),
        (&["--header-lines=1", "-f", ""], None),
        (&["--header-lines=1", "--tac", "-f", ""], None),
        (&["--header-lines=99", "--tac", "-f", ""], None),
        (&["--print-query", "-f", "main"], None),
        (&["--print-query", "-f", "zzzz_no_match"], None),
        (&["--print-query", "--print0", "-f", "main"], None),
        (&["-f", "ALPHA"], Some("-i --ansi")),
        (&["+i", "-f", "ALPHA"], Some("-i --ansi")),
    ];

    for &(args, env_opts) in cases {
        for use_mmap in [false, true] {
            let mut f_cmd = Command::new("fzf");
            f_cmd
                .args(args)
                .env_remove("FZF_DEFAULT_OPTS")
                .env_remove("FZP_DEFAULT_OPTS");
            let mut r_cmd = Command::new(&fzp_bin);
            r_cmd
                .args(args)
                .env_remove("FZF_DEFAULT_OPTS")
                .env_remove("FZP_DEFAULT_OPTS");
            if let Some(eo) = env_opts {
                f_cmd.env("FZF_DEFAULT_OPTS", eo);
                r_cmd.env("FZF_DEFAULT_OPTS", eo);
            }

            let (f_out, r_out) = if use_mmap {
                let f1 = std::fs::File::open(&tmp_path).unwrap();
                let f2 = std::fs::File::open(&tmp_path).unwrap();
                (
                    f_cmd.stdin(Stdio::from(f1)).output().unwrap(),
                    r_cmd.stdin(Stdio::from(f2)).output().unwrap(),
                )
            } else {
                let mut fc = f_cmd
                    .stdin(Stdio::piped())
                    .stdout(Stdio::piped())
                    .spawn()
                    .unwrap();
                fc.stdin.as_mut().unwrap().write_all(corpus).unwrap();
                let mut rc = r_cmd
                    .stdin(Stdio::piped())
                    .stdout(Stdio::piped())
                    .spawn()
                    .unwrap();
                rc.stdin.as_mut().unwrap().write_all(corpus).unwrap();
                (
                    fc.wait_with_output().unwrap(),
                    rc.wait_with_output().unwrap(),
                )
            };

            assert_eq!(
                r_out.status.code(),
                f_out.status.code(),
                "exit code mismatch use_mmap={use_mmap} args={args:?} env={env_opts:?}"
            );
            assert_eq!(
                r_out.stdout, f_out.stdout,
                "stdout mismatch use_mmap={use_mmap} args={args:?} env={env_opts:?}"
            );
        }
    }

    let _ = std::fs::remove_file(&tmp_path);
}

#[test]
fn interactive_preview_bind_expect_header_tac_and_inline_height() {
    use fzp::cli::parse_args;
    use fzp::domain::{HeightSpec, ScreenMode};
    use fzp::ports::{KeyCode, PreviewSnapshot, TermEvent};
    use fzp::process::{MockActionExecutor, MockPreviewRunner, RecordedAction};

    let opts = parse_args([
        "--height=50%",
        "--min-height=4",
        "--border=rounded",
        "--layout=reverse",
        "--ansi",
        "--tac",
        "--header=COL_HEADER",
        "--header-lines=1",
        "--print-query",
        "--preview=echo {}",
        "--preview-window=right:40%:wrap",
        "--expect=ctrl-v",
        "--bind=ctrl-y:execute-silent(copy {}),ctrl-e:execute(edit {}),ctrl-t:toggle-preview,change:reload(gen {q})",
    ])
    .unwrap();

    assert_eq!(opts.search.header_lines, 1);
    assert!(opts.search.tac);
    assert!(opts.search.ansi);
    assert!(opts.search.print_query);

    let executor = Arc::new(MockActionExecutor::new());
    // When user types 'r', `change:reload(gen {q})` delivers a fresh batch (including 1 header line).
    let mut reload_batch = WalkedBatch::with_capacity(128, 4);
    for line in [b"RELOAD_HDR".as_slice(), b"rel_alpha", b"rel_beta"] {
        let off = reload_batch.slab.len() as u32;
        reload_batch.slab.extend_from_slice(line);
        reload_batch.spans.push((off, line.len() as u32));
    }
    executor.push_reload_batches(vec![reload_batch]);

    let preview = MockPreviewRunner::with_snapshots([
        PreviewSnapshot {
            generation: 1,
            lines: vec![b"preview line 1".to_vec(), b"preview line 2".to_vec()],
            running: false,
        },
        PreviewSnapshot {
            generation: 2,
            lines: vec![b"reloaded preview".to_vec()],
            running: false,
        },
    ]);

    let mut ctrl = InteractiveController::new(
        Arc::new(FzfQueryCompiler),
        Arc::new(FzfV2Evaluator),
        Arc::new(TopKRanker),
    )
    .with_preview_runner(Box::new(preview))
    .with_action_executor(Arc::clone(&executor) as Arc<dyn fzp::ports::ActionExecutor>);

    // Initial corpus: line 0 is pinned header; lines 1..3 reversed by --tac -> "gamma" is first.
    let arena = CorpusArena::from_bytes(
        b"PINNED_HDR\n\x1b[31malpha\x1b[0m\n\x1b[32mgamma\x1b[0m\n".to_vec(),
    );

    let mut tty = MockTerminalBackend::new(
        80,
        20,
        vec![
            TermEvent::Key(KeyCode::CtrlY),     // execute-silent(copy 'gamma')
            TermEvent::Key(KeyCode::CtrlE),     // execute(edit 'gamma') -> suspend/resume
            TermEvent::Key(KeyCode::CtrlT),     // toggle-preview off
            TermEvent::Key(KeyCode::CtrlT),     // toggle-preview back on
            TermEvent::Key(KeyCode::Char('r')), // triggers change:reload(gen 'r')
            TermEvent::Key(KeyCode::CtrlV), // --expect accepts top reloaded item ("rel_beta" under --tac)
        ],
    );

    let outcome = ctrl
        .run_static(&mut tty, arena, &opts.search, &opts.interactive)
        .unwrap();

    assert_eq!(
        tty.screen_mode,
        ScreenMode::Inline {
            height: HeightSpec::Percent(50),
            min_height: 4,
            min_rows: 4,
        }
    );
    assert_eq!(tty.screen_mode.resolved_max_rows(20), 10);
    assert_eq!(tty.suspend_count, 1);
    assert_eq!(tty.resume_count, 1);

    let actions = executor.recorded_actions();
    assert_eq!(
        actions[0],
        RecordedAction::Silent("copy 'gamma'".to_string())
    );
    assert_eq!(
        actions[1],
        RecordedAction::Foreground("edit 'gamma'".to_string())
    );
    assert_eq!(
        actions[2],
        RecordedAction::Reload {
            cmd: "gen 'r'".to_string(),
            delimiter: b'\n',
        }
    );

    assert_eq!(ctrl.last_query, "r");
    assert_eq!(ctrl.last_expect_key.as_deref(), Some("ctrl-v"));
    // Under --tac, "rel_beta" comes before "rel_alpha" (RELOAD_HDR was pinned as header line).
    assert_eq!(
        outcome,
        InteractiveOutcome::Selected(vec![b"rel_beta".to_vec()])
    );

    // Verify outer border, static/pinned headers, scripted preview content, and CtrlT toggle-off.
    let decoded_frames: Vec<String> = tty
        .frames
        .iter()
        .map(|f| String::from_utf8_lossy(f).into_owned())
        .collect();
    assert!(
        decoded_frames.len() >= 4,
        "expected frames across initial render and toggle-preview, got {}",
        decoded_frames.len()
    );
    assert!(decoded_frames[0].contains("╭"));
    assert!(decoded_frames[0].contains("COL_HEADER"));
    assert!(decoded_frames[0].contains("PINNED_HDR"));
    assert!(
        decoded_frames[0].contains("preview line 1"),
        "initial frame must render scripted preview content"
    );
    assert!(
        !decoded_frames[3].contains("preview line 1"),
        "frame after CtrlT toggle-preview must hide preview content"
    );
}

#[test]
fn interactive_streaming_pipe_via_spawn_reader_stream() {
    use fzp::ingest::spawn_reader_stream;
    use fzp::ports::{KeyCode, TermEvent};
    use std::io::Cursor;
    use std::sync::atomic::AtomicBool;

    let data = b"first/alpha.rs\nsecond/beta.rs\nthird/main.rs\n".to_vec();
    let cancel = Arc::new(AtomicBool::new(false));
    let (rx, handle) = spawn_reader_stream(Cursor::new(data), b'\n', Arc::clone(&cancel));
    // Wait for the 3-line cursor stream to enqueue its batch into the bounded channel so
    // zero-latency mock key events do not race ahead of OS thread startup.
    handle.join().expect("reader stream thread panicked");

    let mut ctrl = InteractiveController::new(
        Arc::new(FzfQueryCompiler),
        Arc::new(FzfV2Evaluator),
        Arc::new(TopKRanker),
    );
    let mut tty = MockTerminalBackend::new(
        80,
        20,
        vec![
            TermEvent::Key(KeyCode::Char('b')),
            TermEvent::Key(KeyCode::Char('e')),
            TermEvent::Key(KeyCode::Char('t')),
            TermEvent::Key(KeyCode::Enter),
        ],
    );

    let outcome = ctrl
        .run_streaming(
            &mut tty,
            rx,
            cancel,
            &SearchConfig::default(),
            &InteractiveConfig::default(),
        )
        .unwrap();

    assert_eq!(
        outcome,
        InteractiveOutcome::Selected(vec![b"second/beta.rs".to_vec()])
    );
}

#[test]
fn shell_integration_scripts_emit_valid_zsh_bash_fish() {
    #[cfg(unix)]
    use std::io::Write;
    use std::process::Command;
    #[cfg(unix)]
    use std::process::Stdio;

    let fzp_bin = PathBuf::from(env!("CARGO_BIN_EXE_fzp"));
    for (flag, _shell) in [
        ("--zsh", Some("zsh")),
        ("--bash", Some("bash")),
        ("--fish", Some("fish")),
    ] {
        let out = Command::new(&fzp_bin).arg(flag).output().unwrap();
        assert!(out.status.success(), "{flag} failed");
        let text = String::from_utf8(out.stdout).unwrap();
        assert!(text.contains("fzp"), "{flag} script should reference fzp");
        #[cfg(unix)]
        if let Some(sh) = _shell {
            if let Ok(mut child) = Command::new(sh)
                .arg("-n")
                .stdin(Stdio::piped())
                .stderr(Stdio::piped())
                .spawn()
            {
                child
                    .stdin
                    .as_mut()
                    .unwrap()
                    .write_all(text.as_bytes())
                    .unwrap();
                let chk = child.wait_with_output().unwrap();
                assert!(
                    chk.status.success(),
                    "{sh} -n rejected {flag}: {}",
                    String::from_utf8_lossy(&chk.stderr)
                );
            }
        }
    }
}

#[cfg(unix)]
#[test]
fn interactive_raw_tty_works_in_real_pty() {
    use std::process::Command;

    let py_ok = Command::new("python3")
        .arg("--version")
        .output()
        .map(|o| o.status.success())
        .unwrap_or(false);
    if !py_ok {
        return;
    }

    let fzp_bin = PathBuf::from(env!("CARGO_BIN_EXE_fzp"));
    let script = r#"
import fcntl, os, pty, select, subprocess, sys, termios, time

bin_path = sys.argv[1]
master, slave = pty.openpty()
def setup():
    os.setsid()
    fcntl.ioctl(slave, termios.TIOCSCTTY, 0)

r_pipe, w_pipe = os.pipe()
os.write(w_pipe, b"alpha\nbeta\ngamma\n")
os.close(w_pipe)

env = os.environ.copy()
env.pop("FZP_DEFAULT_OPTS", None)
env.pop("FZF_DEFAULT_OPTS", None)
p = subprocess.Popen(
    [bin_path, "--height=40%", "--layout=reverse"],
    stdin=r_pipe,
    stdout=subprocess.PIPE,
    stderr=slave,
    preexec_fn=setup,
    env=env,
)
os.close(slave)
os.close(r_pipe)

buf = b""
dsr_sent = False
keys_sent = False
t0 = time.monotonic()
while time.monotonic() - t0 < 5.0:
    if select.select([master], [], [], 0.03)[0]:
        try:
            chunk = os.read(master, 8192)
            if chunk:
                buf += chunk
                if b"\x1b[6n" in buf and not dsr_sent:
                    os.write(master, b"\x1b[10;1R")
                    dsr_sent = True
        except OSError:
            pass
    if p.poll() is not None:
        break
    # Wait for the loaded list before navigating, including on slow CI hosts.
    if not keys_sent and b"3/3" in buf:
        os.write(master, b"\x1b[B\r")
        keys_sent = True

rc = p.poll()
if rc is None:
    p.kill()
stdout_b, _ = p.communicate(timeout=2)
os.close(master)
assert rc == 0, f"unexpected rc={rc}, pty={buf!r}"
assert stdout_b == b"beta\n", f"unexpected stdout={stdout_b!r}"
"#;
    let out = Command::new("python3")
        .arg("-c")
        .arg(script)
        .arg(&fzp_bin)
        .output()
        .expect("failed to run python3 PTY test");
    assert!(
        out.status.success(),
        "real PTY interactive test failed:\nstdout: {}\nstderr: {}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr),
    );
}
