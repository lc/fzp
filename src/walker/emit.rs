//! Slab-backed path batch emitter for `walk_collect` and `walk_streaming`.

use crate::domain::WalkedBatch;

/// Default slab flush threshold in `walk_collect` (4 MiB per slab).
const COLLECT_SLAB_FLUSH_BYTES: usize = 4 * 1024 * 1024;
/// Default byte flush threshold in `walk_streaming` (256 KiB per batch).
const STREAM_SLAB_FLUSH_BYTES: usize = 256 * 1024;
/// Initial per-slab capacity for `walk_collect`.
const COLLECT_SLAB_INIT_CAP: usize = 256 * 1024;
/// Initial per-slab capacity for `walk_streaming`.
const STREAM_SLAB_INIT_CAP: usize = 64 * 1024;

enum EmitMode<'a> {
    Collect {
        completed: &'a mut Vec<WalkedBatch>,
    },
    Stream {
        batch_size: usize,
        on_batch: &'a (dyn Fn(WalkedBatch) + Send + Sync),
    },
}

pub(super) struct BatchEmitter<'a> {
    current: WalkedBatch,
    max_slab_bytes: usize,
    init_slab_cap: usize,
    init_span_cap: usize,
    mode: EmitMode<'a>,
}

impl<'a> BatchEmitter<'a> {
    pub(super) fn for_collect(completed: &'a mut Vec<WalkedBatch>) -> Self {
        Self {
            current: WalkedBatch::with_capacity(COLLECT_SLAB_INIT_CAP, 4096),
            max_slab_bytes: COLLECT_SLAB_FLUSH_BYTES,
            init_slab_cap: COLLECT_SLAB_INIT_CAP,
            init_span_cap: 4096,
            mode: EmitMode::Collect { completed },
        }
    }

    pub(super) fn for_stream(
        batch_size: usize,
        on_batch: &'a (dyn Fn(WalkedBatch) + Send + Sync),
    ) -> Self {
        let batch_size = batch_size.max(1);
        let init_span_cap = batch_size.min(4096);
        Self {
            current: WalkedBatch::with_capacity(STREAM_SLAB_INIT_CAP, init_span_cap),
            max_slab_bytes: STREAM_SLAB_FLUSH_BYTES,
            init_slab_cap: STREAM_SLAB_INIT_CAP,
            init_span_cap,
            mode: EmitMode::Stream {
                batch_size,
                on_batch,
            },
        }
    }

    #[inline]
    fn ensure_room(&mut self, add_len: usize) {
        let cur_len = self.current.slab.len();
        if !self.current.is_empty()
            && (cur_len.saturating_add(add_len) > self.max_slab_bytes
                || cur_len.saturating_add(add_len) > u32::MAX as usize)
        {
            self.flush();
        }
    }

    #[inline]
    fn maybe_flush_after_push(&mut self) {
        if let EmitMode::Stream { batch_size, .. } = self.mode {
            if self.current.spans.len() >= batch_size
                || self.current.slab.len() >= self.max_slab_bytes
            {
                self.flush();
            }
        } else if self.current.slab.len() >= self.max_slab_bytes {
            self.flush();
        }
    }

    #[inline]
    pub(super) fn push_one(&mut self, full: &[u8]) {
        let len = full.len();
        if len > u32::MAX as usize {
            return;
        }
        self.ensure_room(len);
        let off = self.current.slab.len() as u32;
        self.current.slab.extend_from_slice(full);
        self.current.spans.push((off, len as u32));
        self.maybe_flush_after_push();
    }

    #[inline]
    pub(super) fn push_file(&mut self, prefix: &[u8], name: &[u8]) {
        let total_len = prefix.len().saturating_add(name.len());
        if total_len > u32::MAX as usize {
            return;
        }
        self.ensure_room(total_len);
        let off = self.current.slab.len() as u32;
        self.current.slab.extend_from_slice(prefix);
        self.current.slab.extend_from_slice(name);
        self.current.spans.push((off, total_len as u32));
        self.maybe_flush_after_push();
    }

    #[inline]
    pub(super) fn push_dir(&mut self, prefix: &[u8], name: &[u8]) {
        let total_len = prefix.len().saturating_add(name.len()).saturating_add(1);
        if total_len > u32::MAX as usize {
            return;
        }
        self.ensure_room(total_len);
        let off = self.current.slab.len() as u32;
        self.current.slab.extend_from_slice(prefix);
        self.current.slab.extend_from_slice(name);
        self.current.slab.push(b'/');
        self.current.spans.push((off, total_len as u32));
        self.maybe_flush_after_push();
    }

    pub(super) fn flush(&mut self) {
        if self.current.is_empty() {
            return;
        }
        let next = WalkedBatch::with_capacity(self.init_slab_cap, self.init_span_cap);
        let batch = std::mem::replace(&mut self.current, next);
        match &mut self.mode {
            EmitMode::Collect { completed } => completed.push(batch),
            EmitMode::Stream { on_batch, .. } => on_batch(batch),
        }
    }
}
