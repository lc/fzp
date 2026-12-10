//! SIMD-accelerated `fzf` V2 Smith-Waterman fuzzy matcher, extended query compiler, and prefix pruner.

mod dp_ascii;
mod dp_ascii_rolling;
mod dp_core;
mod dp_unicode;
mod exact;
mod neon_batch;
mod neon_dp;
pub mod prefix_pruner;
pub mod query;
mod scoring;
pub mod simd;
pub mod smith_waterman;
pub mod unicode;
mod unicode_table;

pub use prefix_pruner::AutomatonPrefixPruner;
pub use query::FzfQueryCompiler;
pub use smith_waterman::{compute_pathname_len, FzfV2Evaluator};
