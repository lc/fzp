use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;

pub use crate::domain::WalkedBatch;
use crate::domain::{DirEntryKind, WalkerConfig};
use crate::ports::{
    DirBatchStatus, DirHandle, OsDirReader, PrefixDecision, PrefixPruner, PrefixState,
};

use super::emit::BatchEmitter;
use super::queue::{is_cancelled, WorkItem, WorkStealCoord};

struct ChildEntry {
    name_start: u32,
    name_len: u32,
    state: PrefixState,
    /// `Some((dev, ino))` iff this child is a followed symlink pointing to a directory.
    symlink_id: Option<(u64, u64)>,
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

/// Normalizes a configured root path into `(emit_prefix, should_emit_root_dir)` matching `fzf`:
/// - `"."`, `"./"`, `"./."`, `""` -> `(b"", false)` (opens `"."`)
/// - `"/"`, `"///"` -> `(b"/", true)` (opens `"/"`)
/// - `"./sub"`, `"sub"`, `"sub/"` -> `(b"sub/", true)` (opens `"sub"`)
/// - `"/abs/path/"` -> `(b"/abs/path/", true)` (opens `"/abs/path"`)
pub(super) fn normalize_root(raw: &str) -> (Vec<u8>, bool) {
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
pub(super) fn prefix_to_open_path(prefix: &[u8]) -> &[u8] {
    if prefix.is_empty() {
        b"."
    } else if prefix == b"/" {
        b"/"
    } else {
        &prefix[..prefix.len() - 1]
    }
}

/// Lazily resolves `(dev, ino)` for all intermediate ancestor directories in `prefix`
/// that have not yet been statted. Invoked only when a symlink-to-directory is encountered,
/// keeping normal directory traversal free of per-directory `fstat` syscalls.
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

#[allow(clippy::too_many_arguments)]
#[inline]
fn try_enqueue_dir_child(
    prefix: &mut Vec<u8>,
    name: &[u8],
    dir_state: &PrefixState,
    pruner: &dyn PrefixPruner,
    pruner_active: bool,
    symlink_id: Option<(u64, u64)>,
    child_names: &mut Vec<u8>,
    children: &mut Vec<ChildEntry>,
) {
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
            symlink_id,
        });
    }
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
        if env.config.include_dirs
            && item.emit_root_dir
            && (!env.pruner_active || env.pruner.may_match_file(&item.state, b""))
        {
            ws.emitter.push_one(&ws.prefix);
        }
    }

    dfs_dir(env, ws, fd, &item.state, 1, item.depth);
}

/// FD-budgeted, tail-call-closing DFS over an already-open directory `fd`.
/// Takes ownership of `fd` and closes it on every return path.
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
                        try_enqueue_dir_child(
                            prefix,
                            name,
                            dir_state,
                            pruner,
                            pruner_active,
                            None,
                            &mut child_names,
                            &mut children,
                        );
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

                                try_enqueue_dir_child(
                                    prefix,
                                    name,
                                    dir_state,
                                    pruner,
                                    pruner_active,
                                    Some(target_id),
                                    &mut child_names,
                                    &mut children,
                                );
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

    // Work-stealing donation: keep the last child for local tail-call `openat`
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

    for (i, child) in children.iter().enumerate().skip(local_start) {
        if is_cancelled(env.cancel) {
            break;
        }

        let is_last = i + 1 == total_children;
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

    fn run_workers<R: Send>(
        &self,
        config: &WalkerConfig,
        pruner: &dyn PrefixPruner,
        cancel: Option<&AtomicBool>,
        worker_fn: impl Fn(&WalkEnv<'_>, usize, Vec<WorkItem>) -> R + Sync,
    ) -> Vec<R> {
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
            return vec![worker_fn(&env, read_buf_size, initial)];
        }

        let coord = WorkStealCoord::new(initial);
        let worker_ref = &worker_fn;
        std::thread::scope(|scope| {
            let mut handles = Vec::with_capacity(num_workers);
            for _ in 0..num_workers {
                let coord_ref = &coord;
                let reader_ref = self.reader.as_ref();
                handles.push(scope.spawn(move || {
                    reader_ref.configure_worker_thread();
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
                    worker_ref(&env, read_buf_size, Vec::new())
                }));
            }
            handles
                .into_iter()
                .map(|h| h.join().unwrap_or_else(|p| std::panic::resume_unwind(p)))
                .collect()
        })
    }

    /// Walks all configured roots in parallel and collects surviving paths into
    /// contiguous `WalkedBatch` slabs.
    pub fn walk_collect(
        &self,
        config: &WalkerConfig,
        pruner: &dyn PrefixPruner,
        cancel: Option<&AtomicBool>,
    ) -> Vec<WalkedBatch> {
        let per_worker = self.run_workers(config, pruner, cancel, |env, read_buf_size, direct| {
            let mut completed = Vec::new();
            let mut ws =
                WorkerScratch::new(read_buf_size, BatchEmitter::for_collect(&mut completed));
            run_worker_loop(env, &mut ws, direct);
            ws.emitter.flush();
            completed
        });

        let total_batches: usize = per_worker.iter().map(|v| v.len()).sum();
        let mut out = Vec::with_capacity(total_batches);
        for mut batches in per_worker {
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
        let batch_size = batch_size.max(1);
        let on_batch_ref: &(dyn Fn(WalkedBatch) + Send + Sync) = &on_batch;
        self.run_workers(config, pruner, Some(cancel), |env, read_buf_size, direct| {
            let mut ws = WorkerScratch::new(
                read_buf_size,
                BatchEmitter::for_stream(batch_size, on_batch_ref),
            );
            run_worker_loop(env, &mut ws, direct);
            ws.emitter.flush();
        });
    }
}

fn run_worker_loop(env: &WalkEnv<'_>, ws: &mut WorkerScratch<'_>, direct: Vec<WorkItem>) {
    if let Some(coord) = env.coord {
        while let Some(item) = coord.pop_or_wait(env.cancel) {
            process_work_item(env, ws, item);
            coord.finish_one();
        }
    } else {
        for item in direct {
            if is_cancelled(env.cancel) {
                break;
            }
            process_work_item(env, ws, item);
        }
    }
}
