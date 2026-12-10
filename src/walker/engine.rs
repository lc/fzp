use std::collections::VecDeque;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::time::Duration;

use crate::domain::{DirEntryKind, WalkerConfig};
use crate::ports::{DirBatchStatus, DirHandle, OsDirReader, PrefixDecision, PrefixPruner, PrefixState};

/// Default slab flush threshold in `walk_collect` (4 MiB per slab).
const COLLECT_SLAB_FLUSH_BYTES: usize = 4 * 1024 * 1024;
/// Default byte flush threshold in `walk_streaming` (256 KiB per batch).
const STREAM_SLAB_FLUSH_BYTES: usize = 256 * 1024;
/// Initial per-slab capacity for `walk_collect`.
const COLLECT_SLAB_INIT_CAP: usize = 256 * 1024;
/// Initial per-slab capacity for `walk_streaming`.
const STREAM_SLAB_INIT_CAP: usize = 64 * 1024;

/// Contiguous byte slab and `(offset, len)` span table for a batch of walked paths.
/// Each `(offset, len)` pair in `spans` addresses `&slab[offset..offset + len]`.
#[derive(Debug, Default)]
pub struct WalkedBatch {
    pub slab: Vec<u8>,
    pub spans: Vec<(u32, u32)>,
}

impl WalkedBatch {
    #[inline]
    pub fn with_capacity(slab_cap: usize, span_cap: usize) -> Self {
        Self {
            slab: Vec::with_capacity(slab_cap),
            spans: Vec::with_capacity(span_cap),
        }
    }

    #[inline]
    pub fn is_empty(&self) -> bool {
        self.spans.is_empty()
    }

    #[inline]
    pub fn len(&self) -> usize {
        self.spans.len()
    }

    #[inline]
    pub fn get(&self, index: usize) -> &[u8] {
        let (off, len) = self.spans[index];
        let start = off as usize;
        &self.slab[start..start + len as usize]
    }
}

/// Cache-line padded (128-byte aligned for Apple Silicon M-series & x86_64)
/// atomic counter to eliminate false sharing between worker threads.
#[repr(align(128))]
struct PaddedAtomicUsize(AtomicUsize);

impl PaddedAtomicUsize {
    #[inline]
    fn new(v: usize) -> Self {
        Self(AtomicUsize::new(v))
    }

    #[inline]
    fn load(&self, ord: Ordering) -> usize {
        self.0.load(ord)
    }

    #[inline]
    fn store(&self, v: usize, ord: Ordering) {
        self.0.store(v, ord);
    }

    #[inline]
    fn fetch_add(&self, v: usize, ord: Ordering) -> usize {
        self.0.fetch_add(v, ord)
    }

    #[inline]
    fn fetch_sub(&self, v: usize, ord: Ordering) -> usize {
        self.0.fetch_sub(v, ord)
    }
}

struct WorkItem {
    prefix: Vec<u8>,
    state: PrefixState,
    ancestors: Vec<(u64, u64)>,
    statted_prefix_len: usize,
    depth: usize,
    is_root: bool,
    emit_root_dir: bool,
}

struct QueueState {
    queue: VecDeque<WorkItem>,
    in_flight: usize,
}

struct WorkStealCoord {
    state: Mutex<QueueState>,
    cvar: Condvar,
    idle_workers: PaddedAtomicUsize,
    queue_len: PaddedAtomicUsize,
}

impl WorkStealCoord {
    fn new(initial: Vec<WorkItem>) -> Self {
        let count = initial.len();
        Self {
            state: Mutex::new(QueueState {
                queue: VecDeque::from(initial),
                in_flight: count,
            }),
            cvar: Condvar::new(),
            idle_workers: PaddedAtomicUsize::new(0),
            queue_len: PaddedAtomicUsize::new(count),
        }
    }

    fn push_batch(&self, items: Vec<WorkItem>) {
        let added = items.len();
        if added == 0 {
            return;
        }
        {
            let mut guard = self.state.lock().unwrap_or_else(|e| e.into_inner());
            for item in items {
                guard.queue.push_back(item);
            }
            guard.in_flight += added;
            self.queue_len.store(guard.queue.len(), Ordering::Relaxed);
        }
        if added == 1 {
            self.cvar.notify_one();
        } else {
            self.cvar.notify_all();
        }
    }

    fn finish_one(&self) {
        let all_done = {
            let mut guard = self.state.lock().unwrap_or_else(|e| e.into_inner());
            guard.in_flight = guard.in_flight.saturating_sub(1);
            guard.in_flight == 0
        };
        if all_done {
            self.cvar.notify_all();
        }
    }

    fn pop_or_wait(&self, cancel: Option<&AtomicBool>) -> Option<WorkItem> {
        let mut guard = self.state.lock().unwrap_or_else(|e| e.into_inner());
        let mut counted_idle = false;
        loop {
            if is_cancelled(cancel) {
                if counted_idle {
                    self.idle_workers.fetch_sub(1, Ordering::Relaxed);
                }
                return None;
            }
            if let Some(item) = guard.queue.pop_front() {
                self.queue_len.store(guard.queue.len(), Ordering::Relaxed);
                if counted_idle {
                    self.idle_workers.fetch_sub(1, Ordering::Relaxed);
                }
                return Some(item);
            }
            if guard.in_flight == 0 {
                if counted_idle {
                    self.idle_workers.fetch_sub(1, Ordering::Relaxed);
                }
                return None;
            }
            if !counted_idle {
                self.idle_workers.fetch_add(1, Ordering::Relaxed);
                counted_idle = true;
            }
            if cancel.is_some() {
                let (next_guard, _) = self
                    .cvar
                    .wait_timeout(guard, Duration::from_millis(2))
                    .unwrap_or_else(|e| e.into_inner());
                guard = next_guard;
            } else {
                guard = self.cvar.wait(guard).unwrap_or_else(|e| e.into_inner());
            }
        }
    }
}

struct ChildEntry {
    name_start: u32,
    name_len: u32,
    state: PrefixState,
    /// `Some((dev, ino))` iff this child is a followed symlink pointing to a directory.
    symlink_id: Option<(u64, u64)>,
}

enum EmitMode<'a> {
    Collect {
        completed: &'a mut Vec<WalkedBatch>,
    },
    Stream {
        batch_size: usize,
        on_batch: &'a (dyn Fn(WalkedBatch) + Send + Sync),
    },
}

struct BatchEmitter<'a> {
    current: WalkedBatch,
    max_slab_bytes: usize,
    init_slab_cap: usize,
    init_span_cap: usize,
    mode: EmitMode<'a>,
}

impl<'a> BatchEmitter<'a> {
    fn for_collect(completed: &'a mut Vec<WalkedBatch>) -> Self {
        Self {
            current: WalkedBatch::with_capacity(COLLECT_SLAB_INIT_CAP, 4096),
            max_slab_bytes: COLLECT_SLAB_FLUSH_BYTES,
            init_slab_cap: COLLECT_SLAB_INIT_CAP,
            init_span_cap: 4096,
            mode: EmitMode::Collect { completed },
        }
    }

    fn for_stream(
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
    fn push_one(&mut self, full: &[u8]) {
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
    fn push_file(&mut self, prefix: &[u8], name: &[u8]) {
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
    fn push_dir(&mut self, prefix: &[u8], name: &[u8]) {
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

    fn flush(&mut self) {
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

struct WalkEnv<'a> {
    reader: &'a dyn OsDirReader,
    config: &'a WalkerConfig,
    pruner: &'a dyn PrefixPruner,
    pruner_active: bool,
    cancel: Option<&'a AtomicBool>,
    fd_budget: usize,
    num_workers: usize,
    coord: Option<&'a WorkStealCoord>,
}

struct WorkerScratch<'a> {
    read_buf: Vec<u8>,
    prefix: Vec<u8>,
    ancestors: Vec<(u64, u64)>,
    statted_prefix_len: usize,
    emitter: BatchEmitter<'a>,
}

impl<'a> WorkerScratch<'a> {
    fn new(read_buf_size: usize, emitter: BatchEmitter<'a>) -> Self {
        Self {
            read_buf: vec![0u8; read_buf_size.max(4096)],
            prefix: Vec::with_capacity(512),
            ancestors: Vec::with_capacity(32),
            statted_prefix_len: 0,
            emitter,
        }
    }
}

#[inline]
fn is_cancelled(cancel: Option<&AtomicBool>) -> bool {
    cancel.is_some_and(|c| c.load(Ordering::Relaxed))
}

/// Normalizes a configured root path into `(emit_prefix, should_emit_root_dir)` matching `fzf`:
/// - `"."`, `"./"`, `"./."`, `""` -> `(b"", false)` (opens `"."`)
/// - `"/"`, `"///"` -> `(b"/", true)` (opens `"/"`)
/// - `"./sub"`, `"sub"`, `"sub/"` -> `(b"sub/", true)` (opens `"sub"`)
/// - `"/abs/path/"` -> `(b"/abs/path/", true)` (opens `"/abs/path"`)
fn normalize_root(raw: &str) -> (Vec<u8>, bool) {
    let bytes = raw.as_bytes();
    if bytes.is_empty() {
        return (Vec::new(), false);
    }
    if bytes.iter().all(|&b| b == b'/') {
        return (vec![b'/'], true);
    }

    let mut trimmed = bytes;
    while trimmed.len() > 1 && trimmed.last() == Some(&b'/') {
        trimmed = &trimmed[..trimmed.len() - 1];
    }

    while trimmed.starts_with(b"./") && trimmed.len() > 2 {
        trimmed = &trimmed[2..];
        while trimmed.starts_with(b"/") && trimmed.len() > 1 {
            trimmed = &trimmed[1..];
        }
    }

    if trimmed == b"." || trimmed == b"./" {
        return (Vec::new(), false);
    }

    let mut prefix = Vec::with_capacity(trimmed.len() + 1);
    prefix.extend_from_slice(trimmed);
    prefix.push(b'/');
    (prefix, true)
}

#[inline]
fn prefix_to_open_path(prefix: &[u8]) -> &[u8] {
    if prefix.is_empty() {
        b"."
    } else if prefix == b"/" {
        b"/"
    } else {
        &prefix[..prefix.len() - 1]
    }
}

/// Lazily resolves `(dev, ino)` for all intermediate ancestor directories in `prefix`
/// that have not yet been statted. Invoked ONLY when a symlink-to-directory is encountered,
/// keeping normal directory traversal completely free of per-directory `fstat` syscalls.
fn ensure_ancestors_statted(
    reader: &dyn OsDirReader,
    prefix: &[u8],
    ancestors: &mut Vec<(u64, u64)>,
    statted_prefix_len: &mut usize,
) {
    let mut i = *statted_prefix_len;
    while i < prefix.len() {
        if let Some(rel) = prefix[i..].iter().position(|&b| b == b'/') {
            let slash_pos = i + rel;
            if slash_pos > 0 {
                let dir_path = &prefix[..slash_pos];
                if let Some(info) = reader.stat_entry(None, dir_path, true) {
                    let id = (info.dev, info.ino);
                    if !ancestors.contains(&id) {
                        ancestors.push(id);
                    }
                }
            }
            i = slash_pos + 1;
        } else {
            break;
        }
    }
    *statted_prefix_len = prefix.len();
}

fn process_work_item(env: &WalkEnv<'_>, ws: &mut WorkerScratch<'_>, item: WorkItem) {
    if is_cancelled(env.cancel) {
        return;
    }

    let open_path = prefix_to_open_path(&item.prefix);
    let Some(fd) = env.reader.open_dir(open_path) else {
        return;
    };

    ws.prefix.clear();
    ws.prefix.extend_from_slice(&item.prefix);
    ws.ancestors.clear();
    ws.ancestors.extend_from_slice(&item.ancestors);
    ws.statted_prefix_len = item.statted_prefix_len;

    if item.is_root {
        if env.config.follow_symlinks {
            if let Some(info) = env.reader.stat_open_dir(fd) {
                let id = (info.dev, info.ino);
                if !ws.ancestors.contains(&id) {
                    ws.ancestors.push(id);
                }
            }
            ws.statted_prefix_len = ws.prefix.len();
        }
        if env.config.include_dirs && item.emit_root_dir {
            if !env.pruner_active || env.pruner.may_match_file(&item.state, b"") {
                ws.emitter.push_one(&ws.prefix);
            }
        }
    }

    dfs_dir(env, ws, fd, &item.state, 1, item.depth);
}

/// FD-budgeted, tail-call-closing DFS over an already-open directory `fd`.
/// Takes ownership of `fd` and guarantees closing it on every return path.
fn dfs_dir(
    env: &WalkEnv<'_>,
    ws: &mut WorkerScratch<'_>,
    fd: DirHandle,
    dir_state: &PrefixState,
    mut open_fds: usize,
    depth: usize,
) {
    let mut open_fd = Some(fd);

    if is_cancelled(env.cancel) {
        if let Some(pfd) = open_fd.take() {
            env.reader.close_dir(pfd);
        }
        return;
    }

    let mut child_names: Vec<u8> = Vec::new();
    let mut children: Vec<ChildEntry> = Vec::new();
    let mut pos: i64 = 0;

    // Split borrows of WorkerScratch so `read_buf` is passed mutably to `read_dir_batch`
    // while the entry callback updates `prefix`, `ancestors`, and `emitter`.
    {
        let WorkerScratch {
            read_buf,
            prefix,
            ancestors,
            statted_prefix_len,
            emitter,
        } = ws;

        let config = env.config;
        let pruner = env.pruner;
        let pruner_active = env.pruner_active;
        let reader = env.reader;
        let cancel = env.cancel;

        loop {
            if is_cancelled(cancel) {
                break;
            }

            let status = reader.read_dir_batch(fd, read_buf, &mut pos, &mut |name, raw_kind| {
                let kind = if raw_kind == DirEntryKind::Unknown {
                    if config.should_skip_hidden(name) {
                        return;
                    }
                    match reader.stat_entry(Some(fd), name, false) {
                        Some(info) => info.kind,
                        None => return,
                    }
                } else {
                    raw_kind
                };

                match kind {
                    DirEntryKind::File => {
                        if !config.include_files || config.should_skip_hidden(name) {
                            return;
                        }
                        if !pruner_active || pruner.may_match_file(dir_state, name) {
                            emitter.push_file(prefix, name);
                        }
                    }
                    DirEntryKind::Dir => {
                        if config.should_skip_dir(name) {
                            return;
                        }
                        if config.include_dirs
                            && (!pruner_active || pruner.may_match_dir_self(dir_state, name))
                        {
                            emitter.push_dir(prefix, name);
                        }

                        let child_state = if pruner_active {
                            let saved_len = prefix.len();
                            prefix.extend_from_slice(name);
                            prefix.push(b'/');
                            let decision = pruner.advance_dir(dir_state, name, prefix);
                            prefix.truncate(saved_len);
                            match decision {
                                PrefixDecision::PruneSubtree => return,
                                PrefixDecision::Continue(st) => st,
                            }
                        } else {
                            PrefixState::empty()
                        };

                        if child_names.len().saturating_add(name.len()) <= u32::MAX as usize {
                            let name_start = child_names.len() as u32;
                            child_names.extend_from_slice(name);
                            children.push(ChildEntry {
                                name_start,
                                name_len: name.len() as u32,
                                state: child_state,
                                symlink_id: None,
                            });
                        }
                    }
                    DirEntryKind::Symlink => {
                        if config.should_skip_hidden(name) {
                            return;
                        }
                        if !config.follow_symlinks {
                            if config.include_files
                                && (!pruner_active || pruner.may_match_file(dir_state, name))
                            {
                                emitter.push_file(prefix, name);
                            }
                            return;
                        }

                        match reader.stat_entry(Some(fd), name, true) {
                            Some(info) if info.kind == DirEntryKind::Dir => {
                                if config.should_skip_dir(name) {
                                    return;
                                }
                                if config.include_dirs
                                    && (!pruner_active
                                        || pruner.may_match_dir_self(dir_state, name))
                                {
                                    emitter.push_dir(prefix, name);
                                }

                                let target_id = (info.dev, info.ino);
                                if ancestors.contains(&target_id) {
                                    return;
                                }
                                if *statted_prefix_len < prefix.len() {
                                    ensure_ancestors_statted(
                                        reader,
                                        prefix,
                                        ancestors,
                                        statted_prefix_len,
                                    );
                                    if ancestors.contains(&target_id) {
                                        return;
                                    }
                                }

                                let child_state = if pruner_active {
                                    let saved_len = prefix.len();
                                    prefix.extend_from_slice(name);
                                    prefix.push(b'/');
                                    let decision = pruner.advance_dir(dir_state, name, prefix);
                                    prefix.truncate(saved_len);
                                    match decision {
                                        PrefixDecision::PruneSubtree => return,
                                        PrefixDecision::Continue(st) => st,
                                    }
                                } else {
                                    PrefixState::empty()
                                };

                                if child_names.len().saturating_add(name.len()) <= u32::MAX as usize
                                {
                                    let name_start = child_names.len() as u32;
                                    child_names.extend_from_slice(name);
                                    children.push(ChildEntry {
                                        name_start,
                                        name_len: name.len() as u32,
                                        state: child_state,
                                        symlink_id: Some(target_id),
                                    });
                                }
                            }
                            Some(info) if info.kind == DirEntryKind::Other => {}
                            // Regular file target or broken symlink (`None`): emit as file
                            // matching `fzf --walker=file,follow,hidden`.
                            Some(_) | None => {
                                if config.include_files
                                    && (!pruner_active || pruner.may_match_file(dir_state, name))
                                {
                                    emitter.push_file(prefix, name);
                                }
                            }
                        }
                    }
                    DirEntryKind::Other | DirEntryKind::Unknown => {}
                }
            });

            match status {
                DirBatchStatus::More => continue,
                DirBatchStatus::Eof | DirBatchStatus::Error => break,
            }
        }
    }

    if children.is_empty() || is_cancelled(env.cancel) {
        if let Some(pfd) = open_fd.take() {
            env.reader.close_dir(pfd);
        }
        return;
    }

    // Work-stealing donation: keep the last child for hot local tail-call `openat`
    // recursion and donate siblings when other workers are idle or at depth 0.
    let mut local_start = 0usize;
    if let Some(coord) = env.coord {
        if env.num_workers > 1 && children.len() > 1 {
            let should_donate = depth == 0
                || coord.idle_workers.load(Ordering::Relaxed) > 0
                || coord.queue_len.load(Ordering::Relaxed) < env.num_workers * 2;
            if should_donate {
                let donate_count = children.len() - 1;
                let mut donated = Vec::with_capacity(donate_count);
                for child in &children[..donate_count] {
                    let start = child.name_start as usize;
                    let name = &child_names[start..start + child.name_len as usize];
                    let mut child_prefix = Vec::with_capacity(ws.prefix.len() + name.len() + 1);
                    child_prefix.extend_from_slice(&ws.prefix);
                    child_prefix.extend_from_slice(name);
                    child_prefix.push(b'/');

                    let mut child_ancestors = ws.ancestors.clone();
                    let child_statted_len = if let Some(sym_id) = child.symlink_id {
                        child_ancestors.push(sym_id);
                        child_prefix.len()
                    } else {
                        ws.statted_prefix_len
                    };

                    donated.push(WorkItem {
                        prefix: child_prefix,
                        state: child.state.clone(),
                        ancestors: child_ancestors,
                        statted_prefix_len: child_statted_len,
                        depth: depth + 1,
                        is_root: false,
                        emit_root_dir: false,
                    });
                }
                coord.push_batch(donated);
                local_start = donate_count;
            }
        }
    }

    let total_children = children.len();
    let saved_prefix_len = ws.prefix.len();
    let saved_ancestors_len = ws.ancestors.len();
    let saved_statted_len = ws.statted_prefix_len;

    for i in local_start..total_children {
        if is_cancelled(env.cancel) {
            break;
        }

        let is_last = i + 1 == total_children;
        let child = &children[i];
        let start = child.name_start as usize;
        let child_name = &child_names[start..start + child.name_len as usize];

        ws.prefix.extend_from_slice(child_name);
        ws.prefix.push(b'/');

        if let Some(sym_id) = child.symlink_id {
            ws.ancestors.push(sym_id);
            ws.statted_prefix_len = ws.prefix.len();
        }

        let maybe_child = if child.symlink_id.is_some() {
            // Symlink-to-dir must be opened via `open_dir` (omits O_NOFOLLOW).
            if is_last || open_fds >= env.fd_budget {
                if let Some(pfd) = open_fd.take() {
                    env.reader.close_dir(pfd);
                    open_fds -= 1;
                }
            }
            env.reader
                .open_dir(prefix_to_open_path(&ws.prefix))
                .map(|cfd| (cfd, open_fds + 1))
        } else if let Some(pfd) = open_fd {
            if open_fds < env.fd_budget {
                // Fast path: `openat` relative to parent FD within FD depth budget.
                let res = env.reader.open_child_dir(pfd, child_name);
                if is_last {
                    // Tail-call FD close: release parent FD before recursing into last child.
                    env.reader.close_dir(pfd);
                    open_fd = None;
                    open_fds -= 1;
                }
                res.map(|cfd| (cfd, open_fds + 1))
            } else {
                // Hit FD depth budget: close parent FD first, then re-open via full path.
                env.reader.close_dir(pfd);
                open_fd = None;
                open_fds -= 1;
                env.reader
                    .open_dir(prefix_to_open_path(&ws.prefix))
                    .map(|cfd| (cfd, open_fds + 1))
            }
        } else {
            // Parent FD was already released on an earlier sibling due to FD budget.
            env.reader
                .open_dir(prefix_to_open_path(&ws.prefix))
                .map(|cfd| (cfd, open_fds + 1))
        };

        if let Some((child_fd, child_open_fds)) = maybe_child {
            dfs_dir(env, ws, child_fd, &child.state, child_open_fds, depth + 1);
        }

        ws.prefix.truncate(saved_prefix_len);
        ws.ancestors.truncate(saved_ancestors_len);
        ws.statted_prefix_len = saved_statted_len;
    }

    if let Some(pfd) = open_fd.take() {
        env.reader.close_dir(pfd);
    }
}

/// FD-budgeted parallel directory walker with prefix pruning.
/// Parameterized over `ports::OsDirReader` and `ports::PrefixPruner`.
pub struct ParallelWalker {
    reader: Arc<dyn OsDirReader>,
}

impl ParallelWalker {
    pub fn new(reader: Arc<dyn OsDirReader>) -> Self {
        Self { reader }
    }

    #[inline]
    pub fn reader(&self) -> &dyn OsDirReader {
        self.reader.as_ref()
    }

    fn build_initial_work(
        &self,
        config: &WalkerConfig,
        pruner: &dyn PrefixPruner,
        pruner_active: bool,
    ) -> Vec<WorkItem> {
        let mut items = Vec::with_capacity(config.roots.len());
        for raw_root in &config.roots {
            let (emit_prefix, emit_root_dir) = normalize_root(raw_root);
            let root_state = if pruner_active {
                match pruner.init_root(&emit_prefix) {
                    PrefixDecision::PruneSubtree => continue,
                    PrefixDecision::Continue(st) => st,
                }
            } else {
                PrefixState::empty()
            };
            items.push(WorkItem {
                prefix: emit_prefix,
                state: root_state,
                ancestors: Vec::new(),
                statted_prefix_len: 0,
                depth: 0,
                is_root: true,
                emit_root_dir,
            });
        }
        items
    }

    /// Walks all configured roots in parallel and collects surviving paths into
    /// contiguous `WalkedBatch` slabs.
    pub fn walk_collect(
        &self,
        config: &WalkerConfig,
        pruner: &dyn PrefixPruner,
        cancel: Option<&AtomicBool>,
    ) -> Vec<WalkedBatch> {
        if is_cancelled(cancel) || (!config.include_files && !config.include_dirs) {
            return Vec::new();
        }

        let pruner_active = pruner.is_active();
        let initial = self.build_initial_work(config, pruner, pruner_active);
        if initial.is_empty() {
            return Vec::new();
        }

        let num_workers = config
            .walker_threads
            .unwrap_or_else(|| self.reader.recommended_walker_threads())
            .max(1);
        // Per-worker open-FD depth budget: floor((RLIMIT_NOFILE - reserved) / num_workers).
        let fd_budget = self.reader.fd_depth_budget(num_workers).max(1);
        let read_buf_size = self.reader.read_buffer_size();

        if num_workers == 1 {
            let mut completed = Vec::new();
            let env = WalkEnv {
                reader: self.reader.as_ref(),
                config,
                pruner,
                pruner_active,
                cancel,
                fd_budget,
                num_workers: 1,
                coord: None,
            };
            let mut ws = WorkerScratch::new(read_buf_size, BatchEmitter::for_collect(&mut completed));
            for item in initial {
                if is_cancelled(cancel) {
                    break;
                }
                process_work_item(&env, &mut ws, item);
            }
            ws.emitter.flush();
            return completed;
        }

        let coord = WorkStealCoord::new(initial);
        let per_worker_results: Vec<Vec<WalkedBatch>> = std::thread::scope(|scope| {
            let mut handles = Vec::with_capacity(num_workers);
            for _ in 0..num_workers {
                let coord_ref = &coord;
                let reader_ref = self.reader.as_ref();
                handles.push(scope.spawn(move || {
                    reader_ref.configure_worker_thread();
                    let mut completed = Vec::new();
                    let env = WalkEnv {
                        reader: reader_ref,
                        config,
                        pruner,
                        pruner_active,
                        cancel,
                        fd_budget,
                        num_workers,
                        coord: Some(coord_ref),
                    };
                    let mut ws =
                        WorkerScratch::new(read_buf_size, BatchEmitter::for_collect(&mut completed));
                    while let Some(item) = coord_ref.pop_or_wait(cancel) {
                        process_work_item(&env, &mut ws, item);
                        coord_ref.finish_one();
                    }
                    ws.emitter.flush();
                    completed
                }));
            }
            let mut all = Vec::with_capacity(num_workers);
            for h in handles {
                if let Ok(batches) = h.join() {
                    all.push(batches);
                }
            }
            all
        });

        let total_batches: usize = per_worker_results.iter().map(|v| v.len()).sum();
        let mut out = Vec::with_capacity(total_batches);
        for mut batches in per_worker_results {
            out.append(&mut batches);
        }
        out
    }

    /// Walks all configured roots in parallel and streams bounded `WalkedBatch`es
    /// incrementally to `on_batch` for low-latency interactive TUI updates.
    pub fn walk_streaming<F>(
        &self,
        config: &WalkerConfig,
        pruner: &dyn PrefixPruner,
        cancel: &AtomicBool,
        batch_size: usize,
        on_batch: F,
    ) where
        F: Fn(WalkedBatch) + Send + Sync,
    {
        if cancel.load(Ordering::Relaxed) || (!config.include_files && !config.include_dirs) {
            return;
        }

        let pruner_active = pruner.is_active();
        let initial = self.build_initial_work(config, pruner, pruner_active);
        if initial.is_empty() {
            return;
        }

        let num_workers = config
            .walker_threads
            .unwrap_or_else(|| self.reader.recommended_walker_threads())
            .max(1);
        // Per-worker open-FD depth budget: floor((RLIMIT_NOFILE - reserved) / num_workers).
        let fd_budget = self.reader.fd_depth_budget(num_workers).max(1);
        let read_buf_size = self.reader.read_buffer_size();
        let batch_size = batch_size.max(1);

        if num_workers == 1 {
            let env = WalkEnv {
                reader: self.reader.as_ref(),
                config,
                pruner,
                pruner_active,
                cancel: Some(cancel),
                fd_budget,
                num_workers: 1,
                coord: None,
            };
            let mut ws =
                WorkerScratch::new(read_buf_size, BatchEmitter::for_stream(batch_size, &on_batch));
            for item in initial {
                if cancel.load(Ordering::Relaxed) {
                    break;
                }
                process_work_item(&env, &mut ws, item);
            }
            ws.emitter.flush();
            return;
        }

        let coord = WorkStealCoord::new(initial);
        let on_batch_ref: &(dyn Fn(WalkedBatch) + Send + Sync) = &on_batch;

        std::thread::scope(|scope| {
            for _ in 0..num_workers {
                let coord_ref = &coord;
                let reader_ref = self.reader.as_ref();
                scope.spawn(move || {
                    reader_ref.configure_worker_thread();
                    let env = WalkEnv {
                        reader: reader_ref,
                        config,
                        pruner,
                        pruner_active,
                        cancel: Some(cancel),
                        fd_budget,
                        num_workers,
                        coord: Some(coord_ref),
                    };
                    let mut ws = WorkerScratch::new(
                        read_buf_size,
                        BatchEmitter::for_stream(batch_size, on_batch_ref),
                    );
                    while let Some(item) = coord_ref.pop_or_wait(Some(cancel)) {
                        process_work_item(&env, &mut ws, item);
                        coord_ref.finish_one();
                    }
                    ws.emitter.flush();
                });
            }
        });
    }
}

#[cfg(test)]
mod tests {
    use super::{normalize_root, prefix_to_open_path};

    #[test]
    fn root_normalization_and_open_path_cases() {
        assert_eq!(normalize_root(""), (b"".to_vec(), false));
        assert_eq!(normalize_root("."), (b"".to_vec(), false));
        assert_eq!(normalize_root("./"), (b"".to_vec(), false));
        assert_eq!(normalize_root("./."), (b"".to_vec(), false));
        assert_eq!(normalize_root("././"), (b"".to_vec(), false));
        assert_eq!(normalize_root("/"), (b"/".to_vec(), true));
        assert_eq!(normalize_root("///"), (b"/".to_vec(), true));
        assert_eq!(normalize_root("./sub"), (b"sub/".to_vec(), true));
        assert_eq!(normalize_root("./sub/"), (b"sub/".to_vec(), true));
        assert_eq!(normalize_root(".//sub///"), (b"sub/".to_vec(), true));
        assert_eq!(normalize_root("sub"), (b"sub/".to_vec(), true));
        assert_eq!(normalize_root("sub/"), (b"sub/".to_vec(), true));
        assert_eq!(normalize_root("/abs/path/"), (b"/abs/path/".to_vec(), true));
        assert_eq!(normalize_root(".."), (b"../".to_vec(), true));
        assert_eq!(normalize_root(".hidden"), (b".hidden/".to_vec(), true));

        assert_eq!(prefix_to_open_path(b""), b".");
        assert_eq!(prefix_to_open_path(b"/"), b"/");
        assert_eq!(prefix_to_open_path(b"sub/"), b"sub");
        assert_eq!(prefix_to_open_path(b"/abs/path/"), b"/abs/path");
        assert_eq!(prefix_to_open_path(b"../"), b"..");
    }
}
