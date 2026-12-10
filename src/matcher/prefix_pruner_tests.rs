use super::*;
use crate::domain::{ScoreScheme, SearchConfig};
use crate::matcher::query::FzfQueryCompiler;
use crate::matcher::smith_waterman::FzfV2Evaluator;
use crate::ports::{MatcherScratch, PlanEvaluator, QueryCompiler};

fn verify_soundness(query: &str, paths: &[&str]) {
    let cfg = SearchConfig::default();
    let plan = FzfQueryCompiler.compile(query, &cfg);
    let pruner = AutomatonPrefixPruner::new(&plan);
    let mut scratch = MatcherScratch::with_capacity(256);

    for &path in paths {
        let full_match = FzfV2Evaluator
            .eval_plan(&plan, path.as_bytes(), ScoreScheme::Path, &mut scratch)
            .is_some();

        let parts: Vec<&str> = path.split('/').collect();
        let mut state = match pruner.init_root(b"") {
            PrefixDecision::Continue(s) => s,
            PrefixDecision::PruneSubtree => {
                assert!(
                    !full_match,
                    "false negative at init_root for query={query:?} path={path:?}"
                );
                continue;
            }
        };

        let mut pruned = false;
        let mut prefix_buf = Vec::new();
        for &dir in &parts[..parts.len() - 1] {
            prefix_buf.extend_from_slice(dir.as_bytes());
            prefix_buf.push(b'/');
            match pruner.advance_dir(&state, dir.as_bytes(), &prefix_buf) {
                PrefixDecision::Continue(next_state) => state = next_state,
                PrefixDecision::PruneSubtree => {
                    pruned = true;
                    break;
                }
            }
        }

        if pruned {
            assert!(
                !full_match,
                "false negative: subtree pruned for matching query={query:?} path={path:?}"
            );
        } else {
            let filename = parts[parts.len() - 1].as_bytes();
            let allowed = pruner.may_match_file(&state, filename);
            if full_match {
                assert!(
                    allowed,
                    "false negative: may_match_file rejected matching query={query:?} path={path:?}"
                );
            }
        }
    }
}

#[test]
fn exhaustive_zero_false_negatives_across_all_query_kinds() {
    let paths = [
        "src/matcher/smith_waterman.rs",
        "src/matcher/simd.rs",
        "src/ranker/bucket.rs",
        "tests/integration_test.rs",
        "docs/café/résumé.md",
        "café/smith.rs",
        "foo/bar/baz.txt",
        "  leading_space/file.rs",
        "dir/trailing_space.rs  ",
        "Cargo.toml",
        "target/release/fzp",
        "a/b/c/d/e/file.go",
    ];

    let queries = [
        "",
        "swrs",
        "matcher",
        "'smith",
        "'matcher/smith",
        "'foo'",
        "!'foo'",
        "^src/",
        "^src/matcher",
        "^Cargo.toml$",
        ".rs$",
        "matcher/simd.rs$",
        "!target",
        "!'test",
        "!^docs/",
        "!.toml$",
        "!^Cargo.toml$",
        "cafe",
        "resume",
        "^leading_space",
        "trailing_space.rs$",
        "src .rs$ !target",
        "bucket | simd",
    ];

    for q in queries {
        verify_soundness(q, &paths);
    }
}

#[test]
fn prunes_subtrees_for_prefix_equal_and_negated_terms() {
    let cfg = SearchConfig::default();

    let p_pre = FzfQueryCompiler.compile("^src/", &cfg);
    let pruner = AutomatonPrefixPruner::new(&p_pre);
    let root = match pruner.init_root(b"") {
        PrefixDecision::Continue(s) => s,
        PrefixDecision::PruneSubtree => panic!("root should not prune"),
    };
    assert!(matches!(
        pruner.advance_dir(&root, b"target", b"target/"),
        PrefixDecision::PruneSubtree
    ));
    assert!(matches!(
        pruner.advance_dir(&root, b"src", b"src/"),
        PrefixDecision::Continue(_)
    ));

    let p_neg = FzfQueryCompiler.compile("!target", &cfg);
    let pruner_neg = AutomatonPrefixPruner::new(&p_neg);
    let root_neg = match pruner_neg.init_root(b"") {
        PrefixDecision::Continue(s) => s,
        PrefixDecision::PruneSubtree => panic!("root should not prune"),
    };
    assert!(matches!(
        pruner_neg.advance_dir(&root_neg, b"target", b"target/"),
        PrefixDecision::PruneSubtree
    ));

    // `!.rs$` must never prune a directory named `foo.rs/` (descendants may end in `.txt`).
    let p_negsuf = FzfQueryCompiler.compile("!.rs$", &cfg);
    let pruner_negsuf = AutomatonPrefixPruner::new(&p_negsuf);
    let root_ns = match pruner_negsuf.init_root(b"") {
        PrefixDecision::Continue(s) => s,
        PrefixDecision::PruneSubtree => panic!("root should not prune"),
    };
    assert!(matches!(
        pruner_negsuf.advance_dir(&root_ns, b"foo.rs", b"foo.rs/"),
        PrefixDecision::Continue(_)
    ));
}

#[test]
fn vertical_tab_whitespace_never_false_prunes() {
    let paths = [
        "\x0bfoo/café.rs",
        " \x0bfoo/café.rs",
        "\x0bfoo/bar.rs",
        " \x0bfoo/bar.rs",
        "\x0ba",
        "\x0ba\x0b",
        "\x0bá",
        "dir/a\x0b",
        "\x0bfoo",
        "\x0bfoo\x0b",
    ];
    let queries = [
        "^foo",
        "^foo/",
        "!^\x0bfoo",
        "^\x0bfoo",
        "^foo$",
        "^\x0bfoo$",
        "^a",
        "a$",
        "^a$",
        "!^a",
        "!a$",
    ];
    for q in queries {
        verify_soundness(q, &paths);
    }

    // Explicit subtree checks for PosPrefix (`^foo` on `\x0bfoo/`) and NegPrefix (`!^\x0bfoo` on ` \x0bfoo/`).
    let cfg = SearchConfig::default();
    let p_pos = FzfQueryCompiler.compile("^foo", &cfg);
    let pruner_pos = AutomatonPrefixPruner::new(&p_pos);
    let PrefixDecision::Continue(root_pos) = pruner_pos.init_root(b"") else {
        panic!("root should not prune");
    };
    assert!(matches!(
        pruner_pos.advance_dir(&root_pos, b"\x0bfoo", b"\x0bfoo/"),
        PrefixDecision::Continue(_)
    ));

    let p_neg = FzfQueryCompiler.compile("!^\x0bfoo", &cfg);
    let pruner_neg = AutomatonPrefixPruner::new(&p_neg);
    let PrefixDecision::Continue(root_neg) = pruner_neg.init_root(b"") else {
        panic!("root should not prune");
    };
    assert!(matches!(
        pruner_neg.advance_dir(&root_neg, b" \x0bfoo", b" \x0bfoo/"),
        PrefixDecision::Continue(_)
    ));
    assert!(matches!(
        pruner_neg.advance_dir(&root_neg, b"\x0bfoo", b"\x0bfoo/"),
        PrefixDecision::PruneSubtree
    ));
}

#[test]
fn exact_boundary_pruner_soundness_and_subtree_pruning() {
    let paths = [
        "foo/bar.rs",
        "foobar/baz.rs",
        "bar_foo/x.rs",
        "éfoo/bar.rs",
        "fooé/bar.rs",
        "foo/a-foo-b.rs",
        "foo/foobar.rs",
        "x/foo/bar.rs",
        "x/foo/_bar.rs",
    ];
    let queries = [
        "'foo'",
        "!'foo'",
        "'foo/bar'",
        "!'foo/bar'",
        "!'foo/'",
        "'bar'",
        "!'bar'",
    ];
    for q in queries {
        verify_soundness(q, &paths);
    }

    let cfg = SearchConfig::default();
    let p_neg_b = FzfQueryCompiler.compile("!'foo'", &cfg);
    let pruner = AutomatonPrefixPruner::new(&p_neg_b);
    let PrefixDecision::Continue(root) = pruner.init_root(b"") else {
        panic!("root should not prune");
    };
    // `foo/` has settled boundaries (BOS and `/`), so `!'foo'` prunes the subtree.
    assert!(matches!(
        pruner.advance_dir(&root, b"foo", b"foo/"),
        PrefixDecision::PruneSubtree
    ));
    // `foobar/` is not a boundary match and `éfoo/` is tainted non-ASCII, so neither prunes.
    assert!(matches!(
        pruner.advance_dir(&root, b"foobar", b"foobar/"),
        PrefixDecision::Continue(_)
    ));
    assert!(matches!(
        pruner.advance_dir(&root, "éfoo".as_bytes(), "éfoo/".as_bytes()),
        PrefixDecision::Continue(_)
    ));
    assert!(!pruner.may_match_file(&root, b"bar_foo"));
    assert!(pruner.may_match_file(&root, b"foobar"));

    // `!'foo/'` must NOT prune `foo/` because a child starting with a letter invalidates the right boundary.
    let p_neg_slash = FzfQueryCompiler.compile("!'foo/'", &cfg);
    let pruner_slash = AutomatonPrefixPruner::new(&p_neg_slash);
    let PrefixDecision::Continue(root_s) = pruner_slash.init_root(b"") else {
        panic!("root should not prune");
    };
    assert!(matches!(
        pruner_slash.advance_dir(&root_s, b"foo", b"foo/"),
        PrefixDecision::Continue(_)
    ));
}
