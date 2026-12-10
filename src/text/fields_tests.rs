use crate::domain::{FieldDelimiter, FieldRange, FieldTransform, ScoreScheme, SearchConfig};
use crate::matcher::{FzfQueryCompiler, FzfV2Evaluator};
use crate::ports::{MatcherScratch, PlanEvaluator, QueryCompiler};

use super::fields::{
    apply_with_nth_into, eval_plan_on_nth, nth_ranges_into, parse_delimiter, parse_field_ranges,
    tokenize_into, trace_plan_on_nth, TokenSpan,
};

fn compile_default(query: &str) -> crate::domain::QueryPlan {
    FzfQueryCompiler.compile(query, &SearchConfig::default())
}

fn colon_transform(nth: &str, with_nth: &str) -> FieldTransform {
    FieldTransform {
        delimiter: FieldDelimiter::Byte(b':'),
        nth: if nth.is_empty() {
            Vec::new()
        } else {
            parse_field_ranges(nth).unwrap()
        },
        with_nth: if with_nth.is_empty() {
            Vec::new()
        } else {
            parse_field_ranges(with_nth).unwrap()
        },
    }
}

#[test]
fn parse_delimiter_variants_and_errors() {
    assert!(parse_delimiter("").is_err());
    assert_eq!(parse_delimiter(r"\s+").unwrap(), FieldDelimiter::Whitespace);
    assert_eq!(parse_delimiter(r"\t").unwrap(), FieldDelimiter::Byte(b'\t'));
    assert_eq!(parse_delimiter("\t").unwrap(), FieldDelimiter::Byte(b'\t'));
    assert_eq!(parse_delimiter(":").unwrap(), FieldDelimiter::Byte(b':'));
    assert_eq!(
        parse_delimiter("[/:]").unwrap(),
        FieldDelimiter::CharClass(vec![b'/', b':'])
    );
    assert_eq!(
        parse_delimiter("[-_]").unwrap(),
        FieldDelimiter::CharClass(vec![b'-', b'_'])
    );
    assert_eq!(
        parse_delimiter(r"[\t\-]").unwrap(),
        FieldDelimiter::CharClass(vec![b'\t', b'-'])
    );
    assert_eq!(
        parse_delimiter("[a-c]").unwrap(),
        FieldDelimiter::CharClass(vec![b'a', b'b', b'c'])
    );
    assert_eq!(
        parse_delimiter("[]").unwrap(),
        FieldDelimiter::Literal(b"[]".to_vec())
    );
    assert_eq!(
        parse_delimiter("[^]").unwrap(),
        FieldDelimiter::Literal(b"[^]".to_vec())
    );
    assert_eq!(
        parse_delimiter("[a][b]").unwrap(),
        FieldDelimiter::Literal(b"[a][b]".to_vec())
    );
    assert_eq!(
        parse_delimiter(r":\t").unwrap(),
        FieldDelimiter::Literal(b":\t".to_vec())
    );
    assert_eq!(
        parse_delimiter(r"\t:").unwrap(),
        FieldDelimiter::Literal(b"\t:".to_vec())
    );
    assert_eq!(
        parse_delimiter("[]a]").unwrap(),
        FieldDelimiter::CharClass(vec![b']', b'a'])
    );
    assert!(parse_delimiter("[z-a]").is_err());
    assert!(parse_delimiter(r"[a-\s]").is_err());
    assert_eq!(
        parse_delimiter("::").unwrap(),
        FieldDelimiter::Literal(b"::".to_vec())
    );
    assert_eq!(
        parse_delimiter("—").unwrap(),
        FieldDelimiter::Literal("—".as_bytes().to_vec())
    );
}

#[test]
fn parse_field_ranges_all_forms_and_rejects_malformed() {
    let parsed = parse_field_ranges("1,-1,2..,..3,1..3,-2..,..-2,-3..-1,..").unwrap();
    assert_eq!(
        parsed,
        vec![
            FieldRange {
                begin: Some(1),
                end: Some(1)
            },
            FieldRange {
                begin: Some(-1),
                end: Some(-1)
            },
            FieldRange {
                begin: Some(2),
                end: None
            },
            FieldRange {
                begin: None,
                end: Some(3)
            },
            FieldRange {
                begin: Some(1),
                end: Some(3)
            },
            FieldRange {
                begin: Some(-2),
                end: None
            },
            FieldRange {
                begin: None,
                end: Some(-2)
            },
            FieldRange {
                begin: Some(-3),
                end: Some(-1)
            },
            FieldRange::ALL,
        ]
    );

    for bad in [
        "", "0", "-0", "0..2", "1..0", "1,", ",1", "1,,2", "abc", "1..2..3", "...", "+1", "-",
    ] {
        assert!(
            parse_field_ranges(bad).is_err(),
            "expected error for range spec '{bad}'"
        );
    }
}

#[test]
fn tokenize_all_delimiter_types() {
    let mut tokens = Vec::new();

    // Whitespace: empty and all-whitespace produce 0 tokens.
    tokenize_into(b"", &FieldDelimiter::Whitespace, &mut tokens);
    assert!(tokens.is_empty());
    tokenize_into(b"   \t  ", &FieldDelimiter::Whitespace, &mut tokens);
    assert!(tokens.is_empty());

    // Whitespace: leading whitespace attaches to token 0.
    tokenize_into(b"  foo   bar  ", &FieldDelimiter::Whitespace, &mut tokens);
    assert_eq!(
        tokens,
        vec![
            TokenSpan {
                start: 0,
                end: 8,
                content_end: 5
            },
            TokenSpan {
                start: 8,
                end: 13,
                content_end: 11
            },
        ]
    );

    // Byte delimiter `:`, including leading and trailing empty fields.
    tokenize_into(b":a:", &FieldDelimiter::Byte(b':'), &mut tokens);
    assert_eq!(
        tokens,
        vec![
            TokenSpan {
                start: 0,
                end: 1,
                content_end: 0
            },
            TokenSpan {
                start: 1,
                end: 3,
                content_end: 2
            },
            TokenSpan {
                start: 3,
                end: 3,
                content_end: 3
            },
        ]
    );

    // Literal multi-byte delimiter `::`.
    tokenize_into(
        b"a::b::c",
        &FieldDelimiter::Literal(b"::".to_vec()),
        &mut tokens,
    );
    assert_eq!(
        tokens,
        vec![
            TokenSpan {
                start: 0,
                end: 3,
                content_end: 1
            },
            TokenSpan {
                start: 3,
                end: 6,
                content_end: 4
            },
            TokenSpan {
                start: 6,
                end: 7,
                content_end: 7
            },
        ]
    );

    // CharClass delimiter `[/:]`.
    tokenize_into(
        b"a/b:c",
        &FieldDelimiter::CharClass(vec![b'/', b':']),
        &mut tokens,
    );
    assert_eq!(
        tokens,
        vec![
            TokenSpan {
                start: 0,
                end: 2,
                content_end: 1
            },
            TokenSpan {
                start: 2,
                end: 4,
                content_end: 3
            },
            TokenSpan {
                start: 4,
                end: 5,
                content_end: 5
            },
        ]
    );
}

#[test]
fn apply_with_nth_matches_fzf_delimiter_attachment_and_zero_copy_identity() {
    let mut tokens = Vec::new();
    let mut scratch = Vec::new();

    // Identity transform returns the input slice directly without copying.
    let id = FieldTransform::default();
    let line = b"a:b:c";
    let res = apply_with_nth_into(line, &id, &mut tokens, &mut scratch);
    assert_eq!(res.as_ptr(), line.as_ptr());

    // Exact fzf 0.70.0 probed projections for `-d :`.
    let cases: &[(&[u8], &str, &[u8])] = &[
        (b"a:b:c", "1", b"a:"),
        (b"a:b:c", "2", b"b:"),
        (b"a:b:c", "3", b"c"),
        (b"a:b:c", "1..2", b"a:b:"),
        (b"a:b:c", "2,1", b"b:a:"),
        (b"a:b:c", "3,1", b"ca:"),
        (b"a:b:c", "2,3", b"b:c"),
        (b"a:b:c", "5", b""),
        (b":a:", "1", b":"),
        (b":a:", "2", b"a:"),
        (b":a:", "3", b""),
    ];
    for &(input, spec, expected) in cases {
        let tf = colon_transform("", spec);
        let projected = apply_with_nth_into(input, &tf, &mut tokens, &mut scratch);
        assert_eq!(
            projected,
            expected,
            "with-nth={spec} on {:?}",
            String::from_utf8_lossy(input)
        );
    }
}

#[test]
fn eval_and_trace_plan_on_nth_fzf_parity_edge_cases() {
    let eval = FzfV2Evaluator;
    let mut scratch = MatcherScratch::with_capacity(256);
    let mut tokens = Vec::new();
    let mut ranges = Vec::new();

    // Trailing delimiter excluded via `content_end`: `-d : --nth=2 -f :` on `a:b:c` fails.
    let tf2 = colon_transform("2", "");
    assert!(eval_plan_on_nth(
        &compile_default(":"),
        b"a:b:c",
        &tf2,
        ScoreScheme::Default,
        &eval,
        &mut scratch,
        &mut tokens,
        &mut ranges,
    )
    .is_none());

    // Interior delimiter preserved: `-d : --nth=1..2 -f a:b` on `a:b:c` matches.
    let tf12 = colon_transform("1..2", "");
    assert!(eval_plan_on_nth(
        &compile_default("a:b"),
        b"a:b:c",
        &tf12,
        ScoreScheme::Default,
        &eval,
        &mut scratch,
        &mut tokens,
        &mut ranges,
    )
    .is_some());

    // Multi-range `--nth=1,3` on `alpha:beta:gamma`.
    let tf13 = colon_transform("1,3", "");
    let text = b"alpha:beta:gamma";

    let m_both = eval_plan_on_nth(
        &compile_default("alpha gamma"),
        text,
        &tf13,
        ScoreScheme::Default,
        &eval,
        &mut scratch,
        &mut tokens,
        &mut ranges,
    )
    .expect("alpha gamma should match --nth=1,3");
    assert_eq!(m_both.begin, 0);
    assert_eq!(m_both.min_end, 5);
    assert_eq!(m_both.end, 16);

    let tr_both = trace_plan_on_nth(
        &compile_default("alpha gamma"),
        text,
        &tf13,
        ScoreScheme::Default,
        &eval,
        &mut scratch,
        &mut tokens,
        &mut ranges,
    )
    .expect("trace should succeed");
    assert_eq!(tr_both.positions, vec![0, 1, 2, 3, 4, 11, 12, 13, 14, 15]);
    assert_eq!(tr_both.score, m_both.score);

    // Single fuzzy term `ag` does NOT span disjoint ranges 1 and 3.
    assert!(eval_plan_on_nth(
        &compile_default("ag"),
        text,
        &tf13,
        ScoreScheme::Default,
        &eval,
        &mut scratch,
        &mut tokens,
        &mut ranges,
    )
    .is_none());

    // Negation on hidden field 2 (`!beta`) matches; negation on included fields fails.
    assert!(eval_plan_on_nth(
        &compile_default("!beta"),
        text,
        &tf13,
        ScoreScheme::Default,
        &eval,
        &mut scratch,
        &mut tokens,
        &mut ranges,
    )
    .is_some());
    assert!(eval_plan_on_nth(
        &compile_default("!alpha"),
        text,
        &tf13,
        ScoreScheme::Default,
        &eval,
        &mut scratch,
        &mut tokens,
        &mut ranges,
    )
    .is_none());
    assert!(eval_plan_on_nth(
        &compile_default("!gamma"),
        text,
        &tf13,
        ScoreScheme::Default,
        &eval,
        &mut scratch,
        &mut tokens,
        &mut ranges,
    )
    .is_none());
    assert!(eval_plan_on_nth(
        &compile_default("beta"),
        text,
        &tf13,
        ScoreScheme::Default,
        &eval,
        &mut scratch,
        &mut tokens,
        &mut ranges,
    )
    .is_none());

    // OR across ranges (`beta | gamma`, `!alpha | !gamma`, `!alpha | !delta`) and anchored `^gamma$`.
    assert!(eval_plan_on_nth(
        &compile_default("beta | gamma"),
        text,
        &tf13,
        ScoreScheme::Default,
        &eval,
        &mut scratch,
        &mut tokens,
        &mut ranges,
    )
    .is_some());
    assert!(eval_plan_on_nth(
        &compile_default("!alpha | !gamma"),
        text,
        &tf13,
        ScoreScheme::Default,
        &eval,
        &mut scratch,
        &mut tokens,
        &mut ranges,
    )
    .is_none());
    assert!(eval_plan_on_nth(
        &compile_default("!alpha | !delta"),
        text,
        &tf13,
        ScoreScheme::Default,
        &eval,
        &mut scratch,
        &mut tokens,
        &mut ranges,
    )
    .is_some());
    assert!(eval_plan_on_nth(
        &compile_default("^gamma$"),
        text,
        &tf13,
        ScoreScheme::Default,
        &eval,
        &mut scratch,
        &mut tokens,
        &mut ranges,
    )
    .is_some());

    // Out-of-bounds `--nth=5` on `a:b`: `!foo` matches, `foo` fails, empty query matches.
    let tf5 = colon_transform("5", "");
    assert!(eval_plan_on_nth(
        &compile_default("!foo"),
        b"a:b",
        &tf5,
        ScoreScheme::Default,
        &eval,
        &mut scratch,
        &mut tokens,
        &mut ranges,
    )
    .is_some());
    assert!(eval_plan_on_nth(
        &compile_default("foo"),
        b"a:b",
        &tf5,
        ScoreScheme::Default,
        &eval,
        &mut scratch,
        &mut tokens,
        &mut ranges,
    )
    .is_none());
    assert!(eval_plan_on_nth(
        &compile_default(""),
        b"a:b",
        &tf5,
        ScoreScheme::Default,
        &eval,
        &mut scratch,
        &mut tokens,
        &mut ranges,
    )
    .is_some());

    // Negative ranges (`-1`, `-2..`, `..-2`, `-3..-2`, `..`).
    for (spec, q) in [
        ("-1", "^c$"),
        ("-2..", "^b:c$"),
        ("..-2", "^a:b$"),
        ("-3..-2", "^a:b$"),
        ("..", "^a:b:c$"),
    ] {
        let tf = colon_transform(spec, "");
        assert!(
            eval_plan_on_nth(
                &compile_default(q),
                b"a:b:c",
                &tf,
                ScoreScheme::Default,
                &eval,
                &mut scratch,
                &mut tokens,
                &mut ranges,
            )
            .is_some(),
            "expected {q} to match a:b:c with --nth={spec}"
        );
    }

    // Whitespace delimiter `--nth=1` / `--nth=2` with leading/trailing spaces.
    let ws1 = FieldTransform {
        delimiter: FieldDelimiter::Whitespace,
        nth: parse_field_ranges("1").unwrap(),
        with_nth: Vec::new(),
    };
    let ws2 = FieldTransform {
        delimiter: FieldDelimiter::Whitespace,
        nth: parse_field_ranges("2").unwrap(),
        with_nth: Vec::new(),
    };
    assert!(eval_plan_on_nth(
        &compile_default("^foo$"),
        b"  foo   bar  ",
        &ws1,
        ScoreScheme::Default,
        &eval,
        &mut scratch,
        &mut tokens,
        &mut ranges,
    )
    .is_some());
    assert!(eval_plan_on_nth(
        &compile_default("^bar$"),
        b"  foo   bar  ",
        &ws2,
        ScoreScheme::Default,
        &eval,
        &mut scratch,
        &mut tokens,
        &mut ranges,
    )
    .is_some());

    // Multi-range picks the highest-scoring slice (`xa:b:a`, query `a` prefers field 3 at index 5).
    let best_tr = trace_plan_on_nth(
        &compile_default("a"),
        b"xa:b:a",
        &tf13,
        ScoreScheme::Default,
        &eval,
        &mut scratch,
        &mut tokens,
        &mut ranges,
    )
    .unwrap();
    assert_eq!(best_tr.positions, vec![5]);
    assert_eq!(best_tr.begin, 5);
    assert_eq!(best_tr.end, 6);

    // Path scheme (`plan.forward == false`) on multi-range `--nth=1,3`:
    // `a_src` has no path-delimiter bonus before `src`, so field 3 (`x/src`, bytes 10..15)
    // strictly outscores field 1 and wins at `12..15`.
    let path_cfg = SearchConfig {
        scheme: ScoreScheme::Path,
        ..SearchConfig::default()
    };
    let path_plan = FzfQueryCompiler.compile("src", &path_cfg);
    assert!(!path_plan.forward);
    let m_path = eval_plan_on_nth(
        &path_plan,
        b"a_src:mid:x/src",
        &tf13,
        ScoreScheme::Path,
        &eval,
        &mut scratch,
        &mut tokens,
        &mut ranges,
    )
    .expect("src should match field 3 under --scheme=path");
    let direct = eval
        .eval_plan(&path_plan, b"x/src", ScoreScheme::Path, &mut scratch)
        .unwrap();
    assert_eq!(m_path.score, direct.score);
    assert_eq!(m_path.begin, 10 + direct.begin);
    assert_eq!(m_path.end, 10 + direct.end);

    // Empty `nth` emits full `(0, len)` without tokenizing.
    let id = FieldTransform::default();
    nth_ranges_into(b"hello", &id, &mut tokens, &mut ranges);
    assert_eq!(ranges, vec![(0, 5)]);
}

#[test]
fn delimiter_negated_class_multi_bracket_tab_unescape_and_vtab() {
    let mut tokens = Vec::new();

    // Negated class `[^0-9]` splits `a1b` on non-digits (`a` and `b`), isolating field 2 = `1`.
    let neg_digits = parse_delimiter("[^0-9]").unwrap();
    tokenize_into(b"a1b", &neg_digits, &mut tokens);
    assert_eq!(
        tokens,
        vec![
            TokenSpan {
                start: 0,
                end: 1,
                content_end: 0
            },
            TokenSpan {
                start: 1,
                end: 3,
                content_end: 2
            },
            TokenSpan {
                start: 3,
                end: 3,
                content_end: 3
            },
        ]
    );
    assert_eq!(&b"a1b"[tokens[1].start..tokens[1].content_end], b"1");

    // Negated class `[^0-9]` splits on whole UTF-8 runes rather than per-byte.
    let utf8_line = "漢1b".as_bytes();
    tokenize_into(utf8_line, &neg_digits, &mut tokens);
    assert_eq!(tokens.len(), 3);
    assert_eq!(&utf8_line[tokens[1].start..tokens[1].content_end], b"1");

    // Negated class with literal leading `]` (`[^]a]`) excludes `]` and `a`.
    let neg_bracket = parse_delimiter("[^]a]").unwrap();
    tokenize_into(b"x]ay", &neg_bracket, &mut tokens);
    assert_eq!(tokens.len(), 3);
    assert_eq!(&b"x]ay"[tokens[1].start..tokens[1].content_end], b"]a");

    // `[a][b]` falls back to literal `[a][b]` rather than misparsing interior `]` as a class.
    let multi_bracket = parse_delimiter("[a][b]").unwrap();
    tokenize_into(b"x]y", &multi_bracket, &mut tokens);
    assert_eq!(
        tokens,
        vec![TokenSpan {
            start: 0,
            end: 3,
            content_end: 3
        }]
    );

    // `:\t` unescapes `\t` across the entire literal delimiter.
    let colon_tab = parse_delimiter(r":\t").unwrap();
    tokenize_into(b"a:\tb", &colon_tab, &mut tokens);
    assert_eq!(tokens.len(), 2);
    assert_eq!(&b"a:\tb"[tokens[0].start..tokens[0].content_end], b"a");
    assert_eq!(&b"a:\tb"[tokens[1].start..tokens[1].content_end], b"b");

    // `[]` falls back to literal `[]` delimiter.
    let empty_brackets = parse_delimiter("[]").unwrap();
    tokenize_into(b"a[]b", &empty_brackets, &mut tokens);
    assert_eq!(tokens.len(), 2);
    assert_eq!(&b"a[]b"[tokens[0].start..tokens[0].content_end], b"a");
    assert_eq!(&b"a[]b"[tokens[1].start..tokens[1].content_end], b"b");

    // `FieldDelimiter::Whitespace` treats 0x0B vertical tab as whitespace, matching `[\s]`.
    tokenize_into(b"a\x0bb", &FieldDelimiter::Whitespace, &mut tokens);
    assert_eq!(tokens.len(), 2);
    assert_eq!(&b"a\x0bb"[tokens[0].start..tokens[0].content_end], b"a");
    assert_eq!(&b"a\x0bb"[tokens[1].start..tokens[1].content_end], b"b");
}
