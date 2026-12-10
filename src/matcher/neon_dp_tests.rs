use crate::domain::{ScoreScheme, SearchConfig};
use crate::matcher::query::FzfQueryCompiler;
use crate::matcher::simd;
use crate::matcher::smith_waterman::FzfV2Evaluator;
use crate::ports::{LineBatch, MatcherScratch, PlanEvaluator, QueryCompiler};

fn pack_slab(lines: &[&[u8]]) -> (Vec<u8>, Vec<(u32, u32, bool)>) {
    let mut slab = Vec::new();
    let mut meta = Vec::with_capacity(lines.len());
    for &l in lines {
        let off = slab.len() as u32;
        slab.extend_from_slice(l);
        slab.push(b'\n');
        meta.push((off, l.len() as u32, simd::is_all_ascii(l)));
    }
    (slab, meta)
}

fn verify_batch_parity(query: &str, lines: &[&[u8]], scheme: ScoreScheme, needs_span: bool) {
    let cfg = SearchConfig {
        scheme,
        ..SearchConfig::default()
    };
    let plan = FzfQueryCompiler.compile(query, &cfg);
    let (slab, meta) = pack_slab(lines);

    let mut sc_ref = MatcherScratch::with_capacity(512);
    let mut sc_batch = MatcherScratch::with_capacity(512);

    let mut expected = Vec::new();
    for (idx, &l) in lines.iter().enumerate() {
        if let Some(tm) = FzfV2Evaluator.eval_plan(&plan, l, scheme, &mut sc_ref) {
            expected.push((idx, tm));
        }
    }

    let mut got = Vec::new();
    FzfV2Evaluator.eval_lines_batch(
        &plan,
        LineBatch {
            slab: &slab,
            lines: &meta,
        },
        scheme,
        needs_span,
        &mut sc_batch,
        &mut got,
    );

    assert_eq!(
        got.len(),
        expected.len(),
        "match count mismatch q={query:?} scheme={scheme:?} needs_span={needs_span}"
    );

    // Verify strictly ascending arrival order and exact score/span parity.
    let mut prev_idx: Option<usize> = None;
    for (g, e) in got.iter().zip(expected.iter()) {
        if let Some(p) = prev_idx {
            assert!(
                g.0 > p,
                "out-of-order line_idx_in_batch: prev={p} cur={} q={query:?}",
                g.0
            );
        }
        prev_idx = Some(g.0);
        assert_eq!(
            g.0, e.0,
            "line_idx mismatch q={query:?} scheme={scheme:?} needs_span={needs_span}"
        );
        assert_eq!(
            g.1.score,
            e.1.score,
            "score mismatch q={query:?} scheme={scheme:?} line={:?}",
            String::from_utf8_lossy(lines[g.0])
        );
        if needs_span {
            assert_eq!(
                (g.1.begin, g.1.min_end, g.1.end),
                (e.1.begin, e.1.min_end, e.1.end),
                "span mismatch q={query:?} scheme={scheme:?} line={:?}",
                String::from_utf8_lossy(lines[g.0])
            );
        }
    }
}

#[test]
fn all_schemes_all_pattern_lengths_and_span_modes_parity() {
    let mut owned: Vec<Vec<u8>> = vec![
        b"src/matcher/smith_waterman.rs".to_vec(),
        b"src/matcher/neon_dp.rs".to_vec(),
        b"src/matcher/simd.rs".to_vec(),
        b"src/ranker/bucket.rs".to_vec(),
        b"src/pipeline/worker.rs".to_vec(),
        b"tests/integration_test.rs".to_vec(),
        b"foo:bar;baz|qux,alpha/beta_gamma123_Delta.rs".to_vec(),
        b"a_b_a_b_a_b_c_d_e_f_g_h_i_j_k_l_m_n_o_p.rs".to_vec(),
        b"xx_ab_ab".to_vec(),
        b"xx_abc_abc_abcd_abcd".to_vec(),
        b"/s/isrc".to_vec(),
        b"/s11111/isrc".to_vec(),
        b"/s1111111111111/isrc".to_vec(),
        b"/s11111111111111/isrc".to_vec(),
        b"/s11111111111111/isxrc".to_vec(),
        b"/srv/repo/Workspace/archive/weather/dist/server/_next/static/isr-cache-DG5Ckc2x.js"
            .to_vec(),
        b"/srv/repo/Workspace/archive/boring/competition/raptor/ghostpdl/libpng/ci/.shellcheckrc"
            .to_vec(),
        b"src/foo/bar/foo.rs".to_vec(),
        b"SRC/MATCHER/SMITH_WATERMAN.RS".to_vec(),
        b"src/caf\xC3\xA9/r\xC3\xA9sum\xC3\xA9.rs".to_vec(),
        b"  leading/src/main.rs  ".to_vec(),
        b"Cargo.toml".to_vec(),
        b"ab".to_vec(),
        b"abc".to_vec(),
        b"abcd".to_vec(),
        b"abcde".to_vec(),
        b"srcmainrs".to_vec(),
        b"".to_vec(),
    ];

    // Trigger full 16-lane and 8-lane bin flushes plus partial tails.
    for i in 0..80usize {
        let line = format!(
            "pkg_{i}/src:mod_{}/sub;dir|comp_{}/smith_waterman_ab_abc_abcd_abcde_srcmainrs_abcdefghijklmnop_{i}.rs",
            i % 7,
            i % 5
        );
        owned.push(line.into_bytes());
    }
    // Exercise all width bins (70..=254, 255..=512) and the >512 scalar fallback.
    for pad in [50usize, 120, 230, 300, 480, 600] {
        let mut v = Vec::with_capacity(pad + 64);
        v.extend_from_slice(b"src/a_b_c_d_e_");
        v.resize(v.len() + pad, b'x');
        v.extend_from_slice(b"_f_g_h_i_j_k_l_m_n_o_p_src_main_ab_abc_abcd_abcde.rs");
        owned.push(v);
    }

    let refs: Vec<&[u8]> = owned.iter().map(|v| v.as_slice()).collect();

    let queries = [
        "ab",                    // m = 2 (16-lane)
        "src",                   // m = 3 (16-lane)
        ".rs",                   // m = 3 punctuation (16-lane)
        "abcd",                  // m = 4 (16-lane)
        "SRCM",                  // m = 4 case-sensitive (16-lane)
        "abcde",                 // m = 5 (8-lane)
        "srcmainrs",             // m = 9 (8-lane)
        "abcdefghijklmnop",      // m = 16 (8-lane)
        "s",                     // m = 1 (scalar)
        "'smith",                // Exact
        "^src",                  // Prefix
        ".rs$",                  // Suffix
        "!test",                 // Pure negation
        "src .rs !test",         // Multi-clause 16-lane NEON + negation
        "srcmainrs .rs !test",   // Multi-clause mixed 8-lane + 16-lane + negation
        "src .rs | .toml !test", // Multi-clause with OR branch
        "!test | src .rs",       // Multi-clause with negated OR branch
        "a b c !z",              // Multi-clause m == 1 guard
    ];

    for scheme in [
        ScoreScheme::Default,
        ScoreScheme::Path,
        ScoreScheme::History,
    ] {
        for &q in &queries {
            for needs_span in [false, true] {
                verify_batch_parity(q, &refs, scheme, needs_span);
            }
        }
    }
}

#[test]
fn skewed_width_bins_and_strict_arrival_order_preservation() {
    // 16-lane skew: 15x short + 1x 240B repeated 5 times forces interleaved bin0/bin1 flushes.
    let mut skew16: Vec<Vec<u8>> = Vec::with_capacity(85);
    for i in 0..85usize {
        if i % 16 == 7 {
            let mut v = vec![b'q'; 240];
            v[0] = b's';
            v[100] = b'r';
            v[239] = b'c';
            skew16.push(v);
        } else if i % 19 == 0 {
            skew16.push(b"s/r/caf\xC3\xA9/c".to_vec());
        } else {
            skew16.push(format!("x_s_r_c_{:04}", i).into_bytes());
        }
    }
    let s16_refs: Vec<&[u8]> = skew16.iter().map(|v| v.as_slice()).collect();
    for scheme in [
        ScoreScheme::Default,
        ScoreScheme::Path,
        ScoreScheme::History,
    ] {
        for needs_span in [false, true] {
            verify_batch_parity("src", &s16_refs, scheme, needs_span);
        }
    }

    // 8-lane skew: mixes short, 150B, and 480B lines to force interleaved bin0/bin1/bin2 flushes.
    let mut skew8: Vec<Vec<u8>> = Vec::with_capacity(100);
    for i in 0..100usize {
        if i % 8 == 7 {
            let mut v = vec![b'a'; 480];
            v[0] = b's';
            v[80] = b'r';
            v[160] = b'c';
            v[240] = b'm';
            v[320] = b'r';
            v[479] = b's';
            skew8.push(v);
        } else if i % 8 == 3 {
            let mut v = vec![b'a'; 150];
            v[0] = b's';
            v[30] = b'r';
            v[60] = b'c';
            v[90] = b'm';
            v[120] = b'r';
            v[149] = b's';
            skew8.push(v);
        } else {
            skew8.push(b"x_s_r_c_m_r_s_1".to_vec());
        }
    }
    let s8_refs: Vec<&[u8]> = skew8.iter().map(|v| v.as_slice()).collect();
    for scheme in [
        ScoreScheme::Default,
        ScoreScheme::Path,
        ScoreScheme::History,
    ] {
        for needs_span in [false, true] {
            verify_batch_parity("srcmrs", &s8_refs, scheme, needs_span);
        }
    }
}

#[test]
fn pattern_length_over_32_uses_8lane_workspace_cleanly() {
    let pat = "abcdefghijklmnopqrstuvwxyz0123456789abcd";
    assert_eq!(pat.len(), 40);
    let mut lines: Vec<Vec<u8>> = Vec::new();
    for i in 0..20usize {
        let mut s = format!("prefix_{i}/");
        for ch in pat.chars() {
            s.push(ch);
            if i % 2 == 0 {
                s.push('_');
            }
        }
        s.push_str("/tail");
        lines.push(s.into_bytes());
    }
    let refs: Vec<&[u8]> = lines.iter().map(|v| v.as_slice()).collect();
    for scheme in [
        ScoreScheme::Default,
        ScoreScheme::Path,
        ScoreScheme::History,
    ] {
        for needs_span in [false, true] {
            verify_batch_parity(pat, &refs, scheme, needs_span);
        }
    }
}

#[test]
fn exact_width_boundaries_repeated_chars_and_all_tail_sizes() {
    // Exercise width bin boundaries (64/65, 255/256, 512/513) and leading offsets > 255.
    let mut owned: Vec<Vec<u8>> = Vec::new();
    for &w in &[
        4usize, 10, 63, 64, 65, 66, 254, 255, 256, 257, 511, 512, 513,
    ] {
        for &lead in &[0usize, 1, 17, 300] {
            let mut v = vec![b'z'; lead];
            let start = v.len();
            v.resize(start + w, b'_');
            v[start] = b'a';
            if w >= 2 {
                v[start + w - 1] = b'b';
            }
            if w >= 4 {
                v[start + 1] = b'b';
                v[start + w / 2] = b'a';
                v[start + w - 2] = b'b';
            }
            if w >= 8 {
                v[start + 2] = b'a';
                v[start + 3] = b'B';
                v[start + w - 3] = b'a';
            }
            owned.push(v);
        }
    }

    let refs: Vec<&[u8]> = owned.iter().map(|v| v.as_slice()).collect();

    let queries = [
        "aa", "ab", "abb", "aba", "aab", "abbb", "aabb", "abab", "aB", "aBb", "aBba", "ababa",
        "aabbb", "ababb",
    ];
    for scheme in [
        ScoreScheme::Default,
        ScoreScheme::Path,
        ScoreScheme::History,
    ] {
        for &q in &queries {
            for needs_span in [false, true] {
                verify_batch_parity(q, &refs, scheme, needs_span);
            }
        }
    }

    // Cover scalar tail (<3 / <4), padded NEON tail, and full flush across batch lengths 1..=19.
    for batch_len in 1..=19 {
        let slice = &refs[..batch_len];
        for &q in &["ab", "abb", "aabb", "ababa", "ab abbb"] {
            for needs_span in [false, true] {
                verify_batch_parity(q, slice, ScoreScheme::Default, needs_span);
                verify_batch_parity(q, slice, ScoreScheme::Path, needs_span);
                verify_batch_parity(q, slice, ScoreScheme::History, needs_span);
            }
        }
    }
}
