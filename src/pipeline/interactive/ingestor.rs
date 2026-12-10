//! Background stream ingestion (`Ingestor`) with a Bounded Coalescing Tail (`TailBuilder`).
//!
//! Large stream batches (`>= 256` lines or `>= 16 KiB`) are sealed zero-copy directly into
//! `CorpusSnapshot::sealed`. Slow trickle batches (e.g., `tail -f`) accumulate inside
//! `TailBuilder` (publishing an immutable `<= 16 KiB` snapshot clone for live display) and
//! seal permanently once reaching `256` lines, `16 KiB`, a following large batch, or EOF.

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{mpsc, Arc};
use std::thread;

use crate::domain::WalkedBatch;
use crate::ingest::{CorpusSnapshot, ItemChunk};

use super::engine::{publish_ingest, CoordShared};

/// Maximum lines retained in the unsealed trickle tail before sealing permanently.
pub(crate) const TAIL_SEAL_MAX_LINES: usize = 256;
/// Maximum raw bytes retained in the unsealed trickle tail before sealing permanently.
pub(crate) const TAIL_SEAL_MAX_BYTES: usize = 16 * 1024;
/// Maximum batches drained per `Ingestor` wakeup burst before publishing a snapshot.
const INGEST_BURST_CAP: usize = 64;

/// Bounded coalescing accumulator for slow trickle streams, capping live unsealed clones
/// at `<= 256` lines and `<= 16 KiB`.
pub(crate) struct TailBuilder {
    slab: Vec<u8>,
    spans: Vec<(u32, u32)>,
}

impl TailBuilder {
    pub(crate) fn new() -> Self {
        Self {
            slab: Vec::new(),
            spans: Vec::new(),
        }
    }

    /// Appends all records of a small chunk (`< 256` lines and `< 16 KiB`) packed with `sep_pad = 0`.
    pub(crate) fn push_chunk(&mut self, chunk: &ItemChunk) {
        for i in 0..chunk.len() {
            let rec = chunk.get(i);
            let off = self.slab.len() as u32;
            self.slab.extend_from_slice(rec);
            self.spans.push((off, rec.len() as u32));
        }
    }

    #[inline]
    pub(crate) fn should_seal(&self) -> bool {
        self.spans.len() >= TAIL_SEAL_MAX_LINES || self.slab.len() >= TAIL_SEAL_MAX_BYTES
    }

    /// Produces a lightweight immutable clone (`<= 16 KiB`) for live display while unsealed.
    pub(crate) fn snapshot_tail(&self) -> Option<Arc<ItemChunk>> {
        if self.spans.is_empty() {
            return None;
        }
        let batch = WalkedBatch {
            slab: self.slab.clone(),
            spans: self.spans.clone(),
        };
        ItemChunk::from_walked_batch(batch).pop().map(Arc::new)
    }

    /// Seals accumulated trickle lines permanently into a zero-copy `Arc<ItemChunk>`.
    pub(crate) fn seal(&mut self) -> Option<Arc<ItemChunk>> {
        if self.spans.is_empty() {
            return None;
        }
        let batch = WalkedBatch {
            slab: std::mem::take(&mut self.slab),
            spans: std::mem::take(&mut self.spans),
        };
        ItemChunk::from_walked_batch(batch).pop().map(Arc::new)
    }
}

pub(super) fn spawn_ingestor(
    shared: Arc<CoordShared>,
    rx: mpsc::Receiver<WalkedBatch>,
    cancel: Arc<AtomicBool>,
    snapshot: CorpusSnapshot,
    header_lines: Vec<Vec<u8>>,
    max_headers: usize,
) {
    let _ = thread::Builder::new()
        .name("fzp-ingest".to_string())
        .spawn(move || ingestor_loop(shared, rx, cancel, snapshot, header_lines, max_headers));
}

fn ingestor_loop(
    shared: Arc<CoordShared>,
    rx: mpsc::Receiver<WalkedBatch>,
    cancel: Arc<AtomicBool>,
    mut snapshot: CorpusSnapshot,
    mut header_lines: Vec<Vec<u8>>,
    max_headers: usize,
) {
    let epoch = snapshot.corpus_epoch;
    let mut tail_builder = TailBuilder::new();

    loop {
        if cancel.load(Ordering::Acquire) {
            return;
        }
        let first = match rx.recv() {
            Ok(b) => b,
            Err(_) => {
                finalize_eof(
                    &shared,
                    epoch,
                    &mut snapshot,
                    &mut tail_builder,
                    &header_lines,
                );
                return;
            }
        };

        let mut changed = ingest_one_batch(
            first,
            &mut snapshot,
            &mut tail_builder,
            &mut header_lines,
            max_headers,
        );
        let mut hit_eof = false;
        for _ in 1..INGEST_BURST_CAP {
            if cancel.load(Ordering::Acquire) {
                return;
            }
            match rx.try_recv() {
                Ok(b) => {
                    changed |= ingest_one_batch(
                        b,
                        &mut snapshot,
                        &mut tail_builder,
                        &mut header_lines,
                        max_headers,
                    );
                }
                Err(mpsc::TryRecvError::Empty) => break,
                Err(mpsc::TryRecvError::Disconnected) => {
                    hit_eof = true;
                    break;
                }
            }
        }

        if hit_eof {
            finalize_eof(
                &shared,
                epoch,
                &mut snapshot,
                &mut tail_builder,
                &header_lines,
            );
            return;
        }

        if changed {
            snapshot.set_tail(tail_builder.snapshot_tail());
            if !publish_ingest(&shared, epoch, &snapshot, &header_lines) {
                return;
            }
        }
    }
}

fn finalize_eof(
    shared: &CoordShared,
    epoch: u64,
    snapshot: &mut CorpusSnapshot,
    tail_builder: &mut TailBuilder,
    header_lines: &[Vec<u8>],
) {
    snapshot.set_tail(None);
    if let Some(sealed_tail) = tail_builder.seal() {
        snapshot.push_sealed_chunk(sealed_tail);
    }
    snapshot.stream_done = true;
    publish_ingest(shared, epoch, snapshot, header_lines);
}

fn ingest_one_batch(
    mut batch: WalkedBatch,
    snapshot: &mut CorpusSnapshot,
    tail_builder: &mut TailBuilder,
    header_lines: &mut Vec<Vec<u8>>,
    max_headers: usize,
) -> bool {
    let mut changed = false;
    if header_lines.len() < max_headers {
        let need = max_headers - header_lines.len();
        let take = need.min(batch.spans.len());
        for i in 0..take {
            header_lines.push(batch.get(i).to_vec());
        }
        if take > 0 {
            batch.spans.drain(..take);
            changed = true;
        }
    }
    if batch.spans.is_empty() {
        return changed;
    }

    for chunk in ItemChunk::from_walked_batch(batch) {
        if chunk.len() >= TAIL_SEAL_MAX_LINES || chunk.raw_bytes().len() >= TAIL_SEAL_MAX_BYTES {
            // Large batch: seal any prior trickle tail first to preserve strict item order,
            // then append the incoming chunk zero-copy.
            snapshot.set_tail(None);
            if let Some(sealed_tail) = tail_builder.seal() {
                snapshot.push_sealed_chunk(sealed_tail);
            }
            snapshot.push_sealed_chunk(Arc::new(chunk));
            changed = true;
        } else {
            tail_builder.push_chunk(&chunk);
            if tail_builder.should_seal() {
                snapshot.set_tail(None);
                if let Some(sealed_tail) = tail_builder.seal() {
                    snapshot.push_sealed_chunk(sealed_tail);
                }
            }
            changed = true;
        }
    }
    changed
}
