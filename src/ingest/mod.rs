pub mod corpus;
#[cfg(test)]
mod corpus_tests;
pub mod mmap;

pub use corpus::*;
pub use mmap::ReadOnlyMmap;
