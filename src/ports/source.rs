use std::io;

use crate::domain::ItemSpan;

/// Read-only access to ingested candidate byte slabs.
pub trait CorpusStore: Send + Sync {
    fn get_bytes(&self, span: ItemSpan) -> &[u8];
    fn total_bytes(&self) -> usize;
    fn slab_count(&self) -> usize;
    fn slab_bytes(&self, slab_id: usize) -> &[u8];
}

/// Output sink for filtered or selected items.
pub trait ResultSink {
    fn write_item(&mut self, bytes: &[u8], delimiter: u8) -> io::Result<()>;
    fn write_raw(&mut self, bytes: &[u8]) -> io::Result<()>;
    fn flush(&mut self) -> io::Result<()>;
}
