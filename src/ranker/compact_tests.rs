use super::*;

struct Rng(u64);

impl Rng {
    fn next(&mut self) -> u64 {
        let mut x = self.0;
        x ^= x >> 12;
        x ^= x << 25;
        x ^= x >> 27;
        self.0 = x;
        x.wrapping_mul(0x2545_F491_4F6C_DD1D)
    }

    fn range(&mut self, hi: usize) -> usize {
        (self.next() as usize) % hi
    }
}

fn chunkify<T: Clone>(items: &[T], num_chunks: usize) -> Vec<Vec<T>> {
    if items.is_empty() {
        return vec![Vec::new(); num_chunks];
    }
    let csz = items.len().div_ceil(num_chunks.max(1));
    let mut chunks: Vec<Vec<T>> = items.chunks(csz).map(|c| c.to_vec()).collect();
    chunks.insert(0, Vec::new());
    chunks.push(Vec::new());
    chunks
}

fn verify_scored16(items: &[Scored16], sort: bool, chunk_counts: &[usize]) {
    let mut expected = items.to_vec();
    if sort {
        expected.sort_by(compare_scored16);
    } else {
        expected.sort_by_key(|x| x.offset);
    }
    for &nc in chunk_counts {
        let got = rank_chunks_scored16(chunkify(items, nc), sort);
        assert_eq!(
            got,
            expected,
            "Scored16 mismatch (n={}, nc={nc}, sort={sort})",
            items.len()
        );
    }
}

fn verify_scored24(items: &[Scored24], sort: bool, chunk_counts: &[usize]) {
    let mut expected = items.to_vec();
    if sort {
        expected.sort_by(compare_scored24_path);
    } else {
        expected.sort_by_key(|x| x.item_index);
    }
    for &nc in chunk_counts {
        let got = rank_chunks_scored24_path(chunkify(items, nc), sort);
        assert_eq!(
            got,
            expected,
            "Scored24 mismatch (n={}, nc={nc}, sort={sort})",
            items.len()
        );
    }
}

#[test]
fn scored16_and_scored24_sizes_and_empty() {
    assert_eq!(std::mem::size_of::<Scored16>(), 16);
    assert_eq!(std::mem::size_of::<Scored24>(), 24);
    assert!(rank_chunks_scored16(vec![], true).is_empty());
    assert!(rank_chunks_scored16(vec![vec![], vec![]], false).is_empty());
    assert!(rank_chunks_scored24_path(vec![], true).is_empty());
    assert!(rank_chunks_scored24_path(vec![vec![], vec![]], false).is_empty());
}

#[test]
fn scored16_radix_paths_and_zero_score_ordering() {
    let mut rng = Rng(0x1616_1616_1616_1616);

    // Positive 1-pass 2D scatter (20k items, narrow span) across 1, 8, and 32 chunks.
    let pos_20k: Vec<Scored16> = (0..20_000u32)
        .map(|i| {
            let sl = 1 + (rng.range(180) as u32);
            Scored16 {
                score: 32 + (rng.range(25) as i32) * 8,
                offset: i * 200,
                item_len: sl,
                sort_len: sl,
            }
        })
        .collect();
    verify_scored16(&pos_20k, true, &[1, 8, 32]);
    verify_scored16(&pos_20k, false, &[1, 8]);

    // Wide distinct score count triggering score-bucket scatter + LPT counting sort.
    let wide_ne: Vec<Scored16> = (0..20_000u32)
        .map(|i| {
            let sl = 1 + (rng.range(300) as u32);
            Scored16 {
                score: 16 + (rng.range(400) as i32) * 2,
                offset: i * 320,
                item_len: sl,
                sort_len: sl,
            }
        })
        .collect();
    verify_scored16(&wide_ne, true, &[1, 8]);

    // Pure negation (`span == 0, score == 0`) and mixed OR (`score == 0` + `score > 0`).
    let pure_neg: Vec<Scored16> = (0..18_000u32)
        .map(|i| {
            let sl = 1 + (rng.range(200) as u32);
            Scored16 {
                score: 0,
                offset: i * 210,
                item_len: sl,
                sort_len: sl,
            }
        })
        .collect();
    verify_scored16(&pure_neg, true, &[1, 8]);

    let mixed_or: Vec<Scored16> = (0..18_000u32)
        .map(|i| {
            let sl = 1 + (rng.range(200) as u32);
            let score = if i % 2 == 0 {
                0
            } else {
                40 + (rng.range(6) as i32) * 16
            };
            Scored16 {
                score,
                offset: i * 210,
                item_len: sl,
                sort_len: sl,
            }
        })
        .collect();
    verify_scored16(&mixed_or, true, &[1, 8]);

    // Single positive score (`span == 0`, `min_score > 0`): parallel O(N) counting sort.
    let span0_pos: Vec<Scored16> = (0..20_000u32)
        .map(|i| {
            let sl = 1 + (rng.range(250) as u32);
            Scored16 {
                score: 96,
                offset: i * 260,
                item_len: sl,
                sort_len: sl,
            }
        })
        .collect();
    verify_scored16(&span0_pos, true, &[1, 8]);

    // Exact `span == 65_536` with all 65,537 buckets populated (`u32` dense_map boundary).
    let full_65537: Vec<Scored16> = (0..65_537u32)
        .map(|i| Scored16 {
            score: 1 + i as i32,
            offset: i * 16,
            item_len: 10 + (i % 40),
            sort_len: 10 + (i % 40),
        })
        .collect();
    verify_scored16(&full_65537, true, &[1, 8]);

    // `span > 65_536` (`i32::MIN` / `i32::MAX`), long lines (`sort_len >= 2048`), unsorted offsets.
    let extreme: Vec<Scored16> = (0..6_000u32)
        .map(|i| Scored16 {
            score: match i % 3 {
                0 => i32::MIN,
                1 => i32::MAX,
                _ => 0,
            },
            offset: (6_000 - 1 - i) * 10,
            item_len: if i % 50 == 0 { 4096 } else { 30 },
            sort_len: if i % 50 == 0 { 4096 } else { 30 },
        })
        .collect();
    verify_scored16(&extreme, true, &[1, 4]);
    verify_scored16(&extreme, false, &[1, 4]);

    let long_lines: Vec<Scored16> = (0..18_000u32)
        .map(|i| {
            let sl = if i % 100 == 0 { 3000 } else { 10 + (i % 80) };
            Scored16 {
                score: 100 + (i % 5) as i32,
                offset: i * 100,
                item_len: sl,
                sort_len: sl,
            }
        })
        .collect();
    verify_scored16(&long_lines, true, &[1, 8]);
}

#[test]
fn scored24_path_radix_paths_and_zero_score_ordering() {
    let mut rng = Rng(0x2424_2424_2424_2424);

    // Skewed positive scores (`max_bucket * 4 >= total`): 2-pass global parallel radix.
    let skewed: Vec<Scored24> = (0..20_000u32)
        .map(|i| {
            let sl = 5 + (rng.range(160) as u32);
            let pk = if rng.range(4) == 0 {
                u32::MAX
            } else {
                rng.range(60) as u32
            };
            let score = if rng.range(10) < 6 {
                180
            } else {
                100 + (rng.range(8) as i32) * 8
            };
            Scored24 {
                score,
                offset: i * 180,
                item_len: sl,
                sort_len: sl,
                pathname_key: pk,
                item_index: i,
            }
        })
        .collect();
    verify_scored24(&skewed, true, &[1, 8, 32]);
    verify_scored24(&skewed, false, &[1, 8]);

    // Balanced positive scores (`max_bucket * 4 < total`): score scatter + 2-pass ping-pong LSB.
    let balanced: Vec<Scored24> = (0..20_000u32)
        .map(|i| {
            let sl = 5 + (rng.range(160) as u32);
            let pk = if rng.range(5) == 0 {
                u32::MAX
            } else {
                rng.range(80) as u32
            };
            Scored24 {
                score: 20 + (rng.range(120) as i32) * 4,
                offset: i * 180,
                item_len: sl,
                sort_len: sl,
                pathname_key: pk,
                item_index: i,
            }
        })
        .collect();
    verify_scored24(&balanced, true, &[1, 8]);

    // Pure negation (`span == 0, score == 0`) and mixed OR (`score == 0` + `score > 0`).
    let pure_neg: Vec<Scored24> = (0..18_000u32)
        .map(|i| {
            let sl = 5 + (rng.range(150) as u32);
            Scored24 {
                score: 0,
                offset: i * 160,
                item_len: sl,
                sort_len: sl,
                pathname_key: u32::MAX,
                item_index: i,
            }
        })
        .collect();
    verify_scored24(&pure_neg, true, &[1, 8]);

    let mixed_or: Vec<Scored24> = (0..18_000u32)
        .map(|i| {
            let sl = 5 + (rng.range(150) as u32);
            let (score, pk) = if i % 2 == 0 {
                (0, u32::MAX)
            } else {
                (
                    64 + (rng.range(4) as i32) * 16,
                    if rng.range(3) == 0 {
                        u32::MAX
                    } else {
                        rng.range(40) as u32
                    },
                )
            };
            Scored24 {
                score,
                offset: i * 160,
                item_len: sl,
                sort_len: sl,
                pathname_key: pk,
                item_index: i,
            }
        })
        .collect();
    verify_scored24(&mixed_or, true, &[1, 8]);

    // Single positive score (`span == 0`, `min_score > 0`): 2-pass global parallel radix.
    let span0_pos: Vec<Scored24> = (0..20_000u32)
        .map(|i| {
            let sl = 5 + (rng.range(200) as u32);
            let pk = if rng.range(4) == 0 {
                u32::MAX
            } else {
                rng.range(100) as u32
            };
            Scored24 {
                score: 120,
                offset: i * 210,
                item_len: sl,
                sort_len: sl,
                pathname_key: pk,
                item_index: i,
            }
        })
        .collect();
    verify_scored24(&span0_pos, true, &[1, 8]);

    // Exact `span == 65_536` with all 65,537 buckets populated (`u32` dense_map boundary).
    let full_65537: Vec<Scored24> = (0..65_537u32)
        .map(|i| Scored24 {
            score: 1 + i as i32,
            offset: i * 16,
            item_len: 20 + (i % 50),
            sort_len: 20 + (i % 50),
            pathname_key: if i % 3 == 0 { u32::MAX } else { i % 15 },
            item_index: i,
        })
        .collect();
    verify_scored24(&full_65537, true, &[1, 8]);

    // `span > 65_536` (`i32::MIN` / `i32::MAX`), long lines and `pathname_key >= 2048`, unsorted.
    let extreme: Vec<Scored24> = (0..6_000u32)
        .map(|i| Scored24 {
            score: match i % 3 {
                0 => i32::MIN,
                1 => i32::MAX,
                _ => 0,
            },
            offset: i * 10,
            item_len: 100,
            sort_len: 100,
            pathname_key: i % 50,
            item_index: 6_000 - 1 - i,
        })
        .collect();
    verify_scored24(&extreme, true, &[1, 4]);
    verify_scored24(&extreme, false, &[1, 4]);

    let long_pk: Vec<Scored24> = (0..18_000u32)
        .map(|i| {
            let long = i % 100 == 0;
            Scored24 {
                score: 90 + (i % 4) as i32,
                offset: i * 100,
                item_len: if long { 3500 } else { 50 + (i % 60) },
                sort_len: if long { 3500 } else { 50 + (i % 60) },
                pathname_key: if long { 2500 } else { i % 40 },
                item_index: i,
            }
        })
        .collect();
    verify_scored24(&long_pk, true, &[1, 8]);
}
