use super::*;
use crate::ranker::{chunkify_with_empties as split_into_chunks, TestRng as Rng};
use std::cmp::Ordering;

fn assert_matches_reference(
    items: &[ScoredItem],
    tiebreaks: &[TiebreakCriterion],
    sort: bool,
    chunk_counts: &[usize],
) {
    let mut expected = items.to_vec();
    if sort {
        expected.sort_by(|a, b| compare_scored_items(a, b, tiebreaks));
    } else {
        expected.sort_by_key(|x| x.item_index);
    }

    let mut got_all = items.to_vec();
    BucketRanker.rank_all(&mut got_all, tiebreaks, sort);
    assert_eq!(
        got_all,
        expected,
        "rank_all mismatch (n={}, tb={tiebreaks:?}, sort={sort})",
        items.len()
    );

    for &nc in chunk_counts {
        let chunks = split_into_chunks(items, nc);
        let got_chunks = BucketRanker.rank_chunks(chunks, tiebreaks, sort);
        assert_eq!(
            got_chunks,
            expected,
            "rank_chunks mismatch (n={}, nc={nc}, tb={tiebreaks:?}, sort={sort})",
            items.len()
        );
    }
}

fn gen_items(
    seed: u64,
    count: usize,
    sorted_indices: bool,
    mut make_score: impl FnMut(&mut Rng, usize) -> i32,
    max_len: u32,
) -> Vec<ScoredItem> {
    let mut rng = Rng(seed);
    let mut out = Vec::with_capacity(count);
    for i in 0..count {
        let score = make_score(&mut rng, i);
        let item_len = 1 + (rng.range(max_len as usize) as u32);
        let sort_len = item_len.saturating_sub(rng.range(3) as u32);
        let pathname_base_start = rng.range(item_len as usize) as u32;
        let (match_begin, match_min_end, match_end) = if score == 0 && rng.range(2) == 0 {
            (0, 0, 0)
        } else {
            let mb = rng.range(item_len as usize) as u32;
            let me = (mb + 1 + (rng.range(16) as u32)).min(item_len);
            let span = (me - mb).max(1);
            let mme = (mb + 1 + (rng.range(span as usize) as u32)).min(me);
            (mb, mme, me)
        };
        let item_index = if sorted_indices {
            i as u32
        } else {
            (count - 1 - i) as u32
        };
        out.push(ScoredItem {
            score,
            match_begin,
            match_min_end,
            match_end,
            item_len,
            sort_len,
            pathname_base_start,
            item_index,
            slab_id: 0,
            offset: i as u32,
        });
    }
    out
}

#[test]
fn all_five_tiebreaks_skewed_and_balanced_parallel_and_unsorted() {
    let tiebreak_sets: &[&[TiebreakCriterion]] = &[
        &[TiebreakCriterion::Length],
        &[TiebreakCriterion::Length, TiebreakCriterion::Index],
        &[TiebreakCriterion::Pathname, TiebreakCriterion::Length],
        &[
            TiebreakCriterion::Pathname,
            TiebreakCriterion::Length,
            TiebreakCriterion::Index,
        ],
        &[TiebreakCriterion::Begin],
        &[TiebreakCriterion::Begin, TiebreakCriterion::Index],
        &[TiebreakCriterion::End],
        &[TiebreakCriterion::End, TiebreakCriterion::Index],
        &[TiebreakCriterion::Index],
        &[],
        &[TiebreakCriterion::Begin, TiebreakCriterion::End],
    ];

    // Skewed positive scores (> 16,384 items) exercising parallel 2D radix, 2-pass skewed
    // pathname radix, and quantized End split.
    let skewed = gen_items(
        0x1111_2222_3333_4444,
        20_000,
        true,
        |rng, _| {
            if rng.range(10) < 6 {
                150 // 60% in a single dominant bucket triggers 2-pass skewed pathname radix.
            } else {
                100 + (rng.range(12) as i32) * 8
            }
        },
        180,
    );

    // Balanced wide positive scores (> 16,384 items, > 64 distinct scores) exercising the
    // score-bucket scatter + LPT bucket-sort path.
    let balanced = gen_items(
        0x5555_6666_7777_8888,
        20_000,
        true,
        |rng, _| 16 + (rng.range(200) as i32) * 3,
        180,
    );

    // Unsorted indices exercising the non-monotonic index fallback.
    let unsorted_idx = gen_items(
        0x9999_AAAA_BBBB_CCCC,
        18_000,
        false,
        |rng, _| 20 + (rng.range(20) as i32) * 4,
        120,
    );

    for &tb in tiebreak_sets {
        assert_matches_reference(&skewed, tb, true, &[1, 8, 32]);
        assert_matches_reference(&balanced, tb, true, &[1, 8]);
        assert_matches_reference(&unsorted_idx, tb, true, &[1, 6]);
    }

    // Verify `sort = false` with both sorted and unsorted indices.
    assert_matches_reference(&skewed, &[TiebreakCriterion::Length], false, &[1, 8]);
    assert_matches_reference(&unsorted_idx, &[TiebreakCriterion::Length], false, &[1, 8]);
}

#[test]
fn span_zero_positive_and_pure_negation_zero_score() {
    let tiebreak_sets: &[&[TiebreakCriterion]] = &[
        &[TiebreakCriterion::Length],
        &[TiebreakCriterion::Pathname, TiebreakCriterion::Length],
        &[TiebreakCriterion::Begin],
        &[TiebreakCriterion::End],
        &[TiebreakCriterion::Index],
        &[TiebreakCriterion::Begin, TiebreakCriterion::End],
    ];

    // Single positive score (`span == 0`, `min_score > 0`, e.g. `^src` on 20k lines).
    let all_pos_same = gen_items(0xAAAA_1111, 20_000, true, |_, _| 128, 200);
    for &tb in tiebreak_sets {
        assert_matches_reference(&all_pos_same, tb, true, &[1, 8]);
    }

    // Pure negation (`!bar`): `span == 0`, `score == 0`, all `match_end == 0` -> zero-sort.
    let mut pure_neg = gen_items(0xBBBB_2222, 20_000, true, |_, _| 0, 200);
    for it in &mut pure_neg {
        it.match_begin = 0;
        it.match_min_end = 0;
        it.match_end = 0;
    }
    for &tb in tiebreak_sets {
        assert_matches_reference(&pure_neg, tb, true, &[1, 8]);
    }

    // Pure negation with unsorted indices.
    let mut pure_neg_unsorted = pure_neg.clone();
    for (i, it) in pure_neg_unsorted.iter_mut().enumerate() {
        it.item_index = (20_000 - 1 - i) as u32;
    }
    assert_matches_reference(
        &pure_neg_unsorted,
        &[TiebreakCriterion::Length],
        true,
        &[1, 6],
    );

    // `span == 0`, `score == 0`, mixed `match_end == 0` and `match_end > 0`.
    let mixed_end_zero = gen_items(0xCCCC_3333, 6_000, true, |_, _| 0, 100);
    for &tb in tiebreak_sets {
        assert_matches_reference(&mixed_end_zero, tb, true, &[1, 4]);
    }

    // `span == 0`, negative score.
    let all_neg_same = gen_items(0xDDDD_4444, 6_000, true, |_, _| -17, 100);
    for &tb in tiebreak_sets {
        assert_matches_reference(&all_neg_same, tb, true, &[1, 4]);
    }
}

#[test]
fn mixed_score_zero_and_positive_or_query_guard() {
    // Simulates `foo | !bar`: score == 0, match_end == 0 items must stay in input order while
    // score > 0 items are sorted by score and tiebreaks.
    let mut rng = Rng(0xDEAD_BEEF_CAFE_1234);
    let mut items = Vec::with_capacity(20_000);
    for i in 0..20_000u32 {
        let item_len = 5 + (rng.range(150) as u32);
        let pathname_base_start = rng.range(item_len as usize) as u32;
        let is_neg_branch = i % 2 == 0;
        let (score, mb, me) = if is_neg_branch {
            (0, 0, 0)
        } else {
            let s = 32 + (rng.range(8) as i32) * 16;
            let b = rng.range(item_len as usize) as u32;
            let e = (b + 1 + (rng.range(5) as u32)).min(item_len);
            (s, b, e)
        };
        items.push(ScoredItem {
            score,
            match_begin: mb,
            match_min_end: me,
            match_end: me,
            item_len,
            sort_len: item_len,
            pathname_base_start,
            item_index: i,
            slab_id: 0,
            offset: i * 200,
        });
    }

    for tb in [
        &[TiebreakCriterion::Length][..],
        &[TiebreakCriterion::Pathname, TiebreakCriterion::Length][..],
        &[TiebreakCriterion::Begin][..],
        &[TiebreakCriterion::End][..],
        &[TiebreakCriterion::Index][..],
    ] {
        assert_matches_reference(&items, tb, true, &[1, 8]);
    }
}

#[test]
fn span_65536_exact_u16_boundary_and_huge_i32_span() {
    // Exact `span == 65_536` with all 65,537 distinct buckets populated; verifies `Vec<u32>`
    // dense_map does not wrap at `u16::MAX + 1`.
    let mut full_65537 = Vec::with_capacity(65_537);
    for i in 0..65_537u32 {
        let score = 1 + (i as i32); // min = 1, max = 65_537 -> span = 65_536
        full_65537.push(ScoredItem {
            score,
            match_begin: i % 10,
            match_min_end: (i % 10) + 1,
            match_end: (i % 10) + 1,
            item_len: 20 + (i % 50),
            sort_len: 20 + (i % 50),
            pathname_base_start: 10,
            item_index: i,
            slab_id: 0,
            offset: i,
        });
    }
    assert_matches_reference(&full_65537, &[TiebreakCriterion::Length], true, &[1, 8]);
    assert_matches_reference(
        &full_65537,
        &[TiebreakCriterion::Pathname, TiebreakCriterion::Length],
        true,
        &[8],
    );

    // Exact `span == 65_536` with 2 distinct scores, exercising dense_map compression across the
    // full 65,537-entry table.
    let two_extreme_65536 = gen_items(
        0x6553_6000,
        18_000,
        true,
        |rng, _| if rng.range(2) == 0 { 1 } else { 65_537 },
        100,
    );
    for tb in [
        &[TiebreakCriterion::Length][..],
        &[TiebreakCriterion::Pathname, TiebreakCriterion::Length][..],
        &[TiebreakCriterion::Begin][..],
        &[TiebreakCriterion::End][..],
    ] {
        assert_matches_reference(&two_extreme_65536, tb, true, &[1, 8]);
    }

    // `span == 65_537` (1 over MAX_BUCKET_SPAN) must fall back cleanly without huge allocation.
    let span_65537 = gen_items(
        0x6553_7000,
        6_000,
        true,
        |rng, _| if rng.range(2) == 0 { 1 } else { 65_538 },
        80,
    );
    assert_matches_reference(&span_65537, &[TiebreakCriterion::Length], true, &[1, 4]);

    // `i32::MIN` and `i32::MAX` (`span == 4_294_967_295`): overflow-free fallback.
    let i32_bounds = gen_items(
        0x7FFF_FFFF,
        6_000,
        true,
        |rng, _| match rng.range(3) {
            0 => i32::MIN,
            1 => i32::MAX,
            _ => 0,
        },
        80,
    );
    for tb in [
        &[TiebreakCriterion::Length][..],
        &[TiebreakCriterion::Pathname, TiebreakCriterion::Length][..],
        &[TiebreakCriterion::Begin][..],
        &[TiebreakCriterion::End][..],
    ] {
        assert_matches_reference(&i32_bounds, tb, true, &[1, 4]);
    }
}

#[test]
fn long_lines_ge_2048_and_all_dir_pathname_matches() {
    let mut rng = Rng(0x2048_2048);
    let mut items = Vec::with_capacity(20_000);
    for i in 0..20_000u32 {
        // Mix normal lengths and >= 2048 sort_lens, pathname keys, and match_ends.
        let long = i % 100 == 0;
        let item_len = if long {
            3500
        } else {
            40 + (rng.range(100) as u32)
        };
        let sort_len = if long { 3400 } else { item_len };
        let pathname_base_start = if long {
            300
        } else {
            10 + (rng.range(30) as u32)
        };
        let match_begin = if long {
            2500
        } else {
            rng.range(item_len as usize) as u32
        };
        let match_end = (match_begin + 3).min(item_len);
        items.push(ScoredItem {
            score: 80 + (rng.range(5) as i32) * 16,
            match_begin,
            match_min_end: match_end,
            match_end,
            item_len,
            sort_len,
            pathname_base_start,
            item_index: i,
            slab_id: 0,
            offset: i,
        });
    }
    for tb in [
        &[TiebreakCriterion::Length][..],
        &[TiebreakCriterion::Pathname, TiebreakCriterion::Length][..],
        &[TiebreakCriterion::Begin][..],
        &[TiebreakCriterion::End][..],
    ] {
        assert_matches_reference(&items, tb, true, &[1, 8]);
    }

    // All directory matches (`match_begin < base_start`, so `pathname_tiebreak_key == u32::MAX`).
    let mut all_dir = Vec::with_capacity(18_000);
    for i in 0..18_000u32 {
        all_dir.push(ScoredItem {
            score: 100 + (i % 3) as i32,
            match_begin: 0,
            match_min_end: 3,
            match_end: 3,
            item_len: 50 + (i % 40),
            sort_len: 50 + (i % 40),
            pathname_base_start: 40, // match_begin(0) < base_start(40) -> u32::MAX
            item_index: i,
            slab_id: 0,
            offset: i,
        });
    }
    assert_matches_reference(
        &all_dir,
        &[TiebreakCriterion::Pathname, TiebreakCriterion::Length],
        true,
        &[1, 8],
    );
}

#[test]
fn end_tiebreak_quantized_bounds_and_monotonicity() {
    // Out-of-bounds `match_end > sort_len` must not underflow or panic in `quantized_end_bin`;
    // `all_end_in_bounds` must fall back cleanly and match `compare_scored_items`.
    let mut oob = gen_items(
        0xE00B_E00B,
        18_000,
        true,
        |rng, _| 50 + (rng.range(4) as i32),
        100,
    );
    oob[123].match_end = oob[123].sort_len + 50;
    oob[9999].match_end = u32::MAX;
    assert_matches_reference(&oob, &[TiebreakCriterion::End], true, &[1, 8]);

    // Exact `u32::MAX` boundary monotonicity check on `quantized_end_bin`.
    let exact_end_cmp = |ae: u32, al: u32, be: u32, bl: u32| -> Ordering {
        let a_tail = al.saturating_sub(ae) as u64 + 1;
        let b_tail = bl.saturating_sub(be) as u64 + 1;
        (be as u64 * a_tail).cmp(&(ae as u64 * b_tail))
    };
    let mk_end_item = |me: u32, len: u32, idx: u32| ScoredItem {
        score: 100,
        match_begin: 0,
        match_min_end: me,
        match_end: me,
        item_len: len,
        sort_len: len,
        pathname_base_start: 10,
        item_index: idx,
        slab_id: 0,
        offset: idx,
    };

    let boundaries: &[(u32, u32)] = &[
        (0, 0),
        (0, 1),
        (1, 1),
        (0, u32::MAX),
        (1, u32::MAX),
        (u32::MAX / 2, u32::MAX),
        (u32::MAX / 2 + 1, u32::MAX),
        (u32::MAX - 1, u32::MAX),
        (u32::MAX, u32::MAX),
        (u32::MAX - 1, u32::MAX - 1),
    ];
    for &(ae, al) in boundaries {
        let qa = quantized_end_bin(&mk_end_item(ae, al, 0));
        assert!(qa <= END_QUANT_BINS);
        for &(be, bl) in boundaries {
            let qb = quantized_end_bin(&mk_end_item(be, bl, 1));
            assert!(qb <= END_QUANT_BINS);
            if qa < qb {
                assert_eq!(
                    exact_end_cmp(ae, al, be, bl),
                    Ordering::Less,
                    "monotonicity inversion: ({ae},{al}) q={qa} vs ({be},{bl}) q={qb}"
                );
            }
        }
    }

    // 25,000 random valid pairs including near-u32::MAX values.
    let mut rng = Rng(0x3D3D_4E4E_5F5F_6060);
    for _ in 0..25_000 {
        let gen_pair = |rng: &mut Rng| -> (u32, u32) {
            match rng.range(3) {
                0 => {
                    let l = rng.range(200) as u32;
                    let e = if l == 0 {
                        0
                    } else {
                        rng.range(l as usize + 1) as u32
                    };
                    (e, l)
                }
                1 => {
                    let l = u32::MAX - (rng.range(1000) as u32);
                    let e = l - (rng.range(1000) as u32);
                    (e, l)
                }
                _ => {
                    let l = (rng.next() as u32) | 1;
                    let e = (rng.next() as u32) % (l + 1);
                    (e, l)
                }
            }
        };
        let (ae, al) = gen_pair(&mut rng);
        let (be, bl) = gen_pair(&mut rng);
        let qa = quantized_end_bin(&mk_end_item(ae, al, 0));
        let qb = quantized_end_bin(&mk_end_item(be, bl, 1));
        assert!(qa <= END_QUANT_BINS && qb <= END_QUANT_BINS);
        if qa < qb {
            assert_eq!(exact_end_cmp(ae, al, be, bl), Ordering::Less);
        }
    }

    // Full `rank_chunks` and `rank_all` with `u32::MAX` `item_len`, `sort_len`, and `match_end`,
    // keeping `match_end <= sort_len` so `EndQuantized` actually executes at the `u32::MAX` boundary.
    let mut extreme_end = Vec::with_capacity(18_000);
    for i in 0..18_000u32 {
        let (me, len) = boundaries[(i as usize) % boundaries.len()];
        extreme_end.push(ScoredItem {
            score: 100 + ((i % 5) as i32) * 10,
            match_begin: 0,
            match_min_end: me,
            match_end: me,
            item_len: len,
            sort_len: len,
            pathname_base_start: 10,
            item_index: i,
            slab_id: 0,
            offset: i,
        });
    }
    assert_matches_reference(&extreme_end, &[TiebreakCriterion::End], true, &[1, 8]);
}

#[test]
fn begin_tiebreak_ranks_by_match_min_end_distinct_from_begin_and_end() {
    // Construct items where `match_min_end` ordering differs from BOTH `match_begin` and
    // `match_end` across 20k items so Begin2D radix and score-bucket counting sort are verified.
    let mut items = Vec::with_capacity(20_000);
    for i in 0..20_000u32 {
        let (begin, min_end, end) = match i % 3 {
            // Later begin and largest end, yet smallest min_end -> must win `Begin`.
            0 => (4 + (i % 5), 6 + (i % 4), 80),
            // Earliest begin and smallest end, yet middle min_end.
            1 => (i % 3, 12 + (i % 4), 20),
            // Middle begin, largest min_end, middle end -> must lose `Begin`.
            _ => (2 + (i % 3), 25 + (i % 5), 50),
        };
        items.push(ScoredItem {
            score: 100 + ((i % 3) as i32) * 8,
            match_begin: begin,
            match_min_end: min_end,
            match_end: end,
            item_len: 100,
            sort_len: 100,
            pathname_base_start: 0,
            item_index: i,
            slab_id: 0,
            offset: i,
        });
    }
    assert_matches_reference(&items, &[TiebreakCriterion::Begin], true, &[1, 8]);
    assert_matches_reference(
        &items,
        &[TiebreakCriterion::Begin, TiebreakCriterion::Index],
        true,
        &[1, 8],
    );
}
