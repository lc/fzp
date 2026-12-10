//! `fzp`: pure-Rust `fzf`-compatible fuzzy finder.
//!
//! Module layout:
//!
//! ```text
//! main -> cli -> pipeline -> {walker, ingest, matcher, ranker, tui}
//!                         \-> domain (value types & query AST)
//!                         \-> ports  (trait interfaces)
//! ```
//!
//! Execution paths (selected in `cli::run_from_env`):
//! 1. `-f` on seekable regular-file stdin: `MAP_SHARED` mmap -> parallel work-stealing scan
//!    -> radix rank -> pipelined wave emit.
//! 2. `-f` on piped/stream stdin: persistent worker pool over 1 MiB slabs -> rank -> emit.
//! 3. `-f` live filesystem walk (`--walker-root` / TTY stdin): parallel directory walker
//!    with prefix pruning -> score -> rank -> emit.
//! 4. Interactive TUI: streaming walk or stdin -> incremental refinement cache
//!    -> top-K viewport -> raw `/dev/tty`.

pub mod cli;
pub mod domain;
pub mod ingest;
pub mod matcher;
pub mod pipeline;
pub mod ports;
pub mod ranker;
pub mod tui;
pub mod walker;
