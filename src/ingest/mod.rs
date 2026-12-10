pub mod corpus;
#[cfg(test)]
mod corpus_tests;
pub mod mmap;
pub mod stream;

pub use corpus::*;
pub use mmap::ReadOnlyMmap;
pub use stream::{spawn_reader_stream, spawn_stdin_stream};
