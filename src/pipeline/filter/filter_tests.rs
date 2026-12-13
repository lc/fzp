use std::sync::Arc;

use crate::domain::{DirEntryKind, FieldTransform, SearchConfig, TiebreakCriterion, WalkerConfig};
use crate::ingest::{CorpusArena, VecSink};
use crate::matcher::{AutomatonPrefixPruner, FzfQueryCompiler, FzfV2Evaluator};
use crate::ports::{DirBatchStatus, DirHandle, OsDirReader, StatInfo};
use crate::ranker::BucketRanker;
use crate::text::fields::{parse_delimiter, parse_field_ranges};

use super::FilterPipeline;

fn make_pipeline() -> FilterPipeline {
    FilterPipeline::new(
        Arc::new(FzfQueryCompiler),
        Arc::new(FzfV2Evaluator),
        Arc::new(BucketRanker),
        Arc::new(|plan| Arc::new(AutomatonPrefixPruner::new(plan))),
    )
}

fn filter_lines(lines: &[&str], query: &str, config: &SearchConfig) -> Vec<String> {
    let mut raw = Vec::new();
    for line in lines {
        raw.extend_from_slice(line.as_bytes());
        raw.push(b'\n');
    }
    let arena = CorpusArena::from_bytes(raw);
    let mut sink = VecSink::new();
    let pipeline = make_pipeline();
    pipeline
        .filter_corpus(&arena, query, config, config.explicit_tiebreak, &mut sink)
        .unwrap();
    String::from_utf8(sink.into_bytes())
        .unwrap()
        .lines()
        .map(str::to_string)
        .collect()
}

/// Deterministic single-directory `OsDirReader` returning fixed entries in exact order.
struct FixedRootDirReader {
    entries: Vec<(Vec<u8>, DirEntryKind)>,
}

impl OsDirReader for FixedRootDirReader {
    fn open_dir(&self, _path: &[u8]) -> Option<DirHandle> {
        Some(DirHandle(1))
    }

    fn open_child_dir(&self, _parent: DirHandle, _child_name: &[u8]) -> Option<DirHandle> {
        None
    }

    fn close_dir(&self, _handle: DirHandle) {}

    fn read_dir_batch(
        &self,
        _handle: DirHandle,
        _buf: &mut [u8],
        pos: &mut i64,
        on_entry: &mut dyn FnMut(&[u8], DirEntryKind),
    ) -> DirBatchStatus {
        if *pos > 0 {
            return DirBatchStatus::Eof;
        }
        *pos = 1;
        for (name, kind) in &self.entries {
            on_entry(name, *kind);
        }
        DirBatchStatus::Eof
    }

    fn stat_entry(
        &self,
        _parent: Option<DirHandle>,
        _path_or_name: &[u8],
        _follow: bool,
    ) -> Option<StatInfo> {
        None
    }

    fn stat_open_dir(&self, _handle: DirHandle) -> Option<StatInfo> {
        None
    }

    fn recommended_walker_threads(&self) -> usize {
        1
    }

    fn fd_depth_budget(&self, _walker_threads: usize) -> usize {
        16
    }

    fn read_buffer_size(&self) -> usize {
        4096
    }
}

#[test]
fn header_lines_disables_filesystem_prefix_pruning() {
    let reader = Arc::new(FixedRootDirReader {
        entries: vec![
            (b"header_unrelated.txt".to_vec(), DirEntryKind::File),
            (b"target_match.rs".to_vec(), DirEntryKind::File),
        ],
    });
    let walker_cfg = WalkerConfig {
        roots: vec![".".to_string()],
        include_files: true,
        include_dirs: false,
        follow_symlinks: false,
        include_hidden: true,
        skip_dirs: Vec::new(),
        walker_threads: Some(1),
    };
    let search_cfg = SearchConfig {
        header_lines: 1,
        ..SearchConfig::default()
    };

    let pipeline = make_pipeline();
    let mut sink = VecSink::new();
    let stats = pipeline
        .filter_filesystem(reader, &walker_cfg, "target", &search_cfg, false, &mut sink)
        .unwrap();

    assert_eq!(stats.matched_count, 1);
    assert_eq!(sink.as_bytes(), b"target_match.rs\n");
}

#[test]
fn literal_case_insensitive_rare_anchor_matches_kelvin_sign() {
    let cfg = SearchConfig {
        literal: true,
        ..SearchConfig::default()
    };
    // Query `ok` contains rare byte `k`; under case-insensitive `--literal`, U+212A (Kelvin
    // sign) folds to `k`, so rare-byte scanning must not skip non-ASCII lines.
    let out = filter_lines(&["noise_line", "o\u{212A}", "other"], "ok", &cfg);
    assert_eq!(out, vec!["o\u{212A}"]);
}

#[test]
fn with_nth_expansion_pathname_tiebreak_does_not_saturate() {
    let cfg = SearchConfig {
        tiebreaks: vec![TiebreakCriterion::Pathname],
        explicit_tiebreak: true,
        field_transform: FieldTransform {
            delimiter: parse_delimiter(",").unwrap(),
            nth: Vec::new(),
            with_nth: parse_field_ranges("1,1").unwrap(),
        },
        ..SearchConfig::default()
    };
    let out = filter_lines(&["a/xxfoo,padding12345", "x/xfoo"], "foo", &cfg);
    assert_eq!(out, vec!["x/xfoo", "a/xxfoo,padding12345"]);

    // Repeated field expansion where projected view is strictly longer than raw bytes.
    let expanded_cfg = SearchConfig {
        field_transform: FieldTransform {
            delimiter: parse_delimiter(",").unwrap(),
            nth: Vec::new(),
            with_nth: parse_field_ranges("1,1,1").unwrap(),
        },
        ..cfg
    };
    let out_expanded = filter_lines(&["a/xxfoo,p", "x/xfoo"], "foo", &expanded_cfg);
    assert_eq!(out_expanded, vec!["x/xfoo", "a/xxfoo,p"]);
}

#[test]
fn utf8_rune_unit_tiebreaks_end_begin_and_pathname() {
    let end_cfg = SearchConfig {
        tiebreaks: vec![TiebreakCriterion::End],
        explicit_tiebreak: true,
        ..SearchConfig::default()
    };
    assert_eq!(
        filter_lines(&["漢漢漢aXXXX", "xxxa"], "a", &end_cfg),
        vec!["xxxa", "漢漢漢aXXXX"]
    );

    let begin_cfg = SearchConfig {
        tiebreaks: vec![TiebreakCriterion::Begin],
        explicit_tiebreak: true,
        ..SearchConfig::default()
    };
    assert_eq!(
        filter_lines(&["xxa", "漢a"], "a", &begin_cfg),
        vec!["漢a", "xxa"]
    );
    // Leading Unicode whitespace (`\u{3000}`) trims consistently with `str::trim()`.
    assert_eq!(
        filter_lines(&["xfoo", "\u{3000}foo"], "foo", &begin_cfg),
        vec!["\u{3000}foo", "xfoo"]
    );

    // Pathname tiebreak (`pathname` and `pathname,length`).
    let path_cfg = SearchConfig {
        tiebreaks: vec![TiebreakCriterion::Pathname],
        explicit_tiebreak: true,
        ..SearchConfig::default()
    };
    assert_eq!(
        filter_lines(&["a/xxz", "a/漢z"], "z", &path_cfg),
        vec!["a/漢z", "a/xxz"]
    );

    let path_len_cfg = SearchConfig {
        tiebreaks: vec![TiebreakCriterion::Pathname, TiebreakCriterion::Length],
        explicit_tiebreak: true,
        ..SearchConfig::default()
    };
    assert_eq!(
        filter_lines(&["a/xxz", "a/漢z"], "z", &path_len_cfg),
        vec!["a/漢z", "a/xxz"]
    );

    // Combined `pathname,begin` with leading spaces preserves exact basename offset.
    let path_begin_cfg = SearchConfig {
        tiebreaks: vec![TiebreakCriterion::Pathname, TiebreakCriterion::Begin],
        explicit_tiebreak: true,
        ..SearchConfig::default()
    };
    assert_eq!(
        filter_lines(&["a/xfoo", "   a/foo"], "foo", &path_begin_cfg),
        vec!["   a/foo", "a/xfoo"]
    );
}

#[test]
fn multi_term_begin_and_end_tiebreaks_use_min_end_and_max_end() {
    let begin_cfg = SearchConfig {
        tiebreaks: vec![TiebreakCriterion::Begin],
        explicit_tiebreak: true,
        ..SearchConfig::default()
    };
    let end_cfg = SearchConfig {
        tiebreaks: vec![TiebreakCriterion::End],
        explicit_tiebreak: true,
        ..SearchConfig::default()
    };

    // Multi-term `'foo 'bar`: `foo xxxxx bar` (min_end 3) beats `x foo bar xxxx` (min_end 5).
    assert_eq!(
        filter_lines(
            &["x foo bar xxxx", "foo xxxxx bar"],
            "'foo 'bar",
            &begin_cfg
        ),
        vec!["foo xxxxx bar", "x foo bar xxxx"]
    );

    // Multi-term `'fooooo 'bar`: `x bar xx fooooo` wins BOTH `--tiebreak=begin` (min_end 5 < 6)
    // and `--tiebreak=end` (max_end 15 > 13) against `fooooo xx bar x`.
    assert_eq!(
        filter_lines(
            &["fooooo xx bar x", "x bar xx fooooo"],
            "'fooooo 'bar",
            &begin_cfg
        ),
        vec!["x bar xx fooooo", "fooooo xx bar x"]
    );
    assert_eq!(
        filter_lines(
            &["fooooo xx bar x", "x bar xx fooooo"],
            "'fooooo 'bar",
            &end_cfg
        ),
        vec!["x bar xx fooooo", "fooooo xx bar x"]
    );

    // Single-term fuzzy `ab`: `x_a_x_b` (min_end 7) beats `a_xxxxx_b` (min_end 9).
    assert_eq!(
        filter_lines(&["a_xxxxx_b", "x_a_x_b"], "ab", &begin_cfg),
        vec!["x_a_x_b", "a_xxxxx_b"]
    );
}

#[test]
fn ansi_with_nth_matches_visible_projected_fields_only() {
    let cfg = SearchConfig {
        ansi: true,
        field_transform: FieldTransform {
            delimiter: parse_delimiter(":").unwrap(),
            nth: Vec::new(),
            with_nth: parse_field_ranges("2").unwrap(),
        },
        ..SearchConfig::default()
    };
    let lines = &[
        "\x1b[31malpha\x1b[0m:\x1b[32mtarget\x1b[0m:tail",
        "\x1b[32mtarget\x1b[0m:\x1b[31mother\x1b[0m:tail",
    ];
    // Field 2 is `target` only on line 0; SGR code bytes (`32m`) are stripped before matching.
    assert_eq!(
        filter_lines(lines, "target", &cfg),
        vec!["alpha:target:tail"]
    );
    assert!(filter_lines(lines, "32m", &cfg).is_empty());
}

#[test]
fn transformed_pipe_retains_original_fields_and_reverses_ties_across_slabs() {
    let config = SearchConfig {
        ansi: true,
        tac: true,
        print_query: true,
        delimiter: 0,
        matcher_threads: Some(2),
        field_transform: FieldTransform {
            delimiter: parse_delimiter(":").unwrap(),
            with_nth: parse_field_ranges("3..").unwrap(),
            nth: parse_field_ranges("1").unwrap(),
        },
        ..SearchConfig::default()
    };
    let mut input = "file:1:\x1b[31mcafé\x1b[0m:tail\0cafe:2:miss:cafe\0"
        .as_bytes()
        .to_vec();
    // The first slab has sparse matches. The second contains a record larger
    // than a standard slab, then an unterminated final match.
    input.extend(std::iter::repeat_n(b'x', 64 * 1024));
    input.push(0);
    input.extend(std::iter::repeat_n(b'x', 1100 * 1024));
    input.extend_from_slice("\0next:3:café:tail".as_bytes());

    let mut sink = VecSink::new();
    let stats = make_pipeline()
        .filter_reader_streaming(input.as_slice(), "cafe", &config, false, &mut sink)
        .unwrap();
    assert_eq!(stats.matched_count, 2);
    assert_eq!(
        sink.as_bytes(),
        "cafe\nnext:3:café:tail\nfile:1:café:tail\n".as_bytes()
    );
}

#[test]
fn tac_pipe_without_sort_reverses_input_order_even_for_lower_scores() {
    let config = SearchConfig {
        tac: true,
        sort: false,
        output_delimiter: 0,
        ..SearchConfig::default()
    };
    let mut sink = VecSink::new();
    make_pipeline()
        .filter_reader_streaming(&b"ab\nmiss\na--b"[..], "ab", &config, false, &mut sink)
        .unwrap();
    assert_eq!(sink.as_bytes(), b"a--b\0ab\0");
}

#[test]
fn transformed_pipe_empty_plan_strips_ansi_before_reversed_output() {
    let config = SearchConfig {
        tac: true,
        ansi: true,
        print_query: true,
        ..SearchConfig::default()
    };
    let mut sink = VecSink::new();
    make_pipeline()
        .filter_reader_streaming(&b"a\n\x1b[31mb\x1b[0m"[..], "!", &config, false, &mut sink)
        .unwrap();
    assert_eq!(sink.as_bytes(), b"!\nb\na\n");
}

#[test]
fn transformed_pipe_read_error_does_not_emit_query_or_partial_matches() {
    use std::io::{self, Read};

    struct FailingReader;
    impl Read for FailingReader {
        fn read(&mut self, _buf: &mut [u8]) -> io::Result<usize> {
            Err(io::Error::other("read failed"))
        }
    }
    let config = SearchConfig {
        ansi: true,
        print_query: true,
        matcher_threads: Some(2),
        ..SearchConfig::default()
    };
    let mut input = vec![b'x'; 1024 * 1024];
    input[..4].copy_from_slice(b"hit\n");
    let mut sink = VecSink::new();
    let err = make_pipeline()
        .filter_reader_streaming(
            input.as_slice().chain(FailingReader),
            "hit",
            &config,
            false,
            &mut sink,
        )
        .unwrap_err();
    assert_eq!(err.kind(), io::ErrorKind::Other);
    assert!(sink.as_bytes().is_empty());
}
