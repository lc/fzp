//! `--preview` and `--bind` command template expansion with POSIX shell quoting and RAII
//! temporary file management for `{f}` / `{+f}` placeholders.

use std::borrow::Cow;
use std::io::Write;
#[cfg(unix)]
use std::os::unix::fs::OpenOptionsExt;
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};

use crate::domain::{FieldDelimiter, FieldRange};
use crate::matcher::simd;

use super::ansi::strip_ansi_cow;
use super::fields::{parse_field_ranges, tokenize_into, TokenSpan};

static TEMP_FILE_SEQ: AtomicU64 = AtomicU64::new(0);

/// Inputs available when expanding a `--preview` or `--bind` command template.
#[derive(Debug)]
pub struct PlaceholderContext<'a> {
    pub query: &'a str,
    pub current: Option<(u32, &'a [u8])>,
    pub selected: &'a [(u32, &'a [u8])],
    pub delimiter: &'a FieldDelimiter,
    pub ansi: bool,
}

/// Expanded shell command together with any temporary files created for `{f}` / `{+f}`.
/// All temporary files are unlinked automatically when this value is dropped.
#[derive(Debug)]
pub struct ExpandedCommand {
    pub command: String,
    temp_files: Vec<PathBuf>,
}

impl ExpandedCommand {
    /// Returns the paths of temporary files owned by this expanded command.
    pub fn temp_files(&self) -> &[PathBuf] {
        &self.temp_files
    }
}

impl Drop for ExpandedCommand {
    fn drop(&mut self) {
        for path in &self.temp_files {
            let _ = std::fs::remove_file(path);
        }
    }
}

/// Quotes `bytes` as a single POSIX shell argument (`'...'`, escaping interior `'` as `'\''`).
/// Strips interior NUL bytes so expanded arguments never fail `Command::spawn` with `InvalidInput`.
/// Invalid UTF-8 bytes are replaced with U+FFFD so quoting never panics.
pub fn shell_quote_posix(bytes: &[u8]) -> String {
    let text = String::from_utf8_lossy(bytes);
    let mut out = String::with_capacity(text.len() + 2);
    out.push('\'');
    for ch in text.chars() {
        match ch {
            '\0' => {}
            '\'' => out.push_str("'\\''"),
            c => out.push(c),
        }
    }
    out.push('\'');
    out
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum PlaceholderTarget {
    Item(Option<Vec<FieldRange>>),
    Query(Option<Vec<FieldRange>>),
    Index,
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct PlaceholderSpec {
    multi: bool,
    raw: bool,
    preserve_space: bool,
    to_file: bool,
    target: PlaceholderTarget,
}

/// Parses the interior of `{...}` into a `PlaceholderSpec`, returning `None` for non-placeholder
/// shell expressions (e.g. `awk '{print $1}'` or `${VAR}`) so they stay untouched.
fn parse_placeholder(inner: &str) -> Option<PlaceholderSpec> {
    let mut s = inner;
    let mut multi = false;
    let mut raw = false;
    let mut preserve_space = false;
    let mut to_file = false;

    if let Some(rest) = s.strip_prefix('+') {
        multi = true;
        s = rest;
    }

    // Consume leading modifier flags (`r`, `s`, `f`), rejecting duplicates.
    loop {
        match s.as_bytes().first().copied() {
            Some(b'r') if !raw => {
                raw = true;
                s = &s[1..];
            }
            Some(b's') if !preserve_space => {
                preserve_space = true;
                s = &s[1..];
            }
            Some(b'f') if !to_file => {
                to_file = true;
                s = &s[1..];
            }
            _ => break,
        }
    }

    if s.is_empty() {
        return Some(PlaceholderSpec {
            multi,
            raw,
            preserve_space,
            to_file,
            target: PlaceholderTarget::Item(None),
        });
    }

    // Consume trailing modifier flags for forms such as `{1f}`, `{1s}`, `{qf}`, `{nf}`.
    loop {
        match s.as_bytes().last().copied() {
            Some(b'r') if !raw => {
                raw = true;
                s = &s[..s.len() - 1];
            }
            Some(b's') if !preserve_space => {
                preserve_space = true;
                s = &s[..s.len() - 1];
            }
            Some(b'f') if !to_file => {
                to_file = true;
                s = &s[..s.len() - 1];
            }
            _ => break,
        }
    }

    if s == "n" {
        if preserve_space {
            return None;
        }
        return Some(PlaceholderSpec {
            multi,
            raw,
            preserve_space: false,
            to_file,
            target: PlaceholderTarget::Index,
        });
    }

    if s == "q" {
        if multi {
            return None;
        }
        return Some(PlaceholderSpec {
            multi: false,
            raw,
            preserve_space,
            to_file,
            target: PlaceholderTarget::Query(None),
        });
    }

    if let Some(range_str) = s.strip_prefix("q:") {
        if multi {
            return None;
        }
        let ranges = parse_field_ranges(range_str).ok()?;
        return Some(PlaceholderSpec {
            multi: false,
            raw,
            preserve_space,
            to_file,
            target: PlaceholderTarget::Query(Some(ranges)),
        });
    }

    let ranges = parse_field_ranges(s).ok()?;
    Some(PlaceholderSpec {
        multi,
        raw,
        preserve_space,
        to_file,
        target: PlaceholderTarget::Item(Some(ranges)),
    })
}

fn trim_ascii_whitespace(bytes: &[u8]) -> &[u8] {
    let mut start = 0usize;
    let mut end = bytes.len();
    while start < end && bytes[start].is_ascii_whitespace() {
        start += 1;
    }
    while end > start && bytes[end - 1].is_ascii_whitespace() {
        end -= 1;
    }
    &bytes[start..end]
}

/// Trims leading and trailing whitespace from `bytes` (Unicode-aware when non-ASCII valid UTF-8).
fn trim_whitespace_bytes(bytes: &[u8]) -> &[u8] {
    if simd::is_all_ascii(bytes) {
        return trim_ascii_whitespace(bytes);
    }
    match std::str::from_utf8(bytes) {
        Ok(s) => s.trim().as_bytes(),
        Err(_) => trim_ascii_whitespace(bytes),
    }
}

fn extract_ranges_from_bytes(
    bytes: &[u8],
    ranges: Option<&[FieldRange]>,
    delimiter: &FieldDelimiter,
    preserve_space: bool,
    tokens: &mut Vec<TokenSpan>,
) -> Vec<u8> {
    let Some(ranges) = ranges else {
        return bytes.to_vec();
    };

    tokenize_into(bytes, delimiter, tokens);
    let num = tokens.len();
    let mut resolved = Vec::with_capacity(ranges.len());
    for &r in ranges {
        if let Some(pair) = r.resolve(num) {
            resolved.push(pair);
        }
    }

    let is_ws = matches!(delimiter, FieldDelimiter::Whitespace);
    let mut buf = Vec::new();
    for (idx, &(lo, hi)) in resolved.iter().enumerate() {
        let mut start = tokens[lo].start;
        // Under whitespace tokenization, `tokenize_into` attaches leading whitespace to
        // token 0, whereas `fzf` excludes leading whitespace before field 1 even with `s`.
        if is_ws && lo == 0 {
            let limit = tokens[0].content_end;
            while start < limit && bytes[start].is_ascii_whitespace() {
                start += 1;
            }
        }
        // Keep interior delimiters between selected ranges, and preserve trailing whitespace
        // under `FieldDelimiter::Whitespace` when `preserve_space` (`s`) is set.
        let end = if idx + 1 < resolved.len() || (preserve_space && is_ws) {
            tokens[hi].end
        } else {
            tokens[hi].content_end
        };
        buf.extend_from_slice(&bytes[start..end]);
    }

    if preserve_space {
        buf
    } else {
        trim_whitespace_bytes(&buf).to_vec()
    }
}

fn extract_item_bytes(
    raw: &[u8],
    ranges: Option<&[FieldRange]>,
    delimiter: &FieldDelimiter,
    ansi: bool,
    preserve_space: bool,
    tokens: &mut Vec<TokenSpan>,
) -> Vec<u8> {
    let clean: Cow<'_, [u8]> = if ansi {
        strip_ansi_cow(raw)
    } else {
        Cow::Borrowed(raw)
    };
    extract_ranges_from_bytes(clean.as_ref(), ranges, delimiter, preserve_space, tokens)
}

fn append_formatted(bytes: &[u8], raw: bool, out: &mut String) {
    if raw {
        let text = String::from_utf8_lossy(bytes);
        if text.contains('\0') {
            for part in text.split('\0') {
                out.push_str(part);
            }
        } else {
            out.push_str(&text);
        }
    } else {
        out.push_str(&shell_quote_posix(bytes));
    }
}

fn create_temp_file(content: &[u8], temp_files: &mut Vec<PathBuf>) -> Option<PathBuf> {
    let dir = std::env::temp_dir();
    let pid = std::process::id();
    for _ in 0..64 {
        let seq = TEMP_FILE_SEQ.fetch_add(1, Ordering::Relaxed);
        let path = dir.join(format!("fzp-preview-{pid}-{seq}"));
        let mut opts = std::fs::OpenOptions::new();
        opts.write(true).create_new(true);
        #[cfg(unix)]
        {
            opts.mode(0o600);
        }
        match opts.open(&path) {
            Ok(mut file) => {
                if file.write_all(content).is_err() {
                    drop(file);
                    let _ = std::fs::remove_file(&path);
                    return None;
                }
                temp_files.push(path.clone());
                return Some(path);
            }
            Err(err) if err.kind() == std::io::ErrorKind::AlreadyExists => continue,
            Err(_) => return None,
        }
    }
    None
}

fn write_temp_and_append(
    content: &[u8],
    raw: bool,
    temp_files: &mut Vec<PathBuf>,
    out: &mut String,
) {
    if let Some(path) = create_temp_file(content, temp_files) {
        let path_str = path.to_string_lossy();
        append_formatted(path_str.as_bytes(), raw, out);
    } else if !raw {
        out.push_str("''");
    }
}

fn expand_item_list<FWrite>(
    spec: &PlaceholderSpec,
    ctx: &PlaceholderContext<'_>,
    temp_files: &mut Vec<PathBuf>,
    out: &mut String,
    mut write_item: FWrite,
) where
    FWrite: FnMut((u32, &[u8]), &mut Vec<u8>),
{
    let single_buf: [(u32, &[u8]); 1];
    let items: &[(u32, &[u8])] = if spec.multi && !ctx.selected.is_empty() {
        ctx.selected
    } else if let Some(cur) = ctx.current {
        single_buf = [cur];
        &single_buf
    } else {
        &[]
    };

    if spec.to_file {
        let mut content = Vec::new();
        for &item in items {
            write_item(item, &mut content);
            content.push(b'\n');
        }
        write_temp_and_append(&content, spec.raw, temp_files, out);
    } else if items.is_empty() {
        if !spec.raw {
            out.push_str("''");
        }
    } else {
        // `{n}` / `{+n}` emit bare decimal indices (unquoted), matching `fzf`.
        let emit_raw = spec.raw || matches!(spec.target, PlaceholderTarget::Index);
        let mut val = Vec::new();
        for (i, &item) in items.iter().enumerate() {
            if i > 0 {
                out.push(' ');
            }
            val.clear();
            write_item(item, &mut val);
            append_formatted(&val, emit_raw, out);
        }
    }
}

fn expand_spec(
    spec: &PlaceholderSpec,
    ctx: &PlaceholderContext<'_>,
    tokens: &mut Vec<TokenSpan>,
    temp_files: &mut Vec<PathBuf>,
    out: &mut String,
) {
    match &spec.target {
        PlaceholderTarget::Query(ranges_opt) => {
            // Query field indexing always tokenizes on whitespace regardless of `-d`.
            let val = extract_ranges_from_bytes(
                ctx.query.as_bytes(),
                ranges_opt.as_deref(),
                &FieldDelimiter::Whitespace,
                spec.preserve_space,
                tokens,
            );
            if spec.to_file {
                let mut content = val;
                if !content.is_empty() {
                    content.push(b'\n');
                }
                write_temp_and_append(&content, spec.raw, temp_files, out);
            } else {
                append_formatted(&val, spec.raw, out);
            }
        }
        PlaceholderTarget::Index => {
            expand_item_list(spec, ctx, temp_files, out, |(idx, _), dst| {
                let _ = write!(dst, "{idx}");
            });
        }
        PlaceholderTarget::Item(ranges_opt) => {
            expand_item_list(spec, ctx, temp_files, out, |(_, raw_bytes), dst| {
                let val = extract_item_bytes(
                    raw_bytes,
                    ranges_opt.as_deref(),
                    ctx.delimiter,
                    ctx.ansi,
                    spec.preserve_space,
                    tokens,
                );
                dst.extend_from_slice(&val);
            });
        }
    }
}

/// Dynamic inputs referenced by a placeholder template (`{q...}` or `{+...}`).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct TemplateDependencies {
    pub uses_query: bool,
    pub uses_selected: bool,
    pub uses_current: bool,
}

/// Scans `template` for valid placeholders referencing the query or multi-select items,
/// respecting backslash escaping (`\{q}`, `\\{q}`).
pub fn template_dependencies(template: &str) -> TemplateDependencies {
    let bytes = template.as_bytes();
    let n = bytes.len();
    let mut deps = TemplateDependencies::default();
    let mut i = 0usize;

    while i < n {
        let b = bytes[i];
        if b == b'\\' {
            let mut bs_end = i;
            while bs_end < n && bytes[bs_end] == b'\\' {
                bs_end += 1;
            }
            if let Some((close_idx, spec)) = find_recognized_placeholder(template, bs_end) {
                if (bs_end - i).is_multiple_of(2) {
                    record_spec_dependencies(&spec, &mut deps);
                }
                i = close_idx + 1;
                continue;
            }
            i = bs_end;
            continue;
        }
        if b == b'{' {
            if let Some((close_idx, spec)) = find_recognized_placeholder(template, i) {
                record_spec_dependencies(&spec, &mut deps);
                i = close_idx + 1;
                continue;
            }
            i += 1;
            continue;
        }
        let ch = template[i..].chars().next().unwrap();
        i += ch.len_utf8();
    }

    deps
}

fn record_spec_dependencies(spec: &PlaceholderSpec, deps: &mut TemplateDependencies) {
    if spec.multi {
        deps.uses_selected = true;
    } else if matches!(
        spec.target,
        PlaceholderTarget::Item(_) | PlaceholderTarget::Index
    ) {
        deps.uses_current = true;
    }
    if matches!(spec.target, PlaceholderTarget::Query(_)) {
        deps.uses_query = true;
    }
}

fn find_recognized_placeholder(
    template: &str,
    open_idx: usize,
) -> Option<(usize, PlaceholderSpec)> {
    let bytes = template.as_bytes();
    if open_idx >= bytes.len() || bytes[open_idx] != b'{' {
        return None;
    }
    let mut j = open_idx + 1;
    while j < bytes.len() {
        match bytes[j] {
            b'}' => {
                let inner = &template[open_idx + 1..j];
                let spec = parse_placeholder(inner)?;
                return Some((j, spec));
            }
            b'{' | b'\n' => return None,
            _ => j += 1,
        }
    }
    None
}

/// Expands `fzf`-compatible placeholders in `template` using `ctx`.
///
/// Supports `{}`, `{q}`, `{n}`, `{+}`, `{+n}`, field ranges (`{1}`, `{2..}`, `{-1}`, `{1,3}`),
/// modifier flags (`r`, `s`, `f`, `+`), and backslash-escaped placeholders (`\{}`, `\\{}`).
/// Non-placeholder brace expressions and backslashes before non-placeholders stay verbatim.
pub fn expand_template(template: &str, ctx: &PlaceholderContext<'_>) -> ExpandedCommand {
    let bytes = template.as_bytes();
    let n = bytes.len();
    let mut out = String::with_capacity(n + 32);
    let mut temp_files = Vec::new();
    let mut tokens = Vec::new();
    let mut i = 0usize;

    while i < n {
        let b = bytes[i];
        if b == b'\\' {
            let mut bs_end = i;
            while bs_end < n && bytes[bs_end] == b'\\' {
                bs_end += 1;
            }
            let bs_count = bs_end - i;
            if let Some((close_idx, spec)) = find_recognized_placeholder(template, bs_end) {
                for _ in 0..(bs_count / 2) {
                    out.push('\\');
                }
                if bs_count % 2 == 1 {
                    out.push_str(&template[bs_end..=close_idx]);
                } else {
                    expand_spec(&spec, ctx, &mut tokens, &mut temp_files, &mut out);
                }
                i = close_idx + 1;
                continue;
            }
            out.push_str(&template[i..bs_end]);
            i = bs_end;
            continue;
        }
        if b == b'{' {
            if let Some((close_idx, spec)) = find_recognized_placeholder(template, i) {
                expand_spec(&spec, ctx, &mut tokens, &mut temp_files, &mut out);
                i = close_idx + 1;
                continue;
            }
            out.push('{');
            i += 1;
            continue;
        }

        let ch = template[i..].chars().next().unwrap();
        out.push(ch);
        i += ch.len_utf8();
    }

    ExpandedCommand {
        command: out,
        temp_files,
    }
}
