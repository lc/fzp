use super::*;
use crate::domain::ScoreScheme;

fn compile(q: &str) -> QueryPlan {
    FzfQueryCompiler.compile(q, &SearchConfig::default())
}

fn compile_cfg(q: &str, cfg: &SearchConfig) -> QueryPlan {
    FzfQueryCompiler.compile(q, cfg)
}

#[test]
fn parses_all_extended_search_constructs() {
    let p = compile(
        "'exact 'bound' ^pre suf$ ^eq$ !inv !'invf !'invb' !^invp !invs$ !^inve$ ''lit a\\ b",
    );
    assert_eq!(p.clauses.len(), 13);

    let kinds: Vec<(TermKind, bool, &str)> = p
        .clauses
        .iter()
        .map(|c| {
            let t = &c.terms[0];
            (
                t.kind,
                t.inverse,
                std::str::from_utf8(&t.raw_pattern).unwrap(),
            )
        })
        .collect();

    assert_eq!(
        kinds,
        vec![
            (TermKind::Exact, false, "exact"),
            (TermKind::ExactBoundary, false, "bound"),
            (TermKind::Prefix, false, "pre"),
            (TermKind::Suffix, false, "suf"),
            (TermKind::Equal, false, "eq"),
            (TermKind::Exact, true, "inv"),
            (TermKind::Fuzzy, true, "invf"),
            (TermKind::ExactBoundary, true, "invb"),
            (TermKind::Prefix, true, "invp"),
            (TermKind::Suffix, true, "invs"),
            (TermKind::Equal, true, "inve"),
            (TermKind::Exact, false, "'lit"),
            (TermKind::Fuzzy, false, "a b"),
        ]
    );
}

#[test]
fn parses_exact_boundary_edge_cases_and_exact_mode() {
    let exact_cfg = SearchConfig {
        exact_default: true,
        ..SearchConfig::default()
    };

    for cfg in [SearchConfig::default(), exact_cfg] {
        // `'word'` and `!'word'` always compile to ExactBoundary regardless of `-e`.
        let pb = compile_cfg("'foo' !'bar' ''' '''' 'a'$ 'a$' '^a' 'a\\ b'", &cfg);
        let parsed: Vec<(TermKind, bool, &str)> = pb
            .clauses
            .iter()
            .map(|c| {
                let t = &c.terms[0];
                (
                    t.kind,
                    t.inverse,
                    std::str::from_utf8(&t.raw_pattern).unwrap(),
                )
            })
            .collect();
        assert_eq!(
            parsed,
            vec![
                (TermKind::ExactBoundary, false, "foo"),
                (TermKind::ExactBoundary, true, "bar"),
                (TermKind::ExactBoundary, false, "'"),
                (TermKind::ExactBoundary, false, "''"),
                (TermKind::ExactBoundary, false, "a"),
                (TermKind::ExactBoundary, false, "a$"),
                (TermKind::ExactBoundary, false, "^a"),
                (TermKind::ExactBoundary, false, "a b"),
            ]
        );
    }

    // `''` is Exact("'") in normal mode and Fuzzy("'") in `-e` mode; lone `'` is empty.
    let p_norm = compile("' ''");
    assert_eq!(p_norm.clauses.len(), 1);
    assert_eq!(p_norm.clauses[0].terms[0].kind, TermKind::Exact);
    assert_eq!(p_norm.clauses[0].terms[0].raw_pattern, b"'");

    let p_ex = compile_cfg(
        "' ''",
        &SearchConfig {
            exact_default: true,
            ..SearchConfig::default()
        },
    );
    assert_eq!(p_ex.clauses.len(), 1);
    assert_eq!(p_ex.clauses[0].terms[0].kind, TermKind::Fuzzy);
    assert_eq!(p_ex.clauses[0].terms[0].raw_pattern, b"'");
}

#[test]
fn parses_or_clauses_and_pipe_edge_cases() {
    let p = compile("^core go$ | rb$ | py$");
    assert_eq!(p.clauses.len(), 2);
    assert_eq!(p.clauses[0].terms.len(), 1);
    assert_eq!(p.clauses[1].terms.len(), 3);

    // No spaces around `|` -> literal fuzzy `a|b`.
    let p2 = compile("a|b");
    assert_eq!(p2.clauses.len(), 1);
    assert_eq!(p2.clauses[0].terms.len(), 1);
    assert_eq!(p2.clauses[0].terms[0].raw_pattern, b"a|b");

    // Trailing `|` is harmless while typing.
    let p3 = compile("foo |");
    assert_eq!(p3.clauses.len(), 1);
    assert_eq!(p3.clauses[0].terms[0].raw_pattern, b"foo");

    // Lone `|` matches literal `|`.
    let p4 = compile("|");
    assert_eq!(p4.clauses.len(), 1);
    assert_eq!(p4.clauses[0].terms[0].raw_pattern, b"|");

    // `"| |"` must NOT compile to an empty plan: leading `|` is literal, trailing `|` ignored.
    let p5 = compile("| |");
    assert_eq!(p5.clauses.len(), 1);
    assert_eq!(p5.clauses[0].terms.len(), 1);
    assert_eq!(p5.clauses[0].terms[0].raw_pattern, b"|");

    // Leading `|` before a term compiles to `| AND foo`.
    let p6 = compile("| foo");
    assert_eq!(p6.clauses.len(), 2);
    assert_eq!(p6.clauses[0].terms[0].raw_pattern, b"|");
    assert_eq!(p6.clauses[1].terms[0].raw_pattern, b"foo");

    // Consecutive `|` after a term compiles to `(foo OR |) AND bar`.
    let p7 = compile("foo | | bar");
    assert_eq!(p7.clauses.len(), 2);
    assert_eq!(p7.clauses[0].terms.len(), 2);
    assert_eq!(p7.clauses[0].terms[0].raw_pattern, b"foo");
    assert_eq!(p7.clauses[0].terms[1].raw_pattern, b"|");
    assert_eq!(p7.clauses[1].terms.len(), 1);
    assert_eq!(p7.clauses[1].terms[0].raw_pattern, b"bar");

    // Bare `!` between `|` and `bar` is ignored while keeping OR active.
    let p8 = compile("foo | ! bar");
    assert_eq!(p8.clauses.len(), 1);
    assert_eq!(p8.clauses[0].terms.len(), 2);
    assert_eq!(p8.clauses[0].terms[0].raw_pattern, b"foo");
    assert_eq!(p8.clauses[0].terms[1].raw_pattern, b"bar");

    // Bare `!` followed by `|`: `foo | ! | bar` stays `foo OR bar`, `! | foo` is `| AND foo`.
    let p9 = compile("foo | ! | bar");
    assert_eq!(p9.clauses.len(), 1);
    assert_eq!(p9.clauses[0].terms.len(), 2);
    assert_eq!(p9.clauses[0].terms[0].raw_pattern, b"foo");
    assert_eq!(p9.clauses[0].terms[1].raw_pattern, b"bar");

    let p10 = compile("! | foo");
    assert_eq!(p10.clauses.len(), 2);
    assert_eq!(p10.clauses[0].terms[0].raw_pattern, b"|");
    assert_eq!(p10.clauses[1].terms[0].raw_pattern, b"foo");
}

#[test]
fn smart_case_rarest_byte_and_unfolded_pattern_chars() {
    let p_ci = compile("hello");
    assert!(!p_ci.clauses[0].terms[0].case_sensitive);

    let p_cs = compile("Hello");
    assert!(p_cs.clauses[0].terms[0].case_sensitive);
    assert_eq!(p_cs.clauses[0].terms[0].rarest_idx, 0);

    let p_camel = compile("fooBar");
    assert!(p_camel.clauses[0].terms[0].case_sensitive);
    assert_eq!(p_camel.clauses[0].terms[0].rarest_idx, 3);

    let p_cargo = compile("Cargo.toml");
    assert!(p_cargo.clauses[0].terms[0].case_sensitive);
    assert_eq!(p_cargo.clauses[0].terms[0].rarest_idx, 0);

    let p_rare = compile("eartq");
    assert_eq!(p_rare.clauses[0].terms[0].rarest_idx, 4);

    // Asymmetric normalization keeps diacritics on `norm_chars` (only case-folded).
    let p_acc_lo = compile("café");
    assert!(!p_acc_lo.clauses[0].terms[0].case_sensitive);
    assert_eq!(
        p_acc_lo.clauses[0].terms[0].norm_chars,
        vec!['c', 'a', 'f', 'é']
    );

    let p_acc_hi = compile("Á");
    assert!(p_acc_hi.clauses[0].terms[0].case_sensitive);
    assert_eq!(p_acc_hi.clauses[0].terms[0].norm_chars, vec!['Á']);

    assert!(is_ultra_rare_byte(b'A', true));
    assert!(!is_ultra_rare_byte(b'A', false));
    assert!(is_ultra_rare_byte(b'q', false));
    assert!(is_ultra_rare_byte(b'7', false));
    assert!(is_ultra_rare_byte(b'k', false));
    assert!(is_ultra_rare_byte(b'@', false));
    assert!(!is_ultra_rare_byte(b'.', false));
    assert!(!is_ultra_rare_byte(b'm', false));
    assert!(!is_ultra_rare_byte(b'e', false));
}

#[test]
fn smith_rule_conjunctive_eval_order_and_or_preservation() {
    let p = compile("src .rs !test");
    let (order, len) = compute_conjunctive_eval_order(&p);
    assert_eq!(len, 3);
    assert_eq!(&order[..len], &[2, 1, 0]);

    let p2 = compile("src !test ^core .rs$ ^eq$ 'word' !'ban'");
    let (o2, l2) = compute_conjunctive_eval_order(&p2);
    assert_eq!(l2, 7);
    assert_eq!(o2[0], 4); // ^eq$ (Tier 0)
    assert!(o2[1] == 2 || o2[1] == 3); // ^core / .rs$ (Tier 1)
    assert_eq!(o2[3], 5); // 'word' (Tier 3)
    assert!(o2[4] == 1 || o2[4] == 6); // !test / !'ban' (Tier 4)
    assert_eq!(o2[6], 0); // src (Tier 5)

    let p3 = compile("src .py | .rs !test");
    let (o3, l3) = compute_conjunctive_eval_order(&p3);
    assert_eq!(l3, 3);
    assert_eq!(&o3[..l3], &[2, 0, 1]);
    assert_eq!(p3.clauses[1].terms[0].raw_pattern, b".py");
    assert_eq!(p3.clauses[1].terms[1].raw_pattern, b".rs");

    let q20 = (0..20)
        .map(|i| format!("t{i}"))
        .collect::<Vec<_>>()
        .join(" ");
    let p20 = compile(&q20);
    let ov = compute_conjunctive_eval_order_vec(&p20);
    assert_eq!(ov.len(), 20);
    let mut sorted_ov = ov.clone();
    sorted_ov.sort_unstable();
    assert_eq!(sorted_ov, (0..20).collect::<Vec<_>>());
}

#[test]
fn refinement_relation_soundness_and_contrapositive() {
    let c = FzfQueryCompiler;

    assert_eq!(
        c.refinement_relation(&compile(""), &compile("a")),
        RefinementRelation::StrictRefinement
    );
    assert_eq!(
        c.refinement_relation(&compile("a"), &compile("")),
        RefinementRelation::General
    );
    assert_eq!(
        c.refinement_relation(&compile("fo"), &compile("foo")),
        RefinementRelation::StrictRefinement
    );
    assert_eq!(
        c.refinement_relation(&compile("foo"), &compile("fooB")),
        RefinementRelation::StrictRefinement
    );
    assert_eq!(
        c.refinement_relation(&compile("Foo"), &compile("foo")),
        RefinementRelation::General
    );
    assert_eq!(
        c.refinement_relation(&compile("ab"), &compile("'abc")),
        RefinementRelation::StrictRefinement
    );
    assert_eq!(
        c.refinement_relation(&compile("^src"), &compile("^src/m")),
        RefinementRelation::StrictRefinement
    );
    assert_eq!(
        c.refinement_relation(&compile(".rs$"), &compile("mod.rs$")),
        RefinementRelation::StrictRefinement
    );
    assert_eq!(
        c.refinement_relation(&compile("foo"), &compile("foo bar")),
        RefinementRelation::StrictRefinement
    );
    assert_eq!(
        c.refinement_relation(&compile("foo"), &compile("foo | bar")),
        RefinementRelation::General
    );
    assert_eq!(
        c.refinement_relation(&compile("a | b"), &compile("ab | bc")),
        RefinementRelation::StrictRefinement
    );
    assert_eq!(
        c.refinement_relation(&compile("!ab"), &compile("!a")),
        RefinementRelation::StrictRefinement
    );
    assert_eq!(
        c.refinement_relation(&compile("!a"), &compile("!ab")),
        RefinementRelation::General
    );
    // Multiset-identical top-level AND reorder preserves scores and spans.
    assert_eq!(
        c.refinement_relation(&compile("foo bar"), &compile("bar foo")),
        RefinementRelation::Equivalent
    );
}

#[test]
fn refinement_relation_requires_score_and_span_equivalence() {
    let c = FzfQueryCompiler;

    // Set-equivalent queries whose scores or spans differ MUST return StrictRefinement,
    // never Equivalent, so interactive mode rescores narrowed matches.
    assert_eq!(
        c.refinement_relation(&compile("a"), &compile("ab | a")),
        RefinementRelation::StrictRefinement
    );
    assert_eq!(
        c.refinement_relation(&compile("a b"), &compile("a b a")),
        RefinementRelation::StrictRefinement
    );
    assert_eq!(
        c.refinement_relation(&compile("foo | bar"), &compile("bar | foo")),
        RefinementRelation::StrictRefinement
    );
    assert_eq!(
        c.refinement_relation(&compile("'foo"), &compile("'foo f")),
        RefinementRelation::StrictRefinement
    );

    // Direction (`forward`) change keeps match sets identical but changes tie-breaking spans.
    let p_fwd = compile_cfg(
        "ab",
        &SearchConfig {
            scheme: ScoreScheme::Default,
            ..SearchConfig::default()
        },
    );
    let p_rev = compile_cfg(
        "ab",
        &SearchConfig {
            scheme: ScoreScheme::Path,
            ..SearchConfig::default()
        },
    );
    assert!(p_fwd.forward && !p_rev.forward);
    assert_eq!(
        c.refinement_relation(&p_fwd, &p_rev),
        RefinementRelation::StrictRefinement
    );
    assert_eq!(
        c.refinement_relation(&p_rev, &p_fwd),
        RefinementRelation::StrictRefinement
    );

    // Empty plans remain Equivalent even if `forward` differs.
    let e_fwd = compile_cfg("", &SearchConfig::default());
    let e_rev = compile_cfg(
        "",
        &SearchConfig {
            scheme: ScoreScheme::Path,
            ..SearchConfig::default()
        },
    );
    assert_eq!(
        c.refinement_relation(&e_fwd, &e_rev),
        RefinementRelation::Equivalent
    );
}

#[test]
fn refinement_relation_asymmetric_unicode_and_exact_boundary() {
    let c = FzfQueryCompiler;

    // Asymmetric normalization: `^á` and `^aé` strictly narrow `^a`, never Equivalent.
    assert_eq!(
        c.refinement_relation(&compile("^a"), &compile("^aé")),
        RefinementRelation::StrictRefinement
    );
    assert_eq!(
        c.refinement_relation(&compile("^a"), &compile("^á")),
        RefinementRelation::StrictRefinement
    );
    assert_eq!(
        c.refinement_relation(&compile("^á"), &compile("^a")),
        RefinementRelation::General
    );
    assert_eq!(
        c.refinement_relation(&compile("^a"), &compile("^Á")),
        RefinementRelation::StrictRefinement
    );
    assert_eq!(
        c.refinement_relation(&compile("^A"), &compile("^Á")),
        RefinementRelation::StrictRefinement
    );
    assert_eq!(
        c.refinement_relation(&compile("^A"), &compile("^á")),
        RefinementRelation::General
    );
    // Contrapositive for negated accented prefix.
    assert_eq!(
        c.refinement_relation(&compile("!^á"), &compile("!^a")),
        RefinementRelation::StrictRefinement
    );
    assert_eq!(
        c.refinement_relation(&compile("!^a"), &compile("!^á")),
        RefinementRelation::General
    );
    // Under `--literal`, `^á` does not imply `^a`.
    let lit_cfg = SearchConfig {
        literal: true,
        ..SearchConfig::default()
    };
    assert_eq!(
        c.refinement_relation(&compile_cfg("^a", &lit_cfg), &compile_cfg("^á", &lit_cfg)),
        RefinementRelation::General
    );

    // ExactBoundary implications: `'foo'` => `'foo` => `foo`, and `^foo$` => `'foo'`,
    // while neither `'foo` nor `'foobar'` implies `'foo'`.
    assert_eq!(
        c.refinement_relation(&compile("foo"), &compile("'foo'")),
        RefinementRelation::StrictRefinement
    );
    assert_eq!(
        c.refinement_relation(&compile("'foo"), &compile("'foo'")),
        RefinementRelation::StrictRefinement
    );
    assert_eq!(
        c.refinement_relation(&compile("'foo'"), &compile("'foo")),
        RefinementRelation::General
    );
    assert_eq!(
        c.refinement_relation(&compile("'foo'"), &compile("^foo$")),
        RefinementRelation::StrictRefinement
    );
    assert_eq!(
        c.refinement_relation(&compile("^foo$"), &compile("'foo'")),
        RefinementRelation::General
    );
    assert_eq!(
        c.refinement_relation(&compile("'foo'"), &compile("'Foo'")),
        RefinementRelation::StrictRefinement
    );
    assert_eq!(
        c.refinement_relation(&compile("'foo'"), &compile("'fóo'")),
        RefinementRelation::StrictRefinement
    );
    assert_eq!(
        c.refinement_relation(&compile("'foo'"), &compile("'foobar'")),
        RefinementRelation::General
    );
    assert_eq!(
        c.refinement_relation(&compile("!'foo'"), &compile("!'foo")),
        RefinementRelation::StrictRefinement
    );
    assert_eq!(
        c.refinement_relation(&compile("!'foo"), &compile("!'foo'")),
        RefinementRelation::General
    );
}
