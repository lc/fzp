//! `fzp`: interactive command-line fuzzy finder for files and text.
//!
//! Module layout:
//!
//! ```text
//! main -> cli -> pipeline -> {walker, ingest, matcher, ranker, text, process, tui}
//!                         \-> domain (value types, query AST & UI specs)
//!                         \-> ports  (trait interfaces)
//!                         \-> shell  (zsh/bash/fish integration scripts)
//! ffi  -> {ports, domain, matcher} (C ABI shared library surface)
//! ```
//!
//! Execution paths (selected in `cli::run_from_env`):
//! 1. `-f` on seekable regular-file stdin: `MAP_SHARED` mmap -> parallel work-stealing scan
//!    -> parallel radix rank -> buffered emit.
//! 2. `-f` on piped/stream stdin: persistent worker pool over 1 MiB slabs -> rank -> emit.
//! 3. `-f` live filesystem walk (`--walker-root` / TTY stdin): parallel directory walker
//!    with prefix pruning -> score -> rank -> emit.
//! 4. Interactive TUI: streaming walk or streaming pipe -> incremental refinement cache
//!    -> top-K viewport + async preview -> raw `/dev/tty` (alt-screen or inline `--height`).

pub mod cli;
pub mod domain;
pub mod ffi;
pub mod ingest;
pub mod matcher;
pub mod pipeline;
pub mod ports;
pub mod process;
pub mod ranker;
pub mod shell;
#[cfg(unix)]
pub(crate) mod sys_poll;
pub mod text;
pub mod tui;
pub mod walker;
