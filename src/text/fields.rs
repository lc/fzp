//! Field delimiter parsing, tokenization, `--with-nth` projection, and `--nth` query evaluation.

use crate::domain::{FieldDelimiter, FieldRange, FieldTransform};
use crate::matcher::simd;

pub use super::fields_eval::{
    eval_plan_on_nth, eval_plan_on_precomputed_ranges, rune_offset, trace_plan_on_nth,
};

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
