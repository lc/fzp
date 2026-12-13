use super::*;
use crate::domain::{CaseMode, SearchConfig};
use crate::matcher::query::FzfQueryCompiler;
use crate::matcher::scoring::{
    ascii_class_table, bonus_lut, compute_bonus_ascii_into, initial_class,
};
use crate::ports::QueryCompiler;

fn eval(query: &str, text: &str, scheme: ScoreScheme) -> Option<TermMatch> {
    let cfg = SearchConfig {
        scheme,
        ..SearchConfig::default()
    };
    let plan = FzfQueryCompiler.compile(query, &cfg);
    let mut scratch = MatcherScratch::with_capacity(256);
    FzfV2Evaluator.eval_plan(&plan, text.as_bytes(), scheme, &mut scratch)
}

fn trace(query: &str, text: &str, scheme: ScoreScheme) -> Option<MatchTrace> {
    let cfg = SearchConfig {
        scheme,
        ..SearchConfig::default()
    };
    let plan = FzfQueryCompiler.compile(query, &cfg);
    let mut scratch = MatcherScratch::with_capacity(256);
    FzfV2Evaluator.eval_plan_trace(&plan, text.as_bytes(), scheme, &mut scratch)
}

#[test]
fn exact_fzf_v2_scores_and_trace_consistency() {
    // Verified exact scores against `fzf v0.70.0`:
    // 1. "ab" on "aab" == "xab" (36), "aa_b" == "xa_b" (37), "ax_b" (56) > "aa_b" (37).
    let s_aab = eval("ab", "aab", ScoreScheme::Default).unwrap();
    let s_xab = eval("ab", "xab", ScoreScheme::Default).unwrap();
    assert_eq!(s_aab.score, 36);
    assert_eq!(s_xab.score, 36);

    let s_aa_b = eval("ab", "aa_b", ScoreScheme::Default).unwrap();
    let s_xa_b = eval("ab", "xa_b", ScoreScheme::Default).unwrap();
    let s_ax_b = eval("ab", "ax_b", ScoreScheme::Default).unwrap();
    assert_eq!(s_aa_b.score, 37);
    assert_eq!(s_xa_b.score, 37);
    assert_eq!(s_ax_b.score, 56);

    // 2. Gap clamping at 0: 33 x's beats 50 x's, 34 x's ties 50 x's.
    let g33 = eval("ab", &format!("a{}b", "x".repeat(33)), ScoreScheme::Default).unwrap();
    let g34 = eval("ab", &format!("a{}b", "x".repeat(34)), ScoreScheme::Default).unwrap();
    let g50 = eval("ab", &format!("a{}b", "x".repeat(50)), ScoreScheme::Default).unwrap();
    assert!(g33.score > g50.score);
    assert_eq!(g34.score, g50.score);
    assert_eq!(g50.score, 16);

    // 3. Consecutive boundary reset (`xaB_c` beats `xaBc` for `abc`; `x_ab` beats `x_a_b` for `_ab`).
    let s_xabc = eval("abc", "xaBc", ScoreScheme::Default).unwrap();
    let s_xab_c = eval("abc", "xaB_c", ScoreScheme::Default).unwrap();
    assert!(s_xab_c.score > s_xabc.score);

    let s_uab = eval("_ab", "x_ab", ScoreScheme::Default).unwrap();
    let s_ua_b = eval("_ab", "x_a_b", ScoreScheme::Default).unwrap();
    assert!(s_uab.score > s_ua_b.score);

    // 4. Directional equal-score preference (`fzf v0.70.0` `algo.go:599`):
    //    - Default (`forward = true`) picks leftmost `[3..5]`
    //    - Path (`forward = false`) picks rightmost `[6..8]`
    let lm = eval("ab", "xx_ab_ab", ScoreScheme::Default).unwrap();
    assert_eq!((lm.begin, lm.end), (3, 5));
    let lm_tr = trace("ab", "xx_ab_ab", ScoreScheme::Default).unwrap();
    assert_eq!(lm_tr.score, lm.score);
    assert_eq!(lm_tr.begin, lm.begin as usize);
    assert_eq!(lm_tr.end, lm.end as usize);
    assert_eq!(lm_tr.positions, vec![3, 4]);

    let rm = eval("ab", "xx_ab_ab", ScoreScheme::Path).unwrap();
    assert_eq!((rm.begin, rm.end), (6, 8));
    let rm_tr = trace("ab", "xx_ab_ab", ScoreScheme::Path).unwrap();
    assert_eq!(rm_tr.score, rm.score);
    assert_eq!(rm_tr.begin, rm.begin as usize);
    assert_eq!(rm_tr.end, rm.end as usize);
    assert_eq!(rm_tr.positions, vec![6, 7]);

    // 5. Pathname match prefers filename over directory with exact begin.
    let p = eval("foo", "src/foo/bar/foo.rs", ScoreScheme::Path).unwrap();
    assert_eq!((p.begin, p.end), (12, 15));
    let pt = trace("foo", "src/foo/bar/foo.rs", ScoreScheme::Path).unwrap();
    assert_eq!((pt.score, pt.begin, pt.end), (p.score, 12, 15));
    assert_eq!(pt.positions, vec![12, 13, 14]);

    // `fzf v0.70.0` matrix backtrace row-0 walk-left (`s1 < left_h` and `s1 == left_h`):
    // - k = 13: `H0[16] = 17 > H0[17] = 16` -> walks left to col 1 (`/s...`)
    // - k = 14: `H0[17] = 16 == H0[18] = 16`, `preferMatch = true` -> stops at col 18 (`isrc`)
    let k13 = eval("src", "/s1111111111111/isrc", ScoreScheme::Path).unwrap();
    let k13_tr = trace("src", "/s1111111111111/isrc", ScoreScheme::Path).unwrap();
    assert_eq!(k13.score, 56);
    assert_eq!(k13.begin, 1);
    assert_eq!(k13_tr.begin, 1);

    let k14 = eval("src", "/s11111111111111/isrc", ScoreScheme::Path).unwrap();
    let k14_tr = trace("src", "/s11111111111111/isrc", ScoreScheme::Path).unwrap();
    assert_eq!(k14.score, 56);
    assert_eq!(k14.begin, 18);
    assert_eq!(k14_tr.begin, 18);
}

#[test]
fn edge_cases_zero_panics_and_no_overflow() {
    let mut scratch = MatcherScratch::with_capacity(64);
    let cfg = SearchConfig::default();

    let empty_plan = FzfQueryCompiler.compile("", &cfg);
    assert_eq!(
        FzfV2Evaluator.eval_plan(&empty_plan, b"", ScoreScheme::Default, &mut scratch),
        Some(TermMatch::ZERO)
    );
    let plan_a = FzfQueryCompiler.compile("a", &cfg);
    assert_eq!(
        FzfV2Evaluator.eval_plan(&plan_a, b"", ScoreScheme::Default, &mut scratch),
        None
    );

    // Wide window exceeding `u16::MAX` exercises `usize` begin tracking.
    let mut huge_text = vec![b'x'; 70_000];
    huge_text[10] = b'f';
    huge_text[69_990] = b'o';
    huge_text[69_991] = b'o';
    let plan_foo = FzfQueryCompiler.compile("foo", &cfg);
    let res = FzfV2Evaluator
        .eval_plan(&plan_foo, &huge_text, ScoreScheme::Default, &mut scratch)
        .expect("huge text should match");
    assert!(res.score > 0);
    let tr = FzfV2Evaluator
        .eval_plan_trace(&plan_foo, &huge_text, ScoreScheme::Default, &mut scratch)
        .expect("huge text trace should match");
    assert_eq!(tr.score, res.score);
    assert_eq!(tr.positions.len(), 3);

    // Pattern longer than `I16_SAFE_PATTERN_LEN` must fall back to `i32` without overflowing `i16`.
    let huge_pat = "a".repeat(2000);
    let huge_line = format!("_{}_", "a".repeat(2005));
    let plan_huge = FzfQueryCompiler.compile(&huge_pat, &cfg);
    let res_huge = FzfV2Evaluator
        .eval_plan(
            &plan_huge,
            huge_line.as_bytes(),
            ScoreScheme::Default,
            &mut scratch,
        )
        .expect("huge pattern should match without overflow");
    assert!(res_huge.score > i16::MAX as i32);
    let tr_huge = FzfV2Evaluator
        .eval_plan_trace(
            &plan_huge,
            huge_line.as_bytes(),
            ScoreScheme::Default,
            &mut scratch,
        )
        .expect("huge pattern trace should not overflow");
    assert_eq!(tr_huge.score, res_huge.score);
    assert_eq!(tr_huge.positions.len(), 2000);

    // Non-UTF8 raw bytes.
    let raw_bytes: &[u8] = &[0xFF, 0xFE, b'/', b'f', 0x80, b'o', b'o', 0xC3];
    let res_raw = FzfV2Evaluator
        .eval_plan(&plan_foo, raw_bytes, ScoreScheme::Path, &mut scratch)
        .expect("non-UTF8 bytes with ASCII match should not panic");
    let tr_raw = FzfV2Evaluator
        .eval_plan_trace(&plan_foo, raw_bytes, ScoreScheme::Path, &mut scratch)
        .expect("non-UTF8 trace should not panic");
    assert_eq!(tr_raw.score, res_raw.score);
    assert_eq!(tr_raw.positions, vec![3, 5, 6]);

    // Multi-byte UTF-8 and Latin diacritic folding (`'é'` spans bytes `7..9`, rune index `7`).
    let res_uni = eval("cafe", "src/café_bar", ScoreScheme::Path).unwrap();
    let tr_uni = trace("cafe", "src/café_bar", ScoreScheme::Path).unwrap();
    assert_eq!(tr_uni.score, res_uni.score);
    assert_eq!(tr_uni.begin, res_uni.begin as usize);
    assert_eq!(tr_uni.end, res_uni.end as usize);
    assert_eq!((res_uni.begin, res_uni.end), (4, 8));
    assert_eq!(tr_uni.positions, vec![4, 5, 6, 7]);

    // Literal mode disables Latin diacritic normalization.
    let cfg_lit = SearchConfig {
        literal: true,
        case_mode: CaseMode::Ignore,
        ..SearchConfig::default()
    };
    let plan_lit = FzfQueryCompiler.compile("cafe", &cfg_lit);
    assert!(FzfV2Evaluator
        .eval_plan(
            &plan_lit,
            "café".as_bytes(),
            ScoreScheme::Default,
            &mut scratch
        )
        .is_none());
}

#[test]
fn compute_pathname_len_cases() {
    assert_eq!(compute_pathname_len(b""), 0);
    assert_eq!(compute_pathname_len(b"foo.rs"), 6);
    assert_eq!(compute_pathname_len(b"src/foo.rs"), 6);
    assert_eq!(compute_pathname_len(b"a/b/c/"), 0);
    assert_eq!(compute_pathname_len(b"/"), 0);
}

#[test]
fn neon_bonus_precomp_matches_scalar_across_all_three_schemes() {
    let sample = b"  src/matcher:smith_waterman;FzfV2|Evaluator,123_abc/XYZ\t09_test.rs  ";
    for scheme in [
        ScoreScheme::Default,
        ScoreScheme::Path,
        ScoreScheme::History,
    ] {
        let cls_tbl = ascii_class_table(scheme);
        let b_lut = bonus_lut(scheme);
        for sidx in 0..sample.len() {
            for w in 1..=(sample.len() - sidx) {
                let mut got = vec![0i16; w];
                compute_bonus_ascii_into(sample, sidx, w, scheme, &mut got);

                let mut expected = vec![0i16; w];
                let mut pc = if sidx == 0 {
                    initial_class(scheme)
                } else {
                    cls_tbl[sample[sidx - 1] as usize]
                };
                for col in 0..w {
                    let cc = cls_tbl[sample[sidx + col] as usize];
                    expected[col] = b_lut[((pc as usize) << 3) | (cc as usize)];
                    pc = cc;
                }
                assert_eq!(
                    got, expected,
                    "bonus mismatch scheme={scheme:?} sidx={sidx} w={w}"
                );
            }
        }
    }
}

#[test]
fn multiclause_two_phase_matches_trace_across_all_schemes() {
    let corpus = [
        "src/main.rs",
        "src/test/main.rs",
        "src/café/résumé.rs",
        "café/test/foo.py",
        "alpha/beta/gamma.txt",
        "  leading/src/foo.rs  ",
        "Cargo.toml",
        "src/a_b_c_d_e_i_o.rs",
        "vendor/src/main.rs",
        "foo:bar;baz|qux,src/main.rs",
        "UPPER/Case/Main.RS",
        "",
        "   ",
        "x/y/z.py",
    ];
    let queries = [
        "src .rs !test",
        "src .rs | .py !test",
        ".py | .rs src !test",
        "!test | src .rs",
        "src !test | !vendor",
        "!test !vendor",
        "^src .rs$ !test",
        "^Cargo.toml$ | .rs$",
        "a e i o",
        "a b c !d",
        "cafe .rs !test",
        "src main rs !test !vendor",
        "!'test src .rs",
        "UPPER .rs",
        "'main' !'test'",
        "foo !foo",
        "!foo foo",
        "eeeeq",
        "aaaaq",
        "qaaaa",
        "Cargo.toml",
        // More than 16 clauses exercises the heap-ordered evaluation path.
        "a b c d e f g h i j k l m n o p q r",
    ];
    let mut sc1 = MatcherScratch::with_capacity(256);
    let mut sc2 = MatcherScratch::with_capacity(256);
    let mut sc3 = MatcherScratch::with_capacity(256);

    for scheme in [
        ScoreScheme::Default,
        ScoreScheme::Path,
        ScoreScheme::History,
    ] {
        let cfg = SearchConfig {
            scheme,
            ..SearchConfig::default()
        };
        for q in queries {
            let plan = FzfQueryCompiler.compile(q, &cfg);
            for line in corpus {
                let b = line.as_bytes();
                let is_ascii = simd::is_all_ascii(b);
                let r_trace = FzfV2Evaluator.eval_plan_trace(&plan, b, scheme, &mut sc1);
                let r_full =
                    FzfV2Evaluator.eval_plan_hint(&plan, b, scheme, is_ascii, true, &mut sc2);
                let r_score_only =
                    FzfV2Evaluator.eval_plan_hint(&plan, b, scheme, is_ascii, false, &mut sc3);
                match (r_trace, r_full, r_score_only) {
                    (None, None, None) => {}
                    (Some(tr), Some(full), Some(so)) => {
                        assert_eq!(
                            (full.score, full.begin as usize, full.end as usize),
                            (tr.score, tr.begin, tr.end),
                            "span/score mismatch q={q:?} line={line:?} scheme={scheme:?}"
                        );
                        assert_eq!(
                            so.score, tr.score,
                            "score_only mismatch q={q:?} line={line:?} scheme={scheme:?}"
                        );
                    }
                    other => panic!(
                        "presence mismatch q={q:?} line={line:?} scheme={scheme:?}: {other:?}"
                    ),
                }
            }
        }
    }
}

#[test]
fn vertical_tab_whitespace_anchored_matching_ascii_and_unicode() {
    for text in ["\x0ba", "\x0ba\x0b", "\x0bá", "\x0bá\x0b"] {
        assert!(
            eval("^a", text, ScoreScheme::Default).is_some(),
            "^a on {text:?}"
        );
        assert!(
            eval("a$", text, ScoreScheme::Default).is_some(),
            "a$ on {text:?}"
        );
        assert!(
            eval("^a$", text, ScoreScheme::Default).is_some(),
            "^a$ on {text:?}"
        );
        assert!(
            eval("!^a", text, ScoreScheme::Default).is_none(),
            "!^a on {text:?}"
        );
        assert!(
            eval("!a$", text, ScoreScheme::Default).is_none(),
            "!a$ on {text:?}"
        );
        assert!(
            eval("!^a$", text, ScoreScheme::Default).is_none(),
            "!^a$ on {text:?}"
        );
    }
    assert!(eval("^a", "\x0baé", ScoreScheme::Default).is_some());
    assert!(eval("a$", "éa\x0b", ScoreScheme::Default).is_some());
    assert!(eval("^aé$", "\x0baé\x0b", ScoreScheme::Default).is_some());

    // Pattern starting with `\x0b` disables leading-whitespace trimming.
    assert!(eval("^\x0ba", "\x0ba", ScoreScheme::Default).is_some());
    assert!(eval("^\x0ba", " \x0ba", ScoreScheme::Default).is_none());
    assert!(eval("!\x0b", "a", ScoreScheme::Default).is_some());
    assert!(eval("!^\x0bfoo", " \x0bfoo/café.rs", ScoreScheme::Path).is_some());
}

#[test]
fn exact_match_direction_and_naive_scoring_parity() {
    // Directional tie-break: Default (`forward=true`) picks leftmost, Path (`forward=false`) picks rightmost.
    let fwd = eval("'ab", "xx_ab_ab", ScoreScheme::Default).unwrap();
    let fwd_tr = trace("'ab", "xx_ab_ab", ScoreScheme::Default).unwrap();
    assert_eq!((fwd.begin, fwd.end), (3, 5));
    assert_eq!(fwd_tr.positions, vec![3, 4]);

    let rev = eval("'ab", "xx_ab_ab", ScoreScheme::Path).unwrap();
    let rev_tr = trace("'ab", "xx_ab_ab", ScoreScheme::Path).unwrap();
    assert_eq!((rev.begin, rev.end), (6, 8));
    assert_eq!(rev_tr.positions, vec![6, 7]);

    // Same directional tie-break on Unicode text (rune spans vs byte trace positions).
    let u_fwd = eval("'ab", "éé_ab_ab", ScoreScheme::Default).unwrap();
    let u_fwd_tr = trace("'ab", "éé_ab_ab", ScoreScheme::Default).unwrap();
    assert_eq!((u_fwd.begin, u_fwd.end), (3, 5));
    assert_eq!(u_fwd_tr.positions, vec![5, 6]);

    let u_rev = eval("'ab", "éé_ab_ab", ScoreScheme::Path).unwrap();
    let u_rev_tr = trace("'ab", "éé_ab_ab", ScoreScheme::Path).unwrap();
    assert_eq!((u_rev.begin, u_rev.end), (6, 8));
    assert_eq!(u_rev_tr.positions, vec![8, 9]);

    // `fzf 0.70.0` `ExactMatchNaive` selects by first-char bonus (breaking at `>= BONUS_BOUNDARY`)
    // and then scores the winning span: on `"xab xaB"`, both occurrences have first-char bonus 0,
    // so `forward=true` chooses `"ab"` (score 36 == `"xab"`) and `forward=false` chooses `"aB"` (score 39).
    let s_xab = eval("'ab", "xab", ScoreScheme::Default).unwrap();
    let s_xab_upper = eval("'ab", "xaB", ScoreScheme::Default).unwrap();
    let s_both_fwd = eval("'ab", "xab xaB", ScoreScheme::Default).unwrap();
    assert_eq!(s_xab.score, 36);
    assert_eq!(s_xab_upper.score, 39);
    assert_eq!(s_both_fwd.score, 36);
    assert_eq!((s_both_fwd.begin, s_both_fwd.end), (1, 3));

    let s_both_rev = eval("'ab", "xab xaB", ScoreScheme::Path).unwrap();
    assert_eq!(s_both_rev.score, 39);
    assert_eq!((s_both_rev.begin, s_both_rev.end), (5, 7));

    // Early stop at first occurrence reaching `BONUS_BOUNDARY` (8).
    let s_early = eval("'ab", "x_ab ab", ScoreScheme::Default).unwrap();
    assert_eq!(s_early.score, 56);
    assert_eq!((s_early.begin, s_early.end), (2, 4));

    // Overlapping occurrences with higher first-char bonus are discovered (`xa_a_a` finds `_a_a`).
    let s_overlap = eval("'a_a", "xa_a_a", ScoreScheme::Default).unwrap();
    let s_ref = eval("'a_a", "x_a_a", ScoreScheme::Default).unwrap();
    assert_eq!(s_overlap.score, s_ref.score);
    assert_eq!((s_overlap.begin, s_overlap.end), (3, 6));
}

#[test]
fn equal_match_constant_scoring_parity() {
    for scheme in [
        ScoreScheme::Default,
        ScoreScheme::Path,
        ScoreScheme::History,
    ] {
        let dot = eval("^.bc$ | ^abc$", ".bc", scheme).unwrap();
        let alpha = eval("^.bc$ | ^abc$", "abc", scheme).unwrap();
        let expected = match scheme {
            ScoreScheme::Default => 88,
            ScoreScheme::Path | ScoreScheme::History => 80,
        };
        assert_eq!(dot.score, expected, "scheme={scheme:?}");
        assert_eq!(alpha.score, expected, "scheme={scheme:?}");

        let u_dot = eval("^.bé$ | ^abé$", ".bé", scheme).unwrap();
        let u_alpha = eval("^.bé$ | ^abé$", "abé", scheme).unwrap();
        assert_eq!(u_dot.score, expected, "unicode scheme={scheme:?}");
        assert_eq!(u_alpha.score, expected, "unicode scheme={scheme:?}");
    }
}

#[test]
fn pipe_edge_cases_end_to_end_matching() {
    assert!(eval("| |", "|", ScoreScheme::Default).is_some());
    assert!(eval("| |", "a|b", ScoreScheme::Default).is_some());
    assert!(eval("| |", "abc", ScoreScheme::Default).is_none());

    assert!(eval("| foo", "| foo", ScoreScheme::Default).is_some());
    assert!(eval("| foo", "foo |", ScoreScheme::Default).is_some());
    assert!(eval("| foo", "foo", ScoreScheme::Default).is_none());
    assert!(eval("| foo", "|", ScoreScheme::Default).is_none());

    assert!(eval("foo | | bar", "| bar", ScoreScheme::Default).is_some());
    assert!(eval("foo | | bar", "foo bar", ScoreScheme::Default).is_some());
    assert!(eval("foo | | bar", "foo", ScoreScheme::Default).is_none());
    assert!(eval("foo | | bar", "bar", ScoreScheme::Default).is_none());

    assert!(eval("foo | ! bar", "foo", ScoreScheme::Default).is_some());
    assert!(eval("foo | ! bar", "bar", ScoreScheme::Default).is_some());
    assert!(eval("foo | ! bar", "baz", ScoreScheme::Default).is_none());
}

#[test]
fn exact_boundary_matching_direction_and_fzf_scores() {
    let should_match = [
        "foo",
        "foo bar",
        "bar foo",
        "bar_foo",
        "foo_bar",
        "a-foo-b",
        "a/foo/b",
        "café foo",
        "foo café",
    ];
    let should_reject = [
        "foobar",
        "barfoo",
        "barfoobar",
        "foo1",
        "1foo",
        "fooBar",
        "barFoo",
        "fooé",
        "éfoo",
    ];

    for text in should_match {
        assert!(
            eval("'foo'", text, ScoreScheme::Default).is_some(),
            "'foo' on {text:?}"
        );
        assert!(
            eval("!'foo'", text, ScoreScheme::Default).is_none(),
            "!'foo' on {text:?}"
        );
    }
    for text in should_reject {
        assert!(
            eval("'foo'", text, ScoreScheme::Default).is_none(),
            "'foo' on {text:?}"
        );
        assert!(
            eval("!'foo'", text, ScoreScheme::Default).is_some(),
            "!'foo' on {text:?}"
        );
    }

    // Direction parity on ASCII and Unicode.
    let b_fwd = eval("'ab'", "xx_ab_ab", ScoreScheme::Default).unwrap();
    assert_eq!((b_fwd.begin, b_fwd.end), (3, 5));
    let b_rev = eval("'ab'", "xx_ab_ab", ScoreScheme::Path).unwrap();
    assert_eq!((b_rev.begin, b_rev.end), (6, 8));

    let ub_fwd = eval("'ab'", "éé_ab_ab", ScoreScheme::Default).unwrap();
    assert_eq!((ub_fwd.begin, ub_fwd.end), (3, 5));
    let ub_rev = eval("'ab'", "éé_ab_ab", ScoreScheme::Path).unwrap();
    assert_eq!((ub_rev.begin, ub_rev.end), (6, 8));

    // Verified exact `fzf 0.70.0` `ExactMatchBoundary` scores across schemes.
    assert_eq!(eval("'ab'", "ab", ScoreScheme::Default).unwrap().score, 72);
    assert_eq!(
        eval("'ab'", "x/ab", ScoreScheme::Default).unwrap().score,
        71
    );
    assert_eq!(
        eval("'ab'", "x!ab", ScoreScheme::Default).unwrap().score,
        70
    );
    assert_eq!(
        eval("'ab'", "ab_x", ScoreScheme::Default).unwrap().score,
        69
    );
    assert_eq!(
        eval("'ab'", "x_ab", ScoreScheme::Default).unwrap().score,
        68
    );
    assert_eq!(
        eval("'ab'", "x_ab_x", ScoreScheme::Default).unwrap().score,
        67
    );

    assert_eq!(eval("'ab'", "x/ab", ScoreScheme::Path).unwrap().score, 65);
    assert_eq!(eval("'ab'", "ab", ScoreScheme::Path).unwrap().score, 64);
    assert_eq!(eval("'ab'", "ab_x", ScoreScheme::Path).unwrap().score, 63);
    assert_eq!(eval("'ab'", "x_ab", ScoreScheme::Path).unwrap().score, 62);
    assert_eq!(eval("'ab'", "x_ab_x", ScoreScheme::Path).unwrap().score, 61);

    assert_eq!(eval("'ab'", "ab", ScoreScheme::History).unwrap().score, 64);
    assert_eq!(
        eval("'ab'", "ab_x", ScoreScheme::History).unwrap().score,
        63
    );
    assert_eq!(
        eval("'ab'", "x_ab", ScoreScheme::History).unwrap().score,
        62
    );
    assert_eq!(
        eval("'ab'", "x_ab_x", ScoreScheme::History).unwrap().score,
        61
    );
}

#[test]
fn asymmetric_unicode_normalization_and_extended_latin() {
    let mut scratch = MatcherScratch::with_capacity(64);
    let eval_cfg = |query: &str, text: &str, cfg: &SearchConfig, scratch: &mut MatcherScratch| {
        let plan = FzfQueryCompiler.compile(query, cfg);
        FzfV2Evaluator.eval_plan(&plan, text.as_bytes(), cfg.scheme, scratch)
    };
    let default_cfg = SearchConfig::default();
    let literal_cfg = SearchConfig {
        literal: true,
        ..SearchConfig::default()
    };

    // 1. ASCII `a` (CI) matches `a`, `A`, `á`, `Á`.
    for text in ["a", "A", "á", "Á"] {
        assert!(eval_cfg("a", text, &default_cfg, &mut scratch).is_some());
    }
    // 2. Accented `á` (CI) matches `á` and `Á`, rejects `a` and `à`.
    assert!(eval_cfg("á", "á", &default_cfg, &mut scratch).is_some());
    assert!(eval_cfg("á", "Á", &default_cfg, &mut scratch).is_some());
    assert!(eval_cfg("á", "a", &default_cfg, &mut scratch).is_none());
    assert!(eval_cfg("á", "à", &default_cfg, &mut scratch).is_none());

    // 3. Uppercase `Á` (smart-case CS) matches only `Á`, rejects `á`, `A`, `a`.
    assert!(eval_cfg("Á", "Á", &default_cfg, &mut scratch).is_some());
    assert!(eval_cfg("Á", "á", &default_cfg, &mut scratch).is_none());
    assert!(eval_cfg("Á", "A", &default_cfg, &mut scratch).is_none());

    // 4. Uppercase `A` (smart-case CS) matches `A` and `Á`, rejects `a` and `á`.
    assert!(eval_cfg("A", "A", &default_cfg, &mut scratch).is_some());
    assert!(eval_cfg("A", "Á", &default_cfg, &mut scratch).is_some());
    assert!(eval_cfg("A", "a", &default_cfg, &mut scratch).is_none());
    assert!(eval_cfg("A", "á", &default_cfg, &mut scratch).is_none());

    // 5. `--literal` disables accent folding while preserving case folding.
    assert!(eval_cfg("a", "a", &literal_cfg, &mut scratch).is_some());
    assert!(eval_cfg("a", "A", &literal_cfg, &mut scratch).is_some());
    assert!(eval_cfg("a", "á", &literal_cfg, &mut scratch).is_none());
    assert!(eval_cfg("á", "Á", &literal_cfg, &mut scratch).is_some());
    assert!(eval_cfg("ka", "Ka", &literal_cfg, &mut scratch).is_some());

    // 6. Mixed ASCII + accented pattern applies asymmetry per character.
    assert!(eval_cfg("aé", "áé", &default_cfg, &mut scratch).is_some());
    assert!(eval_cfg("aé", "ÁÉ", &default_cfg, &mut scratch).is_some());
    assert!(eval_cfg("aé", "áe", &default_cfg, &mut scratch).is_none());
    assert!(eval_cfg("'á", "a", &default_cfg, &mut scratch).is_none());
    assert!(eval_cfg("^á", "a", &default_cfg, &mut scratch).is_none());
    assert!(eval_cfg("'á'", "á", &default_cfg, &mut scratch).is_some());
    assert!(eval_cfg("'á'", "a", &default_cfg, &mut scratch).is_none());

    // 7. Extended Latin-B & Latin Extended Additional: Romanian, Vietnamese, Pinyin, and unmapped Ð/ð.
    assert!(eval_cfg("bucuresti", "București", &default_cfg, &mut scratch).is_some());
    assert!(eval_cfg("'bucuresti'", "București", &default_cfg, &mut scratch).is_some());
    assert!(eval_cfg("^bucuresti$", "București", &default_cfg, &mut scratch).is_some());
    assert!(eval_cfg("viet nam", "Việt Nam", &default_cfg, &mut scratch).is_some());
    assert!(eval_cfg("'viet'", "Việt Nam", &default_cfg, &mut scratch).is_some());
    assert!(eval_cfg("nam$", "Việt Nam", &default_cfg, &mut scratch).is_some());
    assert!(eval_cfg("ao", "ǎǒ", &default_cfg, &mut scratch).is_some());
    assert!(eval_cfg("d", "Ðð", &default_cfg, &mut scratch).is_none());
}

#[test]
fn unicode_fuzzy_window_preserves_left_context_before_case_folding() {
    for (text, scheme, expected) in [
        ("éab", ScoreScheme::Default, 36),
        ("éAb", ScoreScheme::Default, 53),
        ("é/áb", ScoreScheme::Path, 59),
        ("é/áb", ScoreScheme::History, 56),
    ] {
        let scored = eval("ab", text, scheme).unwrap();
        let traced = trace("ab", text, scheme).unwrap();
        assert_eq!(scored.score, expected, "{text:?} {scheme:?}");
        assert_eq!(traced.score, expected, "{text:?} {scheme:?}");
    }
}

#[test]
fn unicode_fuzzy_reused_scratch_tracks_lossy_runes_and_original_offsets() {
    let cfg = SearchConfig::default();
    let plan = FzfQueryCompiler.compile("ab", &cfg);
    let mut scratch = MatcherScratch::default();
    // The invalid sequences before A and B each consume two bytes but add only one rune.
    let malformed = b"\xe2\x82/A\xf0\x9fB\xc3";
    for (text, positions) in [
        ("é/Á_B".as_bytes(), [3, 6]),
        (malformed.as_slice(), [3, 6]),
        ("🙂/A_B".as_bytes(), [5, 7]),
    ] {
        assert!(FzfV2Evaluator
            .eval_plan(&plan, "áx".as_bytes(), cfg.scheme, &mut scratch)
            .is_none());
        let scored = FzfV2Evaluator
            .eval_plan(&plan, text, cfg.scheme, &mut scratch)
            .unwrap();
        let traced = FzfV2Evaluator
            .eval_plan_trace(&plan, text, cfg.scheme, &mut scratch)
            .unwrap();
        assert_eq!((scored.begin, scored.end), (2, 5));
        assert_eq!((traced.begin, traced.end), (2, 5));
        assert_eq!(traced.positions, positions);
        assert_eq!(scored.score, traced.score);
    }
}

#[test]
fn unicode_term_match_uses_rune_indices_while_trace_positions_use_byte_offsets() {
    // Single-char fuzzy: `"éa"` has `'a'` at rune 1 (byte 2), strictly earlier than `"xxa"` (rune 2).
    let tm_uni = eval("a", "éa", ScoreScheme::Default).unwrap();
    let tr_uni = trace("a", "éa", ScoreScheme::Default).unwrap();
    let tm_asc = eval("a", "xxa", ScoreScheme::Default).unwrap();
    assert_eq!((tm_uni.begin, tm_uni.end), (1, 2));
    assert_eq!((tm_asc.begin, tm_asc.end), (2, 3));
    assert!(tm_uni.begin < tm_asc.begin);
    assert_eq!(tr_uni.positions, vec![2]);

    // Multi-char fuzzy, exact, boundary, prefix, suffix, equal, and multi-term aggregation.
    let fz = eval("ab", "é_a_b", ScoreScheme::Default).unwrap();
    let fz_tr = trace("ab", "é_a_b", ScoreScheme::Default).unwrap();
    assert_eq!((fz.begin, fz.end), (2, 5));
    assert_eq!(fz_tr.positions, vec![3, 5]);

    let ex = eval("'ab", "é_ab", ScoreScheme::Default).unwrap();
    let ex_tr = trace("'ab", "é_ab", ScoreScheme::Default).unwrap();
    assert_eq!((ex.begin, ex.end), (2, 4));
    assert_eq!(ex_tr.positions, vec![3, 4]);

    let eb = eval("'ab'", "é_ab_é", ScoreScheme::Default).unwrap();
    let eb_tr = trace("'ab'", "é_ab_é", ScoreScheme::Default).unwrap();
    assert_eq!((eb.begin, eb.end), (2, 4));
    assert_eq!(eb_tr.positions, vec![3, 4]);

    let pf = eval("^éa", "éab", ScoreScheme::Default).unwrap();
    let pf_tr = trace("^éa", "éab", ScoreScheme::Default).unwrap();
    assert_eq!((pf.begin, pf.end), (0, 2));
    assert_eq!(pf_tr.positions, vec![0, 2]);

    let sf = eval("ab$", "éab", ScoreScheme::Default).unwrap();
    let sf_tr = trace("ab$", "éab", ScoreScheme::Default).unwrap();
    assert_eq!((sf.begin, sf.end), (1, 3));
    assert_eq!(sf_tr.positions, vec![2, 3]);

    let eq = eval("^éab$", "éab", ScoreScheme::Default).unwrap();
    let eq_tr = trace("^éab$", "éab", ScoreScheme::Default).unwrap();
    assert_eq!((eq.begin, eq.end), (0, 3));
    assert_eq!(eq_tr.positions, vec![0, 2, 3]);

    let multi = eval("é b", "é_a_b", ScoreScheme::Default).unwrap();
    let multi_tr = trace("é b", "é_a_b", ScoreScheme::Default).unwrap();
    assert_eq!((multi.begin, multi.min_end, multi.end), (0, 1, 5));
    assert_eq!(multi_tr.positions, vec![0, 5]);
}

#[test]
fn multi_term_tracks_distinct_begin_min_end_and_max_end() {
    let a = eval("'fooooo 'bar", "fooooo xx bar x", ScoreScheme::Default).unwrap();
    assert_eq!((a.begin, a.min_end, a.end), (0, 6, 13));

    let b = eval("'fooooo 'bar", "x bar xx fooooo", ScoreScheme::Default).unwrap();
    assert_eq!((b.begin, b.min_end, b.end), (2, 5, 15));
    assert!(b.min_end < a.min_end);
    assert!(a.begin < b.begin);
    assert!(a.end < b.end);

    // Pure-negation plans zero all span metrics including `min_end`.
    let neg = eval("!zzz !yyy", "hello world", ScoreScheme::Default).unwrap();
    assert_eq!(neg, TermMatch::ZERO);

    // Score-only `eval_plan_hint(..., needs_span=false)` zeroes `begin`, `min_end`, and `end`.
    let plan = FzfQueryCompiler.compile("'fooooo 'bar", &SearchConfig::default());
    let mut scratch = MatcherScratch::with_capacity(64);
    let so = FzfV2Evaluator
        .eval_plan_hint(
            &plan,
            b"fooooo xx bar x",
            ScoreScheme::Default,
            true,
            false,
            &mut scratch,
        )
        .unwrap();
    assert_eq!(so.score, a.score);
    assert_eq!((so.begin, so.min_end, so.end), (0, 0, 0));
}
