//! Field delimiter parsing, tokenization, `--with-nth` projection, and `--nth` query evaluation.

use crate::domain::{
    FieldDelimiter, FieldRange, FieldTransform, MatchTrace, OrClause, QueryPlan, ScoreScheme, Term,
    TermMatch,
};
use crate::matcher::simd;
use crate::ports::{MatcherScratch, PlanEvaluator};

/// Byte offsets of a single tokenized field inside its source line.
///
/// `start..content_end` excludes the trailing delimiter (or trailing whitespace for
/// `FieldDelimiter::Whitespace`); `start..end` includes it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct TokenSpan {
    pub start: usize,
    pub end: usize,
    pub content_end: usize,
}

#[inline]
fn push_unique_byte(out: &mut Vec<u8>, b: u8) {
    if !out.contains(&b) {
        out.push(b);
    }
}

/// Parses a single escape sequence inside a `[...]` character class starting after `\`.
fn parse_char_class_escape(b: u8, out: &mut Vec<u8>) -> Option<u8> {
    match b {
        b't' => {
            push_unique_byte(out, b'\t');
            Some(b'\t')
        }
        b'n' => {
            push_unique_byte(out, b'\n');
            Some(b'\n')
        }
        b'r' => {
            push_unique_byte(out, b'\r');
            Some(b'\r')
        }
        b's' => {
            for ws in [b' ', b'\t', b'\n', b'\r', 0x0b, 0x0c] {
                push_unique_byte(out, ws);
            }
            None
        }
        other => {
            push_unique_byte(out, other);
            Some(other)
        }
    }
}

/// Parses a `[...]` delimiter character class body (without enclosing brackets).
fn parse_char_class(inner: &str) -> Result<Vec<u8>, String> {
    if inner.is_empty() {
        return Err("empty character class in delimiter".to_string());
    }
    if !inner.is_ascii() {
        return Err(format!(
            "non-ASCII character in delimiter class '[{inner}]'"
        ));
    }

    let bytes = inner.as_bytes();
    let n = bytes.len();
    let mut out = Vec::with_capacity(n);
    let mut i = 0usize;
    let mut prev_literal: Option<u8> = None;

    while i < n {
        if bytes[i] == b'\\' {
            if i + 1 >= n {
                return Err(format!("trailing backslash in delimiter class '[{inner}]'"));
            }
            prev_literal = parse_char_class_escape(bytes[i + 1], &mut out);
            i += 2;
            continue;
        }

        // Unescaped `-` between two literal bytes expands the inclusive byte range `lo..=hi`.
        if bytes[i] == b'-' && i + 1 < n {
            if let Some(lo) = prev_literal {
                let (hi, next_i) = if bytes[i + 1] == b'\\' {
                    if i + 2 >= n {
                        return Err(format!("trailing backslash in delimiter class '[{inner}]'"));
                    }
                    let esc = match bytes[i + 2] {
                        b't' => b'\t',
                        b'n' => b'\n',
                        b'r' => b'\r',
                        b's' => {
                            return Err(format!(
                                "cannot use \\s as a range endpoint in delimiter class '[{inner}]'"
                            ));
                        }
                        other => other,
                    };
                    (esc, i + 3)
                } else {
                    (bytes[i + 1], i + 2)
                };
                if lo > hi {
                    return Err(format!(
                        "invalid character range in delimiter class '[{inner}]'"
                    ));
                }
                for b in lo..=hi {
                    push_unique_byte(&mut out, b);
                }
                prev_literal = None;
                i = next_i;
                continue;
            }
        }

        let b = bytes[i];
        push_unique_byte(&mut out, b);
        prev_literal = Some(b);
        i += 1;
    }

    Ok(out)
}

/// Returns `Some((negated, body))` when `spec` is a single non-empty `[...]` or `[^...]`
/// character class whose matching unescaped `]` is the final byte.
///
/// Rejects empty classes (`[]`, `[^]`), multi-class specs (`[a][b]`), and escaped closing
/// brackets (`[a\]`) so callers fall back to literal matching, while permitting a literal `]`
/// immediately after `[` or `[^` (`[]a]`, `[^]a]`).
fn find_single_char_class(spec: &str) -> Option<(bool, &str)> {
    let bytes = spec.as_bytes();
    let n = bytes.len();
    if n < 3 || bytes[0] != b'[' || bytes[n - 1] != b']' {
        return None;
    }
    let (negated, body_start) = if bytes[1] == b'^' {
        (true, 2usize)
    } else {
        (false, 1usize)
    };
    if body_start >= n - 1 {
        return None;
    }

    let mut i = body_start;
    while i < n {
        if bytes[i] == b'\\' {
            if i + 1 >= n {
                return None;
            }
            i += 2;
            continue;
        }
        if bytes[i] == b']' && i > body_start {
            return if i == n - 1 {
                Some((negated, &spec[body_start..n - 1]))
            } else {
                None
            };
        }
        i += 1;
    }
    None
}

/// Replaces every `\t` escape sequence in `spec` with a literal tab character.
fn unescape_tabs(spec: &str) -> String {
    let bytes = spec.as_bytes();
    let mut out = String::with_capacity(spec.len());
    let mut i = 0usize;
    while i < bytes.len() {
        if bytes[i] == b'\\' && i + 1 < bytes.len() && bytes[i + 1] == b't' {
            out.push('\t');
            i += 2;
        } else {
            let ch = spec[i..].chars().next().unwrap();
            out.push(ch);
            i += ch.len_utf8();
        }
    }
    out
}

/// Parses a `-d` / `--delimiter` specification into a `FieldDelimiter`.
pub fn parse_delimiter(spec: &str) -> Result<FieldDelimiter, String> {
    if spec.is_empty() {
        return Err("delimiter cannot be empty".to_string());
    }
    if spec == r"\s+" {
        return Ok(FieldDelimiter::Whitespace);
    }
    if let Some((negated, inner)) = find_single_char_class(spec) {
        let bytes = parse_char_class(inner)?;
        if negated {
            let complement: Vec<u8> = (0u8..=255u8).filter(|b| !bytes.contains(b)).collect();
            return Ok(FieldDelimiter::CharClass(complement));
        }
        return Ok(FieldDelimiter::CharClass(bytes));
    }
    let unescaped = if spec.contains(r"\t") {
        Some(unescape_tabs(spec))
    } else {
        None
    };
    let effective = unescaped.as_deref().unwrap_or(spec);
    if effective.len() == 1 {
        return Ok(FieldDelimiter::Byte(effective.as_bytes()[0]));
    }
    Ok(FieldDelimiter::Literal(effective.as_bytes().to_vec()))
}

/// Parses a non-zero signed 1-based field index (`N` or `-N`).
fn parse_nonzero_index(s: &str, full_spec: &str) -> Result<i32, String> {
    let bytes = s.as_bytes();
    if bytes.is_empty() {
        return Err(format!("invalid field range '{full_spec}'"));
    }
    let digits = if bytes[0] == b'-' { &bytes[1..] } else { bytes };
    if digits.is_empty() || !digits.iter().all(|b| b.is_ascii_digit()) {
        return Err(format!("invalid field index '{s}' in '{full_spec}'"));
    }
    let val = s
        .parse::<i32>()
        .map_err(|_| format!("field index out of range '{s}' in '{full_spec}'"))?;
    if val == 0 {
        return Err(format!("field index cannot be 0 in '{full_spec}'"));
    }
    Ok(val)
}

/// Parses comma-separated `fzf` field ranges (`N`, `-N`, `N..`, `..M`, `N..M`, `-N..`,
/// `..-M`, `-N..-M`, `..`).
pub fn parse_field_ranges(spec: &str) -> Result<Vec<FieldRange>, String> {
    if spec.is_empty() {
        return Err("field range specification cannot be empty".to_string());
    }
    let mut ranges = Vec::new();
    for tok in spec.split(',') {
        if tok.is_empty() {
            return Err(format!("invalid field range '{spec}'"));
        }
        if tok == ".." {
            ranges.push(FieldRange::ALL);
            continue;
        }
        if let Some((left, right)) = tok.split_once("..") {
            if right.contains("..") {
                return Err(format!("invalid field range '{tok}' in '{spec}'"));
            }
            let begin = if left.is_empty() {
                None
            } else {
                Some(parse_nonzero_index(left, spec)?)
            };
            let end = if right.is_empty() {
                None
            } else {
                Some(parse_nonzero_index(right, spec)?)
            };
            ranges.push(FieldRange { begin, end });
        } else {
            let idx = parse_nonzero_index(tok, spec)?;
            ranges.push(FieldRange {
                begin: Some(idx),
                end: Some(idx),
            });
        }
    }
    Ok(ranges)
}

#[inline]
fn tokenize_byte_into(line: &[u8], delim: u8, out: &mut Vec<TokenSpan>) {
    let n = line.len();
    if n == 0 {
        return;
    }
    let mut pos = 0usize;
    while let Some(rel) = simd::find_byte(&line[pos..], delim) {
        let delim_pos = pos + rel;
        out.push(TokenSpan {
            start: pos,
            end: delim_pos + 1,
            content_end: delim_pos,
        });
        pos = delim_pos + 1;
    }
    out.push(TokenSpan {
        start: pos,
        end: n,
        content_end: n,
    });
}

/// Returns the byte length of the first UTF-8 scalar (or maximal invalid subpart) in `slice`.
#[inline]
fn utf8_char_step(slice: &[u8]) -> usize {
    let head = &slice[..slice.len().min(4)];
    match std::str::from_utf8(head) {
        Ok(s) => s.chars().next().map_or(1, char::len_utf8),
        Err(err) => {
            let valid = err.valid_up_to();
            if valid > 0 {
                std::str::from_utf8(&head[..valid])
                    .ok()
                    .and_then(|s| s.chars().next())
                    .map_or(1, char::len_utf8)
            } else {
                err.error_len().unwrap_or(head.len()).max(1)
            }
        }
    }
}

/// Tokenizes `line` according to `delim`, overwriting `out` while reusing its allocation.
pub fn tokenize_into(line: &[u8], delim: &FieldDelimiter, out: &mut Vec<TokenSpan>) {
    out.clear();
    let n = line.len();
    if n == 0 {
        return;
    }

    match delim {
        FieldDelimiter::Whitespace => {
            let mut i = 0usize;
            while i < n && crate::text::is_fzf_ascii_whitespace(line[i]) {
                i += 1;
            }
            if i == n {
                return;
            }
            // Leading whitespace attaches to token 0 when at least one non-whitespace byte follows.
            let mut start = 0usize;
            loop {
                while i < n && !crate::text::is_fzf_ascii_whitespace(line[i]) {
                    i += 1;
                }
                let content_end = i;
                while i < n && crate::text::is_fzf_ascii_whitespace(line[i]) {
                    i += 1;
                }
                out.push(TokenSpan {
                    start,
                    end: i,
                    content_end,
                });
                if i >= n {
                    break;
                }
                start = i;
            }
        }
        FieldDelimiter::Byte(d) => tokenize_byte_into(line, *d, out),
        FieldDelimiter::Literal(pat) => {
            let m = pat.len();
            if m == 0 {
                out.push(TokenSpan {
                    start: 0,
                    end: n,
                    content_end: n,
                });
                return;
            }
            if m == 1 {
                tokenize_byte_into(line, pat[0], out);
                return;
            }
            let mut pos = 0usize;
            while let Some(rel) = simd::find_subslice(&line[pos..], pat, true) {
                let delim_pos = pos + rel;
                out.push(TokenSpan {
                    start: pos,
                    end: delim_pos + m,
                    content_end: delim_pos,
                });
                pos = delim_pos + m;
            }
            out.push(TokenSpan {
                start: pos,
                end: n,
                content_end: n,
            });
        }
        FieldDelimiter::CharClass(set) => {
            if set.is_empty() {
                out.push(TokenSpan {
                    start: 0,
                    end: n,
                    content_end: n,
                });
                return;
            }
            if set.len() == 1 {
                tokenize_byte_into(line, set[0], out);
                return;
            }
            let mut mask = [0u64; 4];
            for &b in set {
                mask[(b >> 6) as usize] |= 1u64 << (b & 63);
            }
            let mut pos = 0usize;
            let mut i = 0usize;
            while i < n {
                let b = line[i];
                if (mask[(b >> 6) as usize] & (1u64 << (b & 63))) != 0 {
                    let step = if b < 0x80 {
                        1
                    } else {
                        utf8_char_step(&line[i..])
                    };
                    out.push(TokenSpan {
                        start: pos,
                        end: i + step,
                        content_end: i,
                    });
                    i += step;
                    pos = i;
                } else {
                    i += 1;
                }
            }
            out.push(TokenSpan {
                start: pos,
                end: n,
                content_end: n,
            });
        }
    }
}

/// Applies `--with-nth` projection into `scratch`, returning `line` directly (zero copy) when
/// `transform.with_nth` is empty.
pub fn apply_with_nth_into<'a>(
    line: &'a [u8],
    transform: &FieldTransform,
    tokens: &mut Vec<TokenSpan>,
    scratch: &'a mut Vec<u8>,
) -> &'a [u8] {
    if transform.with_nth.is_empty() {
        return line;
    }
    tokenize_into(line, &transform.delimiter, tokens);
    scratch.clear();
    let num = tokens.len();
    for &range in &transform.with_nth {
        if let Some((lo, hi)) = range.resolve(num) {
            scratch.extend_from_slice(&line[tokens[lo].start..tokens[hi].end]);
        }
    }
    scratch.as_slice()
}

/// Resolves `--nth` field slices into `out_slices` (each using `content_end` to exclude the
/// trailing delimiter of the range). When `transform.nth` is empty, pushes `(0, text.len())`
/// without tokenizing.
pub fn nth_ranges_into(
    text: &[u8],
    transform: &FieldTransform,
    tokens: &mut Vec<TokenSpan>,
    out_slices: &mut Vec<(usize, usize)>,
) {
    out_slices.clear();
    if transform.nth.is_empty() {
        out_slices.push((0, text.len()));
        return;
    }
    tokenize_into(text, &transform.delimiter, tokens);
    let num = tokens.len();
    for &range in &transform.nth {
        if let Some((lo, hi)) = range.resolve(num) {
            out_slices.push((tokens[lo].start, tokens[hi].content_end));
        }
    }
}

/// Builds a single-term positive `QueryPlan` for multi-range evaluation when `plan.forward` is
/// `false` or position traceback is required.
fn single_positive_plan(term: &Term, literal: bool, forward: bool) -> QueryPlan {
    let mut pos = term.clone();
    pos.inverse = false;
    QueryPlan {
        clauses: vec![OrClause { terms: vec![pos] }],
        literal,
        forward,
    }
}

#[inline]
fn rune_offset(text: &[u8], byte_off: usize) -> usize {
    if byte_off == 0 {
        return 0;
    }
    let prefix = &text[..byte_off];
    if simd::is_all_ascii(prefix) {
        byte_off
    } else {
        crate::text::count_lossy_runes(prefix)
    }
}

#[inline]
fn shift_term_match(mut tm: TermMatch, rune_lo: usize) -> TermMatch {
    if tm.begin < tm.end {
        let off = rune_lo.min(u32::MAX as usize) as u32;
        tm.begin = tm.begin.saturating_add(off);
        tm.end = tm.end.saturating_add(off);
        tm.min_end = tm.min_end.saturating_add(off);
    }
    tm
}

#[inline]
fn term_match_as_trace(tm: TermMatch) -> MatchTrace {
    MatchTrace {
        score: tm.score,
        begin: tm.begin as usize,
        end: tm.end as usize,
        positions: Vec::new(),
    }
}

struct NthEvalCtx<'a> {
    plan: &'a QueryPlan,
    text: &'a [u8],
    transform: &'a FieldTransform,
    scheme: ScoreScheme,
    evaluator: &'a dyn PlanEvaluator,
}

fn best_positive_term<const TRACE: bool>(
    ctx: &NthEvalCtx<'_>,
    term: &Term,
    ranges: &[(usize, usize)],
    scratch: &mut MatcherScratch,
) -> Option<(usize, MatchTrace)> {
    let single = (TRACE || !ctx.plan.forward)
        .then(|| single_positive_plan(term, ctx.plan.literal, ctx.plan.forward));
    let mut best: Option<(usize, MatchTrace)> = None;

    for &(lo, hi) in ranges {
        let slice = &ctx.text[lo..hi];
        let candidate = match (&single, TRACE) {
            (Some(p), true) => ctx.evaluator.eval_plan_trace(p, slice, ctx.scheme, scratch),
            (Some(p), false) => ctx
                .evaluator
                .eval_plan(p, slice, ctx.scheme, scratch)
                .map(term_match_as_trace),
            (None, _) => ctx
                .evaluator
                .match_term(term, slice, ctx.scheme, ctx.plan.literal, scratch)
                .map(term_match_as_trace),
        };
        if let Some(tr) = candidate {
            if best.as_ref().is_none_or(|(_, b)| tr.score > b.score) {
                best = Some((lo, tr));
            }
        }
    }
    best
}

fn eval_nth_impl<const TRACE: bool>(
    ctx: &NthEvalCtx<'_>,
    scratch: &mut MatcherScratch,
    tokens: &mut Vec<TokenSpan>,
    ranges: &mut Vec<(usize, usize)>,
) -> Option<(MatchTrace, usize)> {
    if ctx.plan.is_empty() {
        return Some((
            MatchTrace {
                score: 0,
                begin: 0,
                end: 0,
                positions: Vec::new(),
            },
            0,
        ));
    }

    nth_ranges_into(ctx.text, ctx.transform, tokens, ranges);

    if ranges.is_empty() {
        // With zero slices, negated terms hold vacuously and positive terms fail.
        let all_clauses_satisfied = ctx
            .plan
            .clauses
            .iter()
            .all(|c| c.terms.iter().any(|t| t.inverse));
        return if all_clauses_satisfied {
            Some((
                MatchTrace {
                    score: 0,
                    begin: 0,
                    end: 0,
                    positions: Vec::new(),
                },
                0,
            ))
        } else {
            None
        };
    }

    if ranges.len() == 1 {
        let (lo, hi) = ranges[0];
        let slice = &ctx.text[lo..hi];
        if TRACE {
            let mut tr = ctx
                .evaluator
                .eval_plan_trace(ctx.plan, slice, ctx.scheme, scratch)?;
            if lo != 0 && (!tr.positions.is_empty() || tr.begin < tr.end) {
                let rune_lo = rune_offset(ctx.text, lo);
                tr.begin += rune_lo;
                tr.end += rune_lo;
                for p in &mut tr.positions {
                    *p += lo;
                }
            }
            let end = tr.end;
            return Some((tr, end));
        }
        let tm = ctx
            .evaluator
            .eval_plan(ctx.plan, slice, ctx.scheme, scratch)?;
        let shifted = if lo != 0 {
            shift_term_match(tm, rune_offset(ctx.text, lo))
        } else {
            tm
        };
        return Some((term_match_as_trace(shifted), shifted.min_end as usize));
    }

    let mut total_score: i32 = 0;
    let mut min_begin: usize = usize::MAX;
    let mut min_end: usize = usize::MAX;
    let mut max_end: usize = 0;
    let mut any_positive = false;
    let mut positions: Vec<usize> = Vec::new();

    for clause in &ctx.plan.clauses {
        let mut clause_matched = false;
        for term in &clause.terms {
            if term.inverse {
                let matched_any = ranges.iter().any(|&(lo, hi)| {
                    ctx.evaluator
                        .match_term(
                            term,
                            &ctx.text[lo..hi],
                            ctx.scheme,
                            ctx.plan.literal,
                            scratch,
                        )
                        .is_some()
                });
                if !matched_any {
                    clause_matched = true;
                    break;
                }
            } else if let Some((best_lo, tr)) =
                best_positive_term::<TRACE>(ctx, term, ranges, scratch)
            {
                total_score = total_score.saturating_add(tr.score);
                let has_span = if TRACE {
                    !tr.positions.is_empty() || tr.begin < tr.end
                } else {
                    tr.begin < tr.end
                };
                if has_span {
                    let rune_lo = rune_offset(ctx.text, best_lo);
                    let b = tr.begin.saturating_add(rune_lo);
                    let e = tr.end.saturating_add(rune_lo);
                    if b < min_begin {
                        min_begin = b;
                    }
                    if e < min_end {
                        min_end = e;
                    }
                    if e > max_end {
                        max_end = e;
                    }
                    if TRACE {
                        for p in tr.positions {
                            positions.push(p + best_lo);
                        }
                    }
                    any_positive = true;
                }
                clause_matched = true;
                break;
            }
        }
        if !clause_matched {
            return None;
        }
    }

    if TRACE {
        positions.sort_unstable();
        positions.dedup();
    }

    Some((
        MatchTrace {
            score: total_score,
            begin: if any_positive { min_begin } else { 0 },
            end: if any_positive { max_end } else { 0 },
            positions,
        },
        if any_positive { min_end } else { 0 },
    ))
}

/// Evaluates `plan` against the `--nth` field slices of `text` with `fzf` multi-range semantics.
///
/// Positive terms match the highest-scoring slice across `ranges`; negated terms (`!t`) succeed
/// iff `t` matches none of the slices. Within an `OrClause`, the leftmost matching term wins.
#[allow(clippy::too_many_arguments)]
pub fn eval_plan_on_nth(
    plan: &QueryPlan,
    text: &[u8],
    transform: &FieldTransform,
    scheme: ScoreScheme,
    evaluator: &dyn PlanEvaluator,
    scratch: &mut MatcherScratch,
    tokens: &mut Vec<TokenSpan>,
    ranges: &mut Vec<(usize, usize)>,
) -> Option<TermMatch> {
    let ctx = NthEvalCtx {
        plan,
        text,
        transform,
        scheme,
        evaluator,
    };
    eval_nth_impl::<false>(&ctx, scratch, tokens, ranges).map(|(tr, min_end)| TermMatch {
        score: tr.score,
        begin: tr.begin.min(u32::MAX as usize) as u32,
        end: tr.end.min(u32::MAX as usize) as u32,
        min_end: min_end.min(u32::MAX as usize) as u32,
    })
}

/// Evaluates `plan` against the `--nth` field slices of `text` and collects sorted, deduplicated
/// byte positions in `text` for TUI match highlighting.
#[allow(clippy::too_many_arguments)]
pub fn trace_plan_on_nth(
    plan: &QueryPlan,
    text: &[u8],
    transform: &FieldTransform,
    scheme: ScoreScheme,
    evaluator: &dyn PlanEvaluator,
    scratch: &mut MatcherScratch,
    tokens: &mut Vec<TokenSpan>,
    ranges: &mut Vec<(usize, usize)>,
) -> Option<MatchTrace> {
    let ctx = NthEvalCtx {
        plan,
        text,
        transform,
        scheme,
        evaluator,
    };
    eval_nth_impl::<true>(&ctx, scratch, tokens, ranges).map(|(tr, _)| tr)
}
