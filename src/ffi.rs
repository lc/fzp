// slop-audit: ignore[scattered-unsafe] -- zero-dependency crate isolates C ABI, POSIX FFI, SIMD intrinsics, and parallel radix scatter per domain module
//! C ABI surface for embedding `fzp`'s fuzzy matcher as a shared library (`libfzp`).
//!
//! Build the standalone shared library with:
//! `cargo rustc --lib --release --crate-type cdylib`
//!
//! Handle ownership and thread safety:
//! - `FzpContext` owns reusable `MatcherScratch` buffers and is NOT thread-safe; callers must
//!   use one context per thread or serialize access externally.
//! - `FzpPlan` is immutable after compilation and pairs a compiled `QueryPlan` with its
//!   `ScoreScheme`; it may be shared read-only across threads while alive.
//! - Every non-null handle returned by `fzp_context_new` or `fzp_plan_compile` must be released
//!   once with `fzp_context_free` or `fzp_plan_free`.
//!
//! Return-value conventions:
//! - `fzp_plan_score` returns a non-negative `fzp` score (`>= 0`, where `0` is a valid match for
//!   empty queries and pure negations such as `!foo`), `FZP_NO_MATCH` (`-1`) on mismatch, or
//!   `FZP_ERR_INVALID_ARG` (`-2`) on invalid arguments.
//! - `fzp_plan_positions` writes sorted, deduplicated 0-based UTF-8 byte offsets of matched
//!   character starts into `out_positions[..out_cap]` and returns the full matched character count
//!   (`>= 0`, which may exceed `out_cap` on truncation), `FZP_NO_MATCH` (`-1`) on mismatch, or
//!   `FZP_ERR_INVALID_ARG` (`-2`) on invalid arguments.

use std::ptr;

use crate::domain::{CaseMode, QueryPlan, ScoreScheme, SearchConfig};
use crate::matcher::simd::is_all_ascii;
use crate::matcher::{FzfQueryCompiler, FzfV2Evaluator};
use crate::ports::{MatcherScratch, PlanEvaluator, QueryCompiler};

/// Return code indicating the candidate did not match the compiled query plan.
pub const FZP_NO_MATCH: i32 = -1;

/// Return code indicating a null handle, misaligned pointer, out-of-range length, or invalid output buffer.
pub const FZP_ERR_INVALID_ARG: i32 = -2;

/// Scoring scheme discriminant matching [`ScoreScheme::Default`].
pub const FZP_SCHEME_DEFAULT: u8 = 0;

/// Scoring scheme discriminant matching [`ScoreScheme::Path`].
pub const FZP_SCHEME_PATH: u8 = 1;

/// Scoring scheme discriminant matching [`ScoreScheme::History`].
pub const FZP_SCHEME_HISTORY: u8 = 2;

/// Case-sensitivity discriminant matching [`CaseMode::Smart`].
pub const FZP_CASE_SMART: u8 = 0;

/// Case-sensitivity discriminant matching [`CaseMode::Ignore`].
pub const FZP_CASE_IGNORE: u8 = 1;

/// Case-sensitivity discriminant matching [`CaseMode::Respect`].
pub const FZP_CASE_RESPECT: u8 = 2;

/// Initial per-context scratch vector capacity covering typical file paths without reallocation.
const DEFAULT_SCRATCH_CAPACITY: usize = 256;

/// Opaque per-caller matcher context owning reusable [`MatcherScratch`] buffers.
pub struct FzpContext {
    scratch: MatcherScratch,
}

/// Opaque immutable compiled query plan paired with its [`ScoreScheme`].
pub struct FzpPlan {
    plan: QueryPlan,
    scheme: ScoreScheme,
}

/// C ABI options controlling query compilation and scoring behavior.
///
/// Every field is a 1-byte integer discriminant validated explicitly at the FFI boundary so
/// unvalidated bytes from foreign callers can never inhabit an invalid Rust enum or `bool`.
#[repr(C)]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct FzpOptions {
    /// `FZP_SCHEME_DEFAULT` (0), `FZP_SCHEME_PATH` (1), or `FZP_SCHEME_HISTORY` (2).
    pub scheme: u8,
    /// `FZP_CASE_SMART` (0), `FZP_CASE_IGNORE` (1), or `FZP_CASE_RESPECT` (2).
    pub case_mode: u8,
    /// `1` for `fzf` extended-search syntax, `0` to treat the full query as a single term.
    pub extended: u8,
    /// `1` to default terms to exact substring matching, `0` for fuzzy matching.
    pub exact_default: u8,
    /// `1` to disable Latin diacritic folding, `0` to fold Latin diacritics.
    pub literal: u8,
}

const _: () = {
    assert!(std::mem::size_of::<FzpOptions>() == 5);
    assert!(std::mem::align_of::<FzpOptions>() == 1);
};

impl Default for FzpOptions {
    fn default() -> Self {
        Self {
            scheme: FZP_SCHEME_DEFAULT,
            case_mode: FZP_CASE_SMART,
            extended: 1,
            exact_default: 0,
            literal: 0,
        }
    }
}

fn decode_flag(raw: u8) -> Result<bool, ()> {
    match raw {
        0 => Ok(false),
        1 => Ok(true),
        _ => Err(()),
    }
}

fn decode_options(raw: FzpOptions) -> Result<SearchConfig, ()> {
    let scheme = match raw.scheme {
        FZP_SCHEME_DEFAULT => ScoreScheme::Default,
        FZP_SCHEME_PATH => ScoreScheme::Path,
        FZP_SCHEME_HISTORY => ScoreScheme::History,
        _ => return Err(()),
    };
    let case_mode = match raw.case_mode {
        FZP_CASE_SMART => CaseMode::Smart,
        FZP_CASE_IGNORE => CaseMode::Ignore,
        FZP_CASE_RESPECT => CaseMode::Respect,
        _ => return Err(()),
    };
    let extended = decode_flag(raw.extended)?;
    let exact_default = decode_flag(raw.exact_default)?;
    let literal = decode_flag(raw.literal)?;

    Ok(SearchConfig {
        scheme,
        case_mode,
        extended,
        exact_default,
        literal,
        ..SearchConfig::default()
    })
}

/// Converts a foreign `(ptr, len)` byte pair into a shared slice, rejecting null non-empty
/// pointers and lengths exceeding `isize::MAX`.
///
/// # Safety
/// When `len > 0`, `ptr` must point to `len` initialized bytes within a single allocated object
/// readable for lifetime `'a`.
unsafe fn raw_bytes<'a>(ptr: *const u8, len: usize) -> Result<&'a [u8], ()> {
    if len == 0 {
        return Ok(&[]);
    }
    if ptr.is_null() || len > isize::MAX as usize {
        return Err(());
    }
    // SAFETY: `len > 0`, `ptr` is non-null, `len <= isize::MAX` (so total byte span fits in
    // `isize::MAX`), `u8` has alignment 1, and caller guarantees `ptr[..len]` points to
    // initialized bytes within a single allocated object readable for `'a`.
    Ok(unsafe { std::slice::from_raw_parts(ptr, len) })
}

/// Returns default compilation options (`Default` scheme, `Smart` case, extended syntax enabled).
#[no_mangle]
pub extern "C" fn fzp_options_default() -> FzpOptions {
    FzpOptions::default()
}

/// Allocates a new matcher context owning reusable scratch workspace.
///
/// The returned pointer must be freed with [`fzp_context_free`].
#[no_mangle]
pub extern "C" fn fzp_context_new() -> *mut FzpContext {
    let ctx = Box::new(FzpContext {
        scratch: MatcherScratch::with_capacity(DEFAULT_SCRATCH_CAPACITY),
    });
    Box::into_raw(ctx)
}

/// Releases a matcher context created by [`fzp_context_new`]. Null is a no-op.
///
/// # Safety
/// `ctx` must be either null or a live pointer previously returned by [`fzp_context_new`] that
/// has not already been freed and is not concurrently accessed elsewhere.
#[no_mangle]
pub unsafe extern "C" fn fzp_context_free(ctx: *mut FzpContext) {
    if ctx.is_null() || !ctx.is_aligned() {
        return;
    }
    // SAFETY: `ctx` is non-null, aligned, and per caller contract uniquely owns a `Box<FzpContext>`
    // previously produced by `Box::into_raw` in `fzp_context_new`.
    unsafe {
        drop(Box::from_raw(ctx));
    }
}

/// Compiles a UTF-8 `query` string into an immutable [`FzpPlan`].
///
/// Passing `opts == null` selects [`fzp_options_default`]. Passing `query == null` with
/// `query_len == 0` compiles an empty query plan that matches every candidate with score `0`.
/// Returns null if `ctx` is null/misaligned, `(query, query_len)` is invalid or non-UTF-8, or
/// any field in `*opts` has an out-of-range discriminant.
///
/// # Safety
/// - `ctx` must be null or a live pointer returned by [`fzp_context_new`] not concurrently mutated.
/// - When `query_len > 0`, `query` must point to `query_len` initialized bytes within a single
///   allocated object readable for the call duration.
/// - When `opts` is non-null, it must point to an initialized [`FzpOptions`] value.
#[no_mangle]
pub unsafe extern "C" fn fzp_plan_compile(
    ctx: *const FzpContext,
    query: *const u8,
    query_len: usize,
    opts: *const FzpOptions,
) -> *mut FzpPlan {
    if ctx.is_null() || !ctx.is_aligned() {
        return ptr::null_mut();
    }
    // SAFETY: Caller guarantees `query[..query_len]` points to initialized bytes within a single
    // allocated object when `query_len > 0`; `raw_bytes` rejects null non-empty pointers and
    // lengths exceeding `isize::MAX`.
    let Ok(query_bytes) = (unsafe { raw_bytes(query, query_len) }) else {
        return ptr::null_mut();
    };
    let Ok(query_str) = std::str::from_utf8(query_bytes) else {
        return ptr::null_mut();
    };

    let config = if opts.is_null() {
        SearchConfig::default()
    } else {
        // SAFETY: `opts` is non-null, `FzpOptions` has alignment 1 (all `u8` fields), and every
        // bit pattern of its five `u8` fields is valid to read before discriminant validation.
        let raw_opts = unsafe { *opts };
        match decode_options(raw_opts) {
            Ok(cfg) => cfg,
            Err(()) => return ptr::null_mut(),
        }
    };

    let plan = FzfQueryCompiler.compile(query_str, &config);
    Box::into_raw(Box::new(FzpPlan {
        plan,
        scheme: config.scheme,
    }))
}

/// Releases a compiled query plan created by [`fzp_plan_compile`]. Null is a no-op.
///
/// # Safety
/// `plan` must be either null or a live pointer previously returned by [`fzp_plan_compile`] that
/// has not already been freed and is not concurrently read elsewhere.
#[no_mangle]
pub unsafe extern "C" fn fzp_plan_free(plan: *mut FzpPlan) {
    if plan.is_null() || !plan.is_aligned() {
        return;
    }
    // SAFETY: `plan` is non-null, aligned, and per caller contract uniquely owns a `Box<FzpPlan>`
    // previously produced by `Box::into_raw` in `fzp_plan_compile`.
    unsafe {
        drop(Box::from_raw(plan));
    }
}

/// Scores candidate `text` against a compiled `plan` using the score-only path (no position
/// traceback or span tracking).
///
/// Arbitrary byte slices (including non-UTF-8 bytes) are accepted and decoded lossily when needed.
/// Returns a score `>= 0` on match (`0` for empty queries and pure negations), [`FZP_NO_MATCH`]
/// (`-1`) on mismatch, or [`FZP_ERR_INVALID_ARG`] (`-2`) on invalid pointers or lengths.
///
/// # Safety
/// - `ctx` must be null or a live, exclusively accessed pointer returned by [`fzp_context_new`].
/// - `plan` must be null or a live pointer returned by [`fzp_plan_compile`].
/// - When `text_len > 0`, `text` must point to `text_len` initialized bytes within a single
///   allocated object readable for the call duration.
#[no_mangle]
pub unsafe extern "C" fn fzp_plan_score(
    ctx: *mut FzpContext,
    plan: *const FzpPlan,
    text: *const u8,
    text_len: usize,
) -> i32 {
    if ctx.is_null() || !ctx.is_aligned() || plan.is_null() || !plan.is_aligned() {
        return FZP_ERR_INVALID_ARG;
    }
    // SAFETY: Caller guarantees `text[..text_len]` points to initialized bytes within a single
    // allocated object when `text_len > 0`; `raw_bytes` rejects null non-empty pointers and
    // lengths exceeding `isize::MAX`.
    let Ok(text_bytes) = (unsafe { raw_bytes(text, text_len) }) else {
        return FZP_ERR_INVALID_ARG;
    };

    // SAFETY: `ctx` is non-null, aligned, and exclusively borrowed for the duration of this call.
    let ctx_ref = unsafe { &mut *ctx };
    // SAFETY: `plan` is non-null, aligned, and points to a live `FzpPlan` disjoint from `ctx`.
    let plan_ref = unsafe { &*plan };

    let is_ascii = is_all_ascii(text_bytes);
    match FzfV2Evaluator.eval_plan_hint(
        &plan_ref.plan,
        text_bytes,
        plan_ref.scheme,
        is_ascii,
        false,
        &mut ctx_ref.scratch,
    ) {
        Some(tm) => tm.score.max(0),
        None => FZP_NO_MATCH,
    }
}

/// Evaluates `plan` against `text` and writes sorted, deduplicated 0-based UTF-8 byte offsets
/// of matched character starts into `out_positions[..out_cap]`.
///
/// Behavior:
/// - Returns the full count of matched character positions (`>= 0`) on match. When the returned
///   count exceeds `out_cap`, the first `out_cap` offsets are written and callers may retry with
///   a buffer of size equal to the return value. Passing `out_positions == null` with
///   `out_cap == 0` queries the required buffer size without writing.
/// - When `out_score` is non-null and the candidate matched, writes the `fzp` score (`>= 0`) to
///   `*out_score`. Leaves `*out_score` untouched on mismatch or error.
/// - Returns [`FZP_NO_MATCH`] (`-1`) if the candidate did not match.
/// - Returns [`FZP_ERR_INVALID_ARG`] (`-2`) if handles are null/misaligned, `text_len` exceeds
///   `i32::MAX` (ensuring every byte offset fits in `u32` and total count fits in `i32`),
///   `out_positions` is null/misaligned while `out_cap > 0`, `out_cap` exceeds the maximum valid
///   `u32` slice length, or `out_score` is non-null and misaligned.
///
/// # Safety
/// - `ctx` must be null or a live, exclusively accessed pointer returned by [`fzp_context_new`].
/// - `plan` must be null or a live pointer returned by [`fzp_plan_compile`].
/// - When `text_len > 0`, `text` must point to `text_len` initialized bytes within a single
///   allocated object readable for the call duration.
/// - When `out_cap > 0`, `out_positions` must point to `out_cap` writable `u32` elements within
///   a single allocated object disjoint from `text` and `out_score`.
/// - When `out_score` is non-null, it must point to a writable `i32` disjoint from both `text`
///   and `out_positions`.
#[no_mangle]
pub unsafe extern "C" fn fzp_plan_positions(
    ctx: *mut FzpContext,
    plan: *const FzpPlan,
    text: *const u8,
    text_len: usize,
    out_positions: *mut u32,
    out_cap: usize,
    out_score: *mut i32,
) -> i32 {
    if ctx.is_null() || !ctx.is_aligned() || plan.is_null() || !plan.is_aligned() {
        return FZP_ERR_INVALID_ARG;
    }
    if text_len > i32::MAX as usize {
        return FZP_ERR_INVALID_ARG;
    }
    if !out_score.is_null() && !out_score.is_aligned() {
        return FZP_ERR_INVALID_ARG;
    }
    let max_u32_cap = (isize::MAX as usize) / std::mem::size_of::<u32>();
    if out_cap > max_u32_cap {
        return FZP_ERR_INVALID_ARG;
    }
    if out_cap > 0 && (out_positions.is_null() || !out_positions.is_aligned()) {
        return FZP_ERR_INVALID_ARG;
    }

    // SAFETY: Caller guarantees `text[..text_len]` points to initialized bytes within a single
    // allocated object when `text_len > 0`; `text_len` is bounded by `i32::MAX <= isize::MAX`
    // and `raw_bytes` rejects null non-empty pointers.
    let Ok(text_bytes) = (unsafe { raw_bytes(text, text_len) }) else {
        return FZP_ERR_INVALID_ARG;
    };

    // SAFETY: `ctx` is non-null, aligned, and exclusively borrowed for this call.
    let ctx_ref = unsafe { &mut *ctx };
    // SAFETY: `plan` is non-null, aligned, and points to a live `FzpPlan` disjoint from `ctx`.
    let plan_ref = unsafe { &*plan };

    let Some(trace) = FzfV2Evaluator.eval_plan_trace(
        &plan_ref.plan,
        text_bytes,
        plan_ref.scheme,
        &mut ctx_ref.scratch,
    ) else {
        return FZP_NO_MATCH;
    };

    if !out_score.is_null() {
        // SAFETY: `out_score` was validated non-null and aligned, and caller guarantees it points
        // to a writable `i32` disjoint from `text` and `out_positions` for this call.
        unsafe {
            *out_score = trace.score.max(0);
        }
    }

    // Every byte offset in `trace.positions` is `< text_len <= i32::MAX`, so `total` fits in `i32`
    // and each offset fits losslessly in `u32`.
    let total = trace.positions.len();
    let to_write = total.min(out_cap);
    if to_write > 0 {
        // SAFETY: `to_write <= out_cap <= isize::MAX / size_of::<u32>()`, and `out_positions` was
        // validated non-null, aligned, and per caller contract writable for `out_cap` elements.
        let out_slice = unsafe { std::slice::from_raw_parts_mut(out_positions, to_write) };
        for (dst, &pos) in out_slice
            .iter_mut()
            .zip(trace.positions.iter().take(to_write))
        {
            *dst = pos as u32;
        }
    }

    i32::try_from(total).unwrap_or(FZP_ERR_INVALID_ARG)
}
