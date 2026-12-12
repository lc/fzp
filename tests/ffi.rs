use std::ptr;

use fzp::domain::{ScoreScheme, SearchConfig};
use fzp::ffi::{
    fzp_context_free, fzp_context_new, fzp_options_default, fzp_plan_compile, fzp_plan_free,
    fzp_plan_positions, fzp_plan_score, FzpContext, FzpOptions, FzpPlan, FZP_CASE_IGNORE,
    FZP_CASE_RESPECT, FZP_CASE_SMART, FZP_ERR_INVALID_ARG, FZP_NO_MATCH, FZP_SCHEME_DEFAULT,
    FZP_SCHEME_HISTORY, FZP_SCHEME_PATH,
};
use fzp::matcher::{FzfQueryCompiler, FzfV2Evaluator};
use fzp::ports::{MatcherScratch, PlanEvaluator, QueryCompiler};

struct ContextGuard(*mut FzpContext);

impl ContextGuard {
    fn new() -> Self {
        let ptr = fzp_context_new();
        assert!(!ptr.is_null());
        Self(ptr)
    }

    fn as_ptr(&self) -> *mut FzpContext {
        self.0
    }
}

impl Drop for ContextGuard {
    fn drop(&mut self) {
        // SAFETY: `self.0` was allocated by `fzp_context_new` and is freed exactly once here.
        unsafe { fzp_context_free(self.0) };
    }
}

struct PlanGuard(*mut FzpPlan);

impl PlanGuard {
    fn compile(ctx: &ContextGuard, query: &str, opts: Option<&FzpOptions>) -> Self {
        let opts_ptr = opts.map_or(ptr::null(), |o| o as *const FzpOptions);
        // SAFETY: `ctx.as_ptr()` is live, `query` bytes are readable for `query.len()`, and
        // `opts_ptr` is either null or points to a live `FzpOptions`.
        let ptr = unsafe { fzp_plan_compile(ctx.as_ptr(), query.as_ptr(), query.len(), opts_ptr) };
        assert!(!ptr.is_null(), "failed to compile query: {query:?}");
        Self(ptr)
    }

    fn as_ptr(&self) -> *const FzpPlan {
        self.0
    }
}

impl Drop for PlanGuard {
    fn drop(&mut self) {
        // SAFETY: `self.0` was allocated by `fzp_plan_compile` and is freed exactly once here.
        unsafe { fzp_plan_free(self.0) };
    }
}

fn score(ctx: &ContextGuard, plan: &PlanGuard, text: &[u8]) -> i32 {
    // SAFETY: Both handles are live and exclusively used by this single-threaded test; `text` is
    // readable for `text.len()` bytes.
    unsafe { fzp_plan_score(ctx.as_ptr(), plan.as_ptr(), text.as_ptr(), text.len()) }
}

fn positions(ctx: &ContextGuard, plan: &PlanGuard, text: &[u8]) -> (i32, Option<i32>, Vec<u32>) {
    let mut buf = vec![0u32; text.len().max(1)];
    let mut out_score = i32::MIN;
    // SAFETY: Handles are live, `text` is readable, and `buf` and `out_score` are disjoint and
    // writable for the call duration.
    let count = unsafe {
        fzp_plan_positions(
            ctx.as_ptr(),
            plan.as_ptr(),
            text.as_ptr(),
            text.len(),
            buf.as_mut_ptr(),
            buf.len(),
            &mut out_score,
        )
    };
    if count >= 0 {
        buf.truncate((count as usize).min(buf.len()));
        (count, Some(out_score), buf)
    } else {
        buf.clear();
        (count, None, buf)
    }
}

#[test]
fn options_default_matches_expected_discriminants() {
    let opts = fzp_options_default();
    assert_eq!(opts.scheme, FZP_SCHEME_DEFAULT);
    assert_eq!(opts.case_mode, FZP_CASE_SMART);
    assert_eq!(opts.extended, 1);
    assert_eq!(opts.exact_default, 0);
    assert_eq!(opts.literal, 0);
}

#[test]
fn ffi_matches_rust_evaluator_parity_for_scores_and_positions() {
    let ctx = ContextGuard::new();
    let compiler = FzfQueryCompiler;
    let evaluator = FzfV2Evaluator;
    let mut scratch = MatcherScratch::with_capacity(256);

    let queries = [
        "",
        "main",
        "src/main.rs",
        "'exact",
        "'word'",
        "^src/",
        ".rs$",
        "^src/main.rs$",
        "!test",
        "!'xyz",
        "alpha | beta",
        "src main !test",
        "hello\\ world",
        "Main",
    ];
    let candidates = [
        "",
        "src/main.rs",
        "src/Main.rs",
        "src/sub/main.rs",
        "tests/main_test.rs",
        "alpha_file.txt",
        "beta_file.txt",
        "gamma_file.txt",
        "exact_word_here",
        "prefix word suffix",
        "hello world.txt",
        "src/main_xyz.rs",
    ];

    for &(scheme_ffi, scheme_rust) in &[
        (FZP_SCHEME_DEFAULT, ScoreScheme::Default),
        (FZP_SCHEME_PATH, ScoreScheme::Path),
        (FZP_SCHEME_HISTORY, ScoreScheme::History),
    ] {
        let opts = FzpOptions {
            scheme: scheme_ffi,
            ..fzp_options_default()
        };
        let cfg = SearchConfig {
            scheme: scheme_rust,
            ..SearchConfig::default()
        };

        for query in queries {
            let plan_ffi = PlanGuard::compile(&ctx, query, Some(&opts));
            let plan_rust = compiler.compile(query, &cfg);

            for cand in candidates {
                let expected_score = evaluator
                    .eval_plan(&plan_rust, cand.as_bytes(), scheme_rust, &mut scratch)
                    .map_or(FZP_NO_MATCH, |tm| tm.score);
                assert_eq!(
                    score(&ctx, &plan_ffi, cand.as_bytes()),
                    expected_score,
                    "score mismatch for scheme={scheme_rust:?} query={query:?} cand={cand:?}"
                );

                let expected_trace = evaluator.eval_plan_trace(
                    &plan_rust,
                    cand.as_bytes(),
                    scheme_rust,
                    &mut scratch,
                );
                let (cnt, got_score, got_pos) = positions(&ctx, &plan_ffi, cand.as_bytes());
                match expected_trace {
                    None => {
                        assert_eq!(cnt, FZP_NO_MATCH);
                        assert_eq!(got_score, None);
                    }
                    Some(trace) => {
                        let exp_pos: Vec<u32> = trace.positions.iter().map(|&p| p as u32).collect();
                        assert_eq!(cnt, exp_pos.len() as i32);
                        assert_eq!(got_score, Some(trace.score));
                        assert_eq!(got_pos, exp_pos);
                    }
                }
            }
        }
    }
}

#[test]
fn extended_syntax_and_pure_negation_semantics() {
    let ctx = ContextGuard::new();

    // Pure negation returns score == 0 (a valid match, not FZP_NO_MATCH) and 0 highlight positions.
    let neg_plan = PlanGuard::compile(&ctx, "!test", None);
    assert_eq!(score(&ctx, &neg_plan, b"src/main.rs"), 0);
    assert_eq!(score(&ctx, &neg_plan, b"tests/ffi.rs"), FZP_NO_MATCH);

    let (cnt, out_score, pos) = positions(&ctx, &neg_plan, b"src/main.rs");
    assert_eq!(cnt, 0);
    assert_eq!(out_score, Some(0));
    assert!(pos.is_empty());

    // Exact, prefix, suffix, OR, and AND clauses.
    let exact_plan = PlanGuard::compile(&ctx, "'main", None);
    assert!(score(&ctx, &exact_plan, b"src/main.rs") > 0);
    assert_eq!(score(&ctx, &exact_plan, b"src/m_a_i_n.rs"), FZP_NO_MATCH);

    let prefix_plan = PlanGuard::compile(&ctx, "^src/", None);
    assert!(score(&ctx, &prefix_plan, b"src/lib.rs") > 0);
    assert_eq!(score(&ctx, &prefix_plan, b"a/src/lib.rs"), FZP_NO_MATCH);

    let suffix_plan = PlanGuard::compile(&ctx, ".lua$", None);
    assert!(score(&ctx, &suffix_plan, b"init.lua") > 0);
    assert_eq!(score(&ctx, &suffix_plan, b"init.lua.bak"), FZP_NO_MATCH);

    let or_plan = PlanGuard::compile(&ctx, "^src/ | .lua$", None);
    assert!(score(&ctx, &or_plan, b"src/ffi.rs") > 0);
    assert!(score(&ctx, &or_plan, b"after/plugin/telescope.lua") > 0);
    assert_eq!(score(&ctx, &or_plan, b"README.md"), FZP_NO_MATCH);

    let and_plan = PlanGuard::compile(&ctx, "src rs$ !test", None);
    assert!(score(&ctx, &and_plan, b"src/ffi.rs") > 0);
    assert_eq!(score(&ctx, &and_plan, b"src/ffi_test.rs"), FZP_NO_MATCH);
    assert_eq!(score(&ctx, &and_plan, b"src/ffi.lua"), FZP_NO_MATCH);
}

#[test]
fn case_modes_and_option_flags() {
    let ctx = ContextGuard::new();

    // Smart case: lowercase query matches both cases; uppercase query requires exact case.
    let smart_lower = PlanGuard::compile(&ctx, "cargo", None);
    assert!(score(&ctx, &smart_lower, b"Cargo.toml") > 0);
    let smart_upper = PlanGuard::compile(&ctx, "Cargo", None);
    assert!(score(&ctx, &smart_upper, b"Cargo.toml") > 0);
    assert_eq!(score(&ctx, &smart_upper, b"cargo.toml"), FZP_NO_MATCH);

    // Ignore case matches even with uppercase query characters.
    let ignore_opts = FzpOptions {
        case_mode: FZP_CASE_IGNORE,
        ..fzp_options_default()
    };
    let ignore_plan = PlanGuard::compile(&ctx, "Cargo", Some(&ignore_opts));
    assert!(score(&ctx, &ignore_plan, b"cargo.toml") > 0);

    // Respect case rejects case mismatches even on lowercase queries.
    let respect_opts = FzpOptions {
        case_mode: FZP_CASE_RESPECT,
        ..fzp_options_default()
    };
    let respect_plan = PlanGuard::compile(&ctx, "cargo", Some(&respect_opts));
    assert_eq!(score(&ctx, &respect_plan, b"Cargo.toml"), FZP_NO_MATCH);
    assert!(score(&ctx, &respect_plan, b"cargo.toml") > 0);

    // Disabling extended mode treats `!foo` literally instead of as negation.
    let non_ext_opts = FzpOptions {
        extended: 0,
        ..fzp_options_default()
    };
    let non_ext_plan = PlanGuard::compile(&ctx, "!foo", Some(&non_ext_opts));
    assert_eq!(score(&ctx, &non_ext_plan, b"bar"), FZP_NO_MATCH);
    assert!(score(&ctx, &non_ext_plan, b"prefix_!foo_suffix") > 0);

    // `exact_default = 1` switches plain terms to exact substring matching.
    let exact_opts = FzpOptions {
        exact_default: 1,
        ..fzp_options_default()
    };
    let exact_plan = PlanGuard::compile(&ctx, "abc", Some(&exact_opts));
    assert!(score(&ctx, &exact_plan, b"xxabcxx") > 0);
    assert_eq!(score(&ctx, &exact_plan, b"a_b_c"), FZP_NO_MATCH);

    // `literal = 0` folds Latin diacritics; `literal = 1` requires exact accent match.
    let fold_plan = PlanGuard::compile(&ctx, "cafe", None);
    assert!(score(&ctx, &fold_plan, "café.txt".as_bytes()) > 0);

    let literal_opts = FzpOptions {
        literal: 1,
        ..fzp_options_default()
    };
    let literal_plan = PlanGuard::compile(&ctx, "cafe", Some(&literal_opts));
    assert_eq!(
        score(&ctx, &literal_plan, "café.txt".as_bytes()),
        FZP_NO_MATCH
    );
}

#[test]
fn path_scheme_vs_default_scheme_scoring_and_highlight_direction() {
    let ctx = ContextGuard::new();
    let default_opts = FzpOptions {
        scheme: FZP_SCHEME_DEFAULT,
        ..fzp_options_default()
    };
    let path_opts = FzpOptions {
        scheme: FZP_SCHEME_PATH,
        ..fzp_options_default()
    };

    let plan_default = PlanGuard::compile(&ctx, "bar", Some(&default_opts));
    let plan_path = PlanGuard::compile(&ctx, "bar", Some(&path_opts));

    // Under Default, whitespace boundary (10) beats `/` delimiter (9); under Path, `/` (9) beats
    // whitespace (8).
    assert!(
        score(&ctx, &plan_default, b"foo bar") > score(&ctx, &plan_default, b"foo/bar"),
        "Default scheme should favor whitespace boundary over `/`"
    );
    assert!(
        score(&ctx, &plan_path, b"foo/bar") > score(&ctx, &plan_path, b"foo bar"),
        "Path scheme should favor `/` boundary over whitespace"
    );

    // On `"bar/bar"`, Default scans forward (highlighting `[0, 1, 2]`) while Path scans backward
    // (highlighting the basename `[4, 5, 6]`).
    let (_, _, pos_default) = positions(&ctx, &plan_default, b"bar/bar");
    let (_, _, pos_path) = positions(&ctx, &plan_path, b"bar/bar");
    assert_eq!(pos_default, vec![0, 1, 2]);
    assert_eq!(pos_path, vec![4, 5, 6]);
}

#[test]
fn multibyte_utf8_positions_are_exact_zero_based_byte_offsets() {
    let ctx = ContextGuard::new();

    // 2-byte UTF-8: `c`(0) `a`(1) `f`(2) `é`(3..5) `.`(5) `t`(6) `x`(7) `t`(8)
    let plan_fe = PlanGuard::compile(&ctx, "fe", None);
    let cafe = "café.txt";
    let (cnt, sc, pos) = positions(&ctx, &plan_fe, cafe.as_bytes());
    assert_eq!(cnt, 2);
    assert!(sc.unwrap() > 0);
    assert_eq!(pos, vec![2, 3]);
    assert!(cafe.is_char_boundary(pos[0] as usize));
    assert!(cafe.is_char_boundary(pos[1] as usize));

    // 3-byte CJK: `中`(0..3) `文`(3..6) `/`(6) `f`(7) `o`(8) `o`(9)
    let cjk = "中文/foo";
    let plan_cjk = PlanGuard::compile(&ctx, "文o", None);
    let (cnt, _, pos) = positions(&ctx, &plan_cjk, cjk.as_bytes());
    assert_eq!(cnt, 2);
    assert_eq!(pos, vec![3, 8]);
    assert!(cjk.is_char_boundary(pos[0] as usize));
    assert!(cjk.is_char_boundary(pos[1] as usize));

    // 4-byte UTF-8: `/`(0) `a`(1) `/`(2) `\u{1D70B}`(3..7) `t`(7) `h`(8) `o`(9) `n`(10)
    let pi_thon = "/a/\u{1D70B}thon";
    let plan_pi = PlanGuard::compile(&ctx, "\u{1D70B}n", None);
    let (cnt, _, pos) = positions(&ctx, &plan_pi, pi_thon.as_bytes());
    assert_eq!(cnt, 2);
    assert_eq!(pos, vec![3, 10]);
    assert!(pi_thon.is_char_boundary(pos[0] as usize));
    assert!(pi_thon.is_char_boundary(pos[1] as usize));
}

#[test]
fn invalid_utf8_query_rejected_and_invalid_utf8_text_handled_lossily() {
    let ctx = ContextGuard::new();
    let bad_utf8: [u8; 3] = [0xFF, 0xFE, 0x80];

    // SAFETY: `ctx` is live and `bad_utf8` is readable for 3 bytes.
    let bad_plan =
        unsafe { fzp_plan_compile(ctx.as_ptr(), bad_utf8.as_ptr(), bad_utf8.len(), ptr::null()) };
    assert!(bad_plan.is_null());

    // Valid query against candidate containing invalid UTF-8 bytes must succeed without UB/panic.
    let plan = PlanGuard::compile(&ctx, "foo", None);
    let text_with_invalid: &[u8] = &[0xFF, b'/', b'f', b'o', b'o', 0x80];
    let sc = score(&ctx, &plan, text_with_invalid);
    assert!(sc > 0);
    let (cnt, trace_score, pos) = positions(&ctx, &plan, text_with_invalid);
    assert_eq!(cnt, 3);
    assert_eq!(trace_score, Some(sc));
    assert_eq!(pos, vec![2, 3, 4]);
}

#[test]
fn empty_and_null_zero_length_inputs() {
    let ctx = ContextGuard::new();

    // `(null, 0)` compiles an empty query matching every candidate (including `(null, 0)`) with 0.
    // SAFETY: `ctx` is live; null query with `query_len == 0` is explicitly permitted.
    let empty_plan_raw = unsafe { fzp_plan_compile(ctx.as_ptr(), ptr::null(), 0, ptr::null()) };
    assert!(!empty_plan_raw.is_null());
    let empty_plan = PlanGuard(empty_plan_raw);

    // SAFETY: Both handles are live; `(null, 0)` text represents the empty slice.
    assert_eq!(
        unsafe { fzp_plan_score(ctx.as_ptr(), empty_plan.as_ptr(), ptr::null(), 0) },
        0
    );
    let mut out_score = 99;
    // SAFETY: Handles are live, `(null, 0)` text and `(null, 0)` positions are valid, and
    // `out_score` is a writable `i32`.
    let cnt = unsafe {
        fzp_plan_positions(
            ctx.as_ptr(),
            empty_plan.as_ptr(),
            ptr::null(),
            0,
            ptr::null_mut(),
            0,
            &mut out_score,
        )
    };
    assert_eq!(cnt, 0);
    assert_eq!(out_score, 0);

    // Non-empty query against empty `(null, 0)` text returns FZP_NO_MATCH and preserves out_score.
    let non_empty = PlanGuard::compile(&ctx, "abc", None);
    let mut sentinel = 777;
    // SAFETY: Handles are live, `(null, 0)` text/positions are valid, `sentinel` is writable.
    assert_eq!(
        unsafe { fzp_plan_score(ctx.as_ptr(), non_empty.as_ptr(), ptr::null(), 0) },
        FZP_NO_MATCH
    );
    // SAFETY: Handles are live, `(null, 0)` text/positions are valid, `sentinel` is writable.
    assert_eq!(
        unsafe {
            fzp_plan_positions(
                ctx.as_ptr(),
                non_empty.as_ptr(),
                ptr::null(),
                0,
                ptr::null_mut(),
                0,
                &mut sentinel,
            )
        },
        FZP_NO_MATCH
    );
    assert_eq!(sentinel, 777);
}

#[test]
fn hostile_arguments_and_buffer_truncation_are_sound() {
    // Null frees must be safe no-ops.
    // SAFETY: Null pointers are explicitly accepted as no-ops by both free functions.
    unsafe {
        fzp_context_free(ptr::null_mut());
        fzp_plan_free(ptr::null_mut());
    }

    let ctx = ContextGuard::new();
    let plan = PlanGuard::compile(&ctx, "abcdef", None);
    let text = b"a_b_c_d_e_f";

    // Null ctx or invalid query pointers/lengths in compile.
    // SAFETY: Testing explicit null/length boundary guards; invalid pointers are never dereferenced.
    unsafe {
        assert!(fzp_plan_compile(ptr::null(), text.as_ptr(), text.len(), ptr::null()).is_null());
        assert!(fzp_plan_compile(ctx.as_ptr(), ptr::null(), 1, ptr::null()).is_null());
        assert!(fzp_plan_compile(
            ctx.as_ptr(),
            text.as_ptr(),
            (isize::MAX as usize) + 1,
            ptr::null()
        )
        .is_null());
        assert!(fzp_plan_compile(ctx.as_ptr(), text.as_ptr(), usize::MAX, ptr::null()).is_null());
    }

    // Invalid option discriminants must all return null.
    let bad_options = [
        FzpOptions {
            scheme: 3,
            ..fzp_options_default()
        },
        FzpOptions {
            scheme: 255,
            ..fzp_options_default()
        },
        FzpOptions {
            case_mode: 3,
            ..fzp_options_default()
        },
        FzpOptions {
            extended: 2,
            ..fzp_options_default()
        },
        FzpOptions {
            exact_default: 2,
            ..fzp_options_default()
        },
        FzpOptions {
            literal: 2,
            ..fzp_options_default()
        },
    ];
    for bad in &bad_options {
        // SAFETY: `ctx` is live, `b"a"` is readable, and `bad` points to an initialized `FzpOptions`.
        let p = unsafe { fzp_plan_compile(ctx.as_ptr(), b"a".as_ptr(), 1, bad as *const _) };
        assert!(p.is_null(), "expected null plan for invalid opts {bad:?}");
    }

    // Null handles, null non-empty text, and oversized lengths in score.
    // SAFETY: Testing boundary guards that reject invalid handles/lengths before dereferencing.
    unsafe {
        assert_eq!(
            fzp_plan_score(ptr::null_mut(), plan.as_ptr(), text.as_ptr(), text.len()),
            FZP_ERR_INVALID_ARG
        );
        assert_eq!(
            fzp_plan_score(ctx.as_ptr(), ptr::null(), text.as_ptr(), text.len()),
            FZP_ERR_INVALID_ARG
        );
        assert_eq!(
            fzp_plan_score(ctx.as_ptr(), plan.as_ptr(), ptr::null(), 5),
            FZP_ERR_INVALID_ARG
        );
        assert_eq!(
            fzp_plan_score(
                ctx.as_ptr(),
                plan.as_ptr(),
                text.as_ptr(),
                (isize::MAX as usize) + 1
            ),
            FZP_ERR_INVALID_ARG
        );
    }

    // Positions: size-query mode `(null, 0)` returns full count without writing.
    let mut query_score = -99;
    // SAFETY: Handles are live, `text` is readable, `(null, 0)` positions queries size only, and
    // `query_score` is writable.
    let full_count = unsafe {
        fzp_plan_positions(
            ctx.as_ptr(),
            plan.as_ptr(),
            text.as_ptr(),
            text.len(),
            ptr::null_mut(),
            0,
            &mut query_score,
        )
    };
    assert_eq!(full_count, 6);
    assert!(query_score > 0);

    // Positions: undersized buffer writes first `out_cap` elements and never touches canaries past
    // `out_cap`.
    const CANARY: u32 = 0xDEAD_BEEF;
    let mut small_with_canaries = [CANARY; 6];
    // SAFETY: Handles are live, `text` is readable, `small_with_canaries` has 6 elements and we
    // advertise `out_cap = 3`, `out_score` is null.
    let trunc_count = unsafe {
        fzp_plan_positions(
            ctx.as_ptr(),
            plan.as_ptr(),
            text.as_ptr(),
            text.len(),
            small_with_canaries.as_mut_ptr(),
            3,
            ptr::null_mut(),
        )
    };
    assert_eq!(trunc_count, 6);
    assert_eq!(&small_with_canaries[..3], &[0, 2, 4]);
    assert_eq!(&small_with_canaries[3..], &[CANARY, CANARY, CANARY]);

    // Retry with exact full capacity writes all 6 positions.
    let mut exact = vec![0u32; trunc_count as usize];
    // SAFETY: Handles are live, `text` is readable, `exact` has capacity 6.
    let retry_count = unsafe {
        fzp_plan_positions(
            ctx.as_ptr(),
            plan.as_ptr(),
            text.as_ptr(),
            text.len(),
            exact.as_mut_ptr(),
            exact.len(),
            ptr::null_mut(),
        )
    };
    assert_eq!(retry_count, 6);
    assert_eq!(exact, vec![0, 2, 4, 6, 8, 10]);

    // Positions: invalid pointers, capacities, text_len > i32::MAX, misaligned outputs/handles,
    // and `out_score` untouched on `FZP_ERR_INVALID_ARG`.
    let mut aligned_buf = [0usize; 4];
    // SAFETY: `aligned_buf` is aligned to `usize` (`>= align_of::<FzpContext/FzpPlan/u32/i32>()`);
    // advancing by 1 byte yields an in-bounds pointer strictly misaligned for all those types that
    // the boundary guards reject without reading or freeing.
    let misaligned_ptr = unsafe { (aligned_buf.as_mut_ptr() as *mut u8).add(1) };
    let mut untouched_score = 4242;

    // SAFETY: Testing explicit null/bounds/alignment guards that reject arguments before access.
    unsafe {
        // Misaligned handles in compile, score, positions, and free.
        assert!(fzp_plan_compile(
            misaligned_ptr as *const FzpContext,
            text.as_ptr(),
            text.len(),
            ptr::null()
        )
        .is_null());
        assert_eq!(
            fzp_plan_score(
                misaligned_ptr as *mut FzpContext,
                plan.as_ptr(),
                text.as_ptr(),
                text.len()
            ),
            FZP_ERR_INVALID_ARG
        );
        assert_eq!(
            fzp_plan_score(
                ctx.as_ptr(),
                misaligned_ptr as *const FzpPlan,
                text.as_ptr(),
                text.len()
            ),
            FZP_ERR_INVALID_ARG
        );
        assert_eq!(
            fzp_plan_positions(
                misaligned_ptr as *mut FzpContext,
                plan.as_ptr(),
                text.as_ptr(),
                text.len(),
                exact.as_mut_ptr(),
                exact.len(),
                &mut untouched_score
            ),
            FZP_ERR_INVALID_ARG
        );
        assert_eq!(
            fzp_plan_positions(
                ctx.as_ptr(),
                misaligned_ptr as *const FzpPlan,
                text.as_ptr(),
                text.len(),
                exact.as_mut_ptr(),
                exact.len(),
                &mut untouched_score
            ),
            FZP_ERR_INVALID_ARG
        );
        fzp_context_free(misaligned_ptr as *mut FzpContext);
        fzp_plan_free(misaligned_ptr as *mut FzpPlan);

        assert_eq!(
            fzp_plan_positions(
                ptr::null_mut(),
                plan.as_ptr(),
                text.as_ptr(),
                text.len(),
                exact.as_mut_ptr(),
                exact.len(),
                &mut untouched_score
            ),
            FZP_ERR_INVALID_ARG
        );
        assert_eq!(
            fzp_plan_positions(
                ctx.as_ptr(),
                ptr::null(),
                text.as_ptr(),
                text.len(),
                exact.as_mut_ptr(),
                exact.len(),
                &mut untouched_score
            ),
            FZP_ERR_INVALID_ARG
        );
        assert_eq!(
            fzp_plan_positions(
                ctx.as_ptr(),
                plan.as_ptr(),
                ptr::null(),
                1,
                exact.as_mut_ptr(),
                exact.len(),
                &mut untouched_score
            ),
            FZP_ERR_INVALID_ARG
        );
        assert_eq!(
            fzp_plan_positions(
                ctx.as_ptr(),
                plan.as_ptr(),
                text.as_ptr(),
                (i32::MAX as usize) + 1,
                exact.as_mut_ptr(),
                exact.len(),
                &mut untouched_score
            ),
            FZP_ERR_INVALID_ARG
        );
        assert_eq!(
            fzp_plan_positions(
                ctx.as_ptr(),
                plan.as_ptr(),
                text.as_ptr(),
                text.len(),
                ptr::null_mut(),
                4,
                &mut untouched_score
            ),
            FZP_ERR_INVALID_ARG
        );
        assert_eq!(
            fzp_plan_positions(
                ctx.as_ptr(),
                plan.as_ptr(),
                text.as_ptr(),
                text.len(),
                exact.as_mut_ptr(),
                usize::MAX,
                &mut untouched_score
            ),
            FZP_ERR_INVALID_ARG
        );
        assert_eq!(
            fzp_plan_positions(
                ctx.as_ptr(),
                plan.as_ptr(),
                text.as_ptr(),
                text.len(),
                misaligned_ptr as *mut u32,
                2,
                &mut untouched_score
            ),
            FZP_ERR_INVALID_ARG
        );
        assert_eq!(
            fzp_plan_positions(
                ctx.as_ptr(),
                plan.as_ptr(),
                text.as_ptr(),
                text.len(),
                exact.as_mut_ptr(),
                exact.len(),
                misaligned_ptr as *mut i32
            ),
            FZP_ERR_INVALID_ARG
        );
    }
    assert_eq!(untouched_score, 4242);
}

#[test]
fn embedded_nul_bytes_in_query_and_text_are_length_delimited() {
    let ctx = ContextGuard::new();
    let plan = PlanGuard::compile(&ctx, "foo\0bar", None);

    // Must not truncate query at `\0`: `"foo"` alone must fail to match `"foo\0bar"`.
    assert_eq!(score(&ctx, &plan, b"foo"), FZP_NO_MATCH);
    assert_eq!(score(&ctx, &plan, b"foobar"), FZP_NO_MATCH);

    let text = b"xxfoo\0baryy";
    let sc = score(&ctx, &plan, text);
    assert!(sc > 0);
    let (cnt, trace_score, pos) = positions(&ctx, &plan, text);
    assert_eq!(cnt, 7);
    assert_eq!(trace_score, Some(sc));
    assert_eq!(pos, vec![2, 3, 4, 5, 6, 7, 8]);
}

#[test]
fn plan_shared_readonly_across_threads_with_per_thread_contexts() {
    let setup_ctx = ContextGuard::new();
    let opts = FzpOptions {
        scheme: FZP_SCHEME_PATH,
        ..fzp_options_default()
    };
    let plan = PlanGuard::compile(&setup_ctx, "src main !test", Some(&opts));
    let plan_addr = plan.as_ptr() as usize;

    let candidates: &[&[u8]] = &[
        b"src/main.rs",
        b"src/sub/main.rs",
        b"tests/src_main_test.rs",
        b"src/caf\xc3\xa9/main.rs",
        b"README.md",
    ];
    let expected: Vec<(i32, i32, Vec<u32>)> = candidates
        .iter()
        .map(|&cand| {
            let sc = score(&setup_ctx, &plan, cand);
            let (cnt, _, pos) = positions(&setup_ctx, &plan, cand);
            (sc, cnt, pos)
        })
        .collect();

    std::thread::scope(|s| {
        for _ in 0..4 {
            let expected = &expected;
            s.spawn(move || {
                let thread_ctx = ContextGuard::new();
                let shared_plan = plan_addr as *const FzpPlan;
                let mut buf = [0u32; 64];
                for _ in 0..64 {
                    for (idx, &cand) in candidates.iter().enumerate() {
                        // SAFETY: `thread_ctx` is exclusively owned by this thread, `shared_plan`
                        // outlives the scoped thread and is immutable, and `cand` is readable.
                        let sc = unsafe {
                            fzp_plan_score(
                                thread_ctx.as_ptr(),
                                shared_plan,
                                cand.as_ptr(),
                                cand.len(),
                            )
                        };
                        let mut out_sc = -999;
                        // SAFETY: Same handle invariants; `buf` and `out_sc` are stack-local,
                        // aligned, disjoint, and writable.
                        let cnt = unsafe {
                            fzp_plan_positions(
                                thread_ctx.as_ptr(),
                                shared_plan,
                                cand.as_ptr(),
                                cand.len(),
                                buf.as_mut_ptr(),
                                buf.len(),
                                &mut out_sc,
                            )
                        };
                        assert_eq!(sc, expected[idx].0);
                        assert_eq!(cnt, expected[idx].1);
                        if cnt >= 0 {
                            assert_eq!(out_sc, sc);
                            assert_eq!(&buf[..cnt as usize], expected[idx].2.as_slice());
                        } else {
                            assert_eq!(out_sc, -999);
                        }
                    }
                }
            });
        }
    });
}

#[test]
fn context_reuse_across_mixed_queries_has_no_scratch_bleed() {
    let ctx = ContextGuard::new();
    let p_ascii = PlanGuard::compile(&ctx, "main", None);
    let p_unicode = PlanGuard::compile(&ctx, "café", None);
    let p_neg = PlanGuard::compile(&ctx, "!skip", None);
    let p_empty = PlanGuard::compile(&ctx, "", None);

    let baseline_ascii = score(&ctx, &p_ascii, b"src/main.rs");
    let baseline_unicode = score(&ctx, &p_unicode, "dir/café.txt".as_bytes());
    assert!(baseline_ascii > 0);
    assert!(baseline_unicode > 0);

    for _ in 0..32 {
        assert_eq!(
            score(&ctx, &p_unicode, "dir/café.txt".as_bytes()),
            baseline_unicode
        );
        assert_eq!(score(&ctx, &p_neg, b"keep.rs"), 0);
        assert_eq!(score(&ctx, &p_neg, b"skip.rs"), FZP_NO_MATCH);
        assert_eq!(score(&ctx, &p_empty, b"anything"), 0);
        assert_eq!(score(&ctx, &p_ascii, b"src/main.rs"), baseline_ascii);
        let (_, _, pos) = positions(&ctx, &p_ascii, b"src/main.rs");
        assert_eq!(pos, vec![4, 5, 6, 7]);
    }
}
