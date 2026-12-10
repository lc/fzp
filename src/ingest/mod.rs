pub mod chunk;
#[cfg(test)]
mod chunk_tests;
pub mod corpus;
#[cfg(test)]
mod corpus_tests;
pub mod mmap;
pub mod projection;
pub mod stream;

pub use chunk::{ChunkBytes, CorpusSnapshot, ItemChunk, CHUNK_MAX_BYTES, CHUNK_MAX_LINES};
pub use corpus::*;
pub use mmap::ReadOnlyMmap;
pub use projection::{ChunkProjection, NthIndex, ViewSlab};
pub use stream::{spawn_reader_stream, spawn_stdin_stream};
