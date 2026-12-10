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

    // 6. `fzf v0.70.0` Phase 4 `withPos` row-0 walk-left (`s1 < prev_h` and `s1 == prev_h`):
    //    - k = 13: `H0[16] = 17 > H0[17] = 16` -> walks left to col 1 (`/s...`)
    //    - k = 14: `H0[17] = 16 == H0[18] = 16`, `preferMatch = true` -> stops at col 18 (`isrc`)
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
        Some(TermMatch {
            score: 0,
            begin: 0,
            end: 0
        })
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
        .eval_plan(&plan_huge, huge_line.as_bytes(), ScoreScheme::Default, &mut scratch)
        .expect("huge pattern should match without overflow");
    assert!(res_huge.score > i16::MAX as i32);
    let tr_huge = FzfV2Evaluator
        .eval_plan_trace(&plan_huge, huge_line.as_bytes(), ScoreScheme::Default, &mut scratch)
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

    // Multi-byte UTF-8 and Latin diacritic folding (`'é'` spans bytes `7..9`).
    let res_uni = eval("cafe", "src/café_bar", ScoreScheme::Path).unwrap();
    let tr_uni = trace("cafe", "src/café_bar", ScoreScheme::Path).unwrap();
    assert_eq!(tr_uni.score, res_uni.score);
    assert_eq!(tr_uni.begin, res_uni.begin as usize);
    assert_eq!(tr_uni.end, res_uni.end as usize);
    assert_eq!(tr_uni.positions, vec![4, 5, 6, 7]);
    assert_eq!(tr_uni.end, 9);

    // Literal mode disables Latin diacritic normalization.
    let cfg_lit = SearchConfig {
        literal: true,
        case_mode: CaseMode::Ignore,
        ..SearchConfig::default()
    };
    let plan_lit = FzfQueryCompiler.compile("cafe", &cfg_lit);
    assert!(FzfV2Evaluator
        .eval_plan(&plan_lit, "café".as_bytes(), ScoreScheme::Default, &mut scratch)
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
    for scheme in [ScoreScheme::Default, ScoreScheme::Path, ScoreScheme::History] {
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

    for scheme in [ScoreScheme::Default, ScoreScheme::Path, ScoreScheme::History] {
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
