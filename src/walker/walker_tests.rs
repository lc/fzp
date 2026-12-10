use std::collections::BTreeSet;
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{SystemTime, UNIX_EPOCH};

use super::engine::{normalize_root, prefix_to_open_path};
use super::*;
use crate::domain::{DirEntryKind, WalkerConfig};
use crate::ports::{
    DirBatchStatus, DirHandle, PrefixDecision, PrefixPruner, PrefixState, StatInfo,
};

struct AllowAllPruner;
impl PrefixPruner for AllowAllPruner {
    fn is_active(&self) -> bool {
        false
    }
    fn init_root(&self, _root_prefix: &[u8]) -> PrefixDecision {
        PrefixDecision::Continue(PrefixState::empty())
    }
    fn advance_dir(
        &self,
        _parent: &PrefixState,
        _dir_name: &[u8],
        _full_prefix_with_slash: &[u8],
    ) -> PrefixDecision {
        PrefixDecision::Continue(PrefixState::empty())
    }
    fn may_match_file(&self, _dir_state: &PrefixState, _filename: &[u8]) -> bool {
        true
    }
    fn may_match_dir_self(&self, _dir_state: &PrefixState, _dirname: &[u8]) -> bool {
        true
    }
}

struct TempTree {
    root: PathBuf,
}

impl TempTree {
    fn new(tag: &str) -> Self {
        static COUNTER: AtomicUsize = AtomicUsize::new(0);
        let id = COUNTER.fetch_add(1, Ordering::Relaxed);
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let root = std::env::temp_dir().join(format!(
            "fzp_walker_test_{}_{}_{}_{}",
            tag,
            std::process::id(),
            nanos,
            id
        ));
        fs::create_dir_all(&root).unwrap();
        Self { root }
    }

    fn path(&self) -> &Path {
        &self.root
    }
}

impl Drop for TempTree {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.root);
    }
}

fn collect_sorted(batches: &[WalkedBatch]) -> BTreeSet<String> {
    let mut set = BTreeSet::new();
    for b in batches {
        for i in 0..b.len() {
            set.insert(String::from_utf8_lossy(b.get(i)).into_owned());
        }
    }
    set
}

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
    assert_eq!(
        normalize_root("/abs//path/./sub//"),
        (b"/abs/path/sub/".to_vec(), true)
    );
    assert_eq!(normalize_root("a//b/./c/."), (b"a/b/c/".to_vec(), true));
    assert_eq!(normalize_root("/./"), (b"/".to_vec(), true));
    assert_eq!(normalize_root("//./."), (b"/".to_vec(), true));
    assert_eq!(normalize_root(".."), (b"../".to_vec(), true));
    assert_eq!(normalize_root(".././sub//x"), (b"../sub/x/".to_vec(), true));
    assert_eq!(normalize_root(".hidden"), (b".hidden/".to_vec(), true));
    assert_eq!(
        normalize_root("a/.hidden/b"),
        (b"a/.hidden/b/".to_vec(), true)
    );

    assert_eq!(prefix_to_open_path(b""), b".");
    assert_eq!(prefix_to_open_path(b"/"), b"/");
    assert_eq!(prefix_to_open_path(b"sub/"), b"sub");
    assert_eq!(prefix_to_open_path(b"/abs/path/"), b"/abs/path");
    assert_eq!(prefix_to_open_path(b"../"), b"..");
}

#[test]
fn cross_validate_platform_vs_portable_full_matrix() {
    let tree = TempTree::new("matrix");
    let r = tree.path();

    fs::create_dir_all(r.join("a/b/c")).unwrap();
    fs::create_dir_all(r.join(".git/objects")).unwrap();
    fs::create_dir_all(r.join("node_modules/pkg")).unwrap();
    fs::create_dir_all(r.join(".hidden_dir")).unwrap();
    fs::write(r.join("top.rs"), b"fn main(){}").unwrap();
    fs::write(r.join(".dotfile"), b"secret").unwrap();
    fs::write(r.join("a/one.txt"), b"1").unwrap();
    fs::write(r.join("a/b/two.txt"), b"2").unwrap();
    fs::write(r.join("a/b/c/three.rs"), b"3").unwrap();
    fs::write(r.join(".git/objects/obj"), b"x").unwrap();
    fs::write(r.join("node_modules/pkg/index.js"), b"x").unwrap();
    fs::write(r.join(".hidden_dir/inside.txt"), b"x").unwrap();

    #[cfg(unix)]
    {
        use std::os::unix::fs::symlink;
        symlink(r.join("top.rs"), r.join("link_file")).unwrap();
        symlink(r.join("a/b"), r.join("link_sib")).unwrap();
        symlink(r.join("does_not_exist"), r.join("broken_link")).unwrap();
        // Ancestor symlink cycles: back to root, back to `a`, and self-loop.
        symlink(r, r.join("a/b/loop_root")).unwrap();
        symlink(r.join("a"), r.join("a/b/c/loop_a")).unwrap();
        symlink(Path::new("."), r.join("a/self_loop")).unwrap();
    }

    let platform = default_os_dir_reader();
    let portable: Arc<dyn OsDirReader> = Arc::new(PortableDirReader::new());
    let w_platform = ParallelWalker::new(platform);
    let w_portable = ParallelWalker::new(portable);
    let pruner = AllowAllPruner;

    for &include_files in &[true, false] {
        for &include_dirs in &[true, false] {
            for &follow_symlinks in &[false, true] {
                for &include_hidden in &[false, true] {
                    for &threads in &[Some(1), Some(4)] {
                        let root_str = r.to_string_lossy().into_owned();
                        let cfg = WalkerConfig {
                            roots: vec![format!("{}/", root_str)],
                            include_files,
                            include_dirs,
                            follow_symlinks,
                            include_hidden,
                            skip_dirs: vec![b".git".to_vec(), b"node_modules".to_vec()],
                            walker_threads: threads,
                        };

                        let s_plat = collect_sorted(&w_platform.walk_collect(&cfg, &pruner, None));
                        let s_port = collect_sorted(&w_portable.walk_collect(&cfg, &pruner, None));
                        assert_eq!(
                            s_plat, s_port,
                            "mismatch for files={include_files} dirs={include_dirs} follow={follow_symlinks} hidden={include_hidden} threads={threads:?}"
                        );

                        for entry in &s_plat {
                            assert!(!entry.contains("/.git/"), "leaked .git: {entry}");
                            assert!(
                                !entry.contains("/node_modules/"),
                                "leaked node_modules: {entry}"
                            );
                        }
                        // Verify ancestor cycle guards (direct, indirect via sibling symlink, root, and self).
                        if follow_symlinks {
                            for entry in &s_plat {
                                assert!(
                                    !entry.contains("/a/b/c/loop_a/one.txt"),
                                    "failed ancestor cycle guard: {entry}"
                                );
                                assert!(
                                    !entry.contains("loop_a/b/c/loop_a/one.txt"),
                                    "failed indirect symlink cycle guard: {entry}"
                                );
                                assert!(
                                    !entry.contains("loop_root/top.rs"),
                                    "failed root cycle guard: {entry}"
                                );
                                assert!(
                                    !entry.contains("self_loop/one.txt"),
                                    "failed self-loop guard: {entry}"
                                );
                            }
                        }
                    }
                }
            }
        }
    }
}

#[test]
fn streaming_matches_collect_and_honors_cancel() {
    let tree = TempTree::new("stream");
    for d in 0..8 {
        let dir = tree.path().join(format!("dir_{d}"));
        fs::create_dir_all(&dir).unwrap();
        for f in 0..25 {
            fs::write(dir.join(format!("file_{f}.rs")), b"ok").unwrap();
        }
    }

    let walker = ParallelWalker::new(default_os_dir_reader());
    let cfg = WalkerConfig {
        roots: vec![tree.path().to_string_lossy().into_owned()],
        include_files: true,
        include_dirs: true,
        follow_symlinks: true,
        include_hidden: true,
        skip_dirs: vec![],
        walker_threads: Some(4),
    };
    let pruner = AllowAllPruner;

    let expected = collect_sorted(&walker.walk_collect(&cfg, &pruner, None));

    let streamed = Mutex::new(Vec::<WalkedBatch>::new());
    let cancel = AtomicBool::new(false);
    walker.walk_streaming(&cfg, &pruner, &cancel, 17, |batch| {
        assert!(!batch.is_empty());
        streamed.lock().unwrap().push(batch);
    });
    let got = collect_sorted(&streamed.into_inner().unwrap());
    assert_eq!(expected, got);
    assert_eq!(got.len(), 1 + 8 + 8 * 25);

    cancel.store(true, Ordering::Relaxed);
    let after_cancel = AtomicUsize::new(0);
    walker.walk_streaming(&cfg, &pruner, &cancel, 17, |b| {
        after_cancel.fetch_add(b.len(), Ordering::Relaxed);
    });
    assert_eq!(after_cancel.load(Ordering::Relaxed), 0);
}

/// Spy `OsDirReader` enforcing a strict FD budget and tracking every open/close and opened path.
struct SpyFdReader {
    inner: Arc<dyn OsDirReader>,
    budget: usize,
    cur_open: AtomicUsize,
    max_open: AtomicUsize,
    opened_paths: Mutex<Vec<String>>,
}

impl SpyFdReader {
    fn new(inner: Arc<dyn OsDirReader>, budget: usize) -> Self {
        Self {
            inner,
            budget,
            cur_open: AtomicUsize::new(0),
            max_open: AtomicUsize::new(0),
            opened_paths: Mutex::new(Vec::new()),
        }
    }

    fn record_open(&self, name: &[u8]) {
        let prev = self.cur_open.fetch_add(1, Ordering::SeqCst);
        let now = prev + 1;
        self.max_open.fetch_max(now, Ordering::SeqCst);
        self.opened_paths
            .lock()
            .unwrap()
            .push(String::from_utf8_lossy(name).into_owned());
    }
}

impl OsDirReader for SpyFdReader {
    fn open_dir(&self, path: &[u8]) -> Option<DirHandle> {
        let h = self.inner.open_dir(path)?;
        self.record_open(path);
        Some(h)
    }
    fn open_child_dir(&self, parent: DirHandle, child_name: &[u8]) -> Option<DirHandle> {
        let h = self.inner.open_child_dir(parent, child_name)?;
        self.record_open(child_name);
        Some(h)
    }
    fn close_dir(&self, handle: DirHandle) {
        self.inner.close_dir(handle);
        self.cur_open.fetch_sub(1, Ordering::SeqCst);
    }
    fn read_dir_batch(
        &self,
        handle: DirHandle,
        buf: &mut [u8],
        pos: &mut i64,
        on_entry: &mut dyn FnMut(&[u8], DirEntryKind),
    ) -> DirBatchStatus {
        self.inner.read_dir_batch(handle, buf, pos, on_entry)
    }
    fn stat_entry(
        &self,
        parent: Option<DirHandle>,
        path_or_name: &[u8],
        follow: bool,
    ) -> Option<StatInfo> {
        self.inner.stat_entry(parent, path_or_name, follow)
    }
    fn stat_open_dir(&self, handle: DirHandle) -> Option<StatInfo> {
        self.inner.stat_open_dir(handle)
    }
    fn recommended_walker_threads(&self) -> usize {
        1
    }
    fn fd_depth_budget(&self, _walker_threads: usize) -> usize {
        self.budget
    }
    fn read_buffer_size(&self) -> usize {
        self.inner.read_buffer_size()
    }
}

#[test]
fn fd_budget_never_exceeded_and_zero_leaks() {
    let tree = TempTree::new("fdbudget");
    // Build a 10-deep tree with siblings at every level so `openat` cannot purely tail-call.
    let mut cur = tree.path().to_path_buf();
    for depth in 0..10 {
        let sib = cur.join(format!("sib_{depth}"));
        fs::create_dir_all(&sib).unwrap();
        fs::write(sib.join("leaf.txt"), b"x").unwrap();
        cur = cur.join(format!("d_{depth}"));
        fs::create_dir_all(&cur).unwrap();
        fs::write(cur.join("f.txt"), b"x").unwrap();
    }

    for budget in [1usize, 2, 3, 5] {
        let spy = Arc::new(SpyFdReader::new(default_os_dir_reader(), budget));
        let walker = ParallelWalker::new(spy.clone());
        let cfg = WalkerConfig {
            roots: vec![tree.path().to_string_lossy().into_owned()],
            include_files: true,
            include_dirs: false,
            follow_symlinks: false,
            include_hidden: true,
            skip_dirs: vec![],
            walker_threads: Some(1),
        };
        let got = collect_sorted(&walker.walk_collect(&cfg, &AllowAllPruner, None));
        assert_eq!(got.len(), 20);
        assert_eq!(
            spy.cur_open.load(Ordering::SeqCst),
            0,
            "FD leak for budget={budget}"
        );
        assert!(
            spy.max_open.load(Ordering::SeqCst) <= budget,
            "exceeded FD budget={budget}: max_open={}",
            spy.max_open.load(Ordering::SeqCst)
        );
    }
}

/// Pruner that prunes any directory named `"pruned"` and only accepts `.rs` files.
struct RustOnlyPruner;
impl PrefixPruner for RustOnlyPruner {
    fn is_active(&self) -> bool {
        true
    }
    fn init_root(&self, root_prefix: &[u8]) -> PrefixDecision {
        if root_prefix.windows(6).any(|w| w == b"pruned") {
            PrefixDecision::PruneSubtree
        } else {
            PrefixDecision::Continue(PrefixState {
                progress: vec![],
                prefix_len: root_prefix.len(),
            })
        }
    }
    fn advance_dir(
        &self,
        _parent: &PrefixState,
        dir_name: &[u8],
        full_prefix_with_slash: &[u8],
    ) -> PrefixDecision {
        if dir_name == b"pruned" {
            PrefixDecision::PruneSubtree
        } else {
            PrefixDecision::Continue(PrefixState {
                progress: vec![],
                prefix_len: full_prefix_with_slash.len(),
            })
        }
    }
    fn may_match_file(&self, _dir_state: &PrefixState, filename: &[u8]) -> bool {
        filename.ends_with(b".rs")
    }
    fn may_match_dir_self(&self, _dir_state: &PrefixState, _dirname: &[u8]) -> bool {
        false
    }
}

#[test]
fn prefix_pruner_skips_opening_pruned_subtrees_and_filters_in_buffer() {
    let tree = TempTree::new("prune");
    fs::create_dir_all(tree.path().join("keep")).unwrap();
    fs::create_dir_all(tree.path().join("pruned/deep")).unwrap();
    fs::write(tree.path().join("keep/main.rs"), b"fn main(){}").unwrap();
    fs::write(tree.path().join("keep/readme.md"), b"hi").unwrap();
    fs::write(tree.path().join("pruned/deep/never.rs"), b"no").unwrap();

    let spy = Arc::new(SpyFdReader::new(default_os_dir_reader(), 16));
    let walker = ParallelWalker::new(spy.clone());
    let cfg = WalkerConfig {
        roots: vec![tree.path().to_string_lossy().into_owned()],
        include_files: true,
        include_dirs: true,
        follow_symlinks: false,
        include_hidden: true,
        skip_dirs: vec![],
        walker_threads: Some(2),
    };
    let got = collect_sorted(&walker.walk_collect(&cfg, &RustOnlyPruner, None));
    assert_eq!(got.len(), 1);
    assert!(got.iter().next().unwrap().ends_with("/keep/main.rs"));

    let opened = spy.opened_paths.lock().unwrap();
    assert!(
        !opened.iter().any(|p| p == "pruned" || p.contains("pruned")),
        "pruned subtree was opened: {opened:?}"
    );
    assert_eq!(spy.cur_open.load(Ordering::SeqCst), 0);
}

#[cfg(unix)]
#[test]
fn symlinked_root_dir_follows_and_guards_cycle() {
    use std::os::unix::fs::symlink;
    let tree = TempTree::new("symroot");
    let real = tree.path().join("real");
    fs::create_dir_all(&real).unwrap();
    fs::write(real.join("inside.txt"), b"ok").unwrap();
    symlink(&real, real.join("loop_back")).unwrap();

    let link_root = tree.path().join("link_root");
    symlink(&real, &link_root).unwrap();

    let walker = ParallelWalker::new(default_os_dir_reader());
    let cfg = WalkerConfig {
        roots: vec![link_root.to_string_lossy().into_owned()],
        include_files: true,
        include_dirs: true,
        follow_symlinks: true,
        include_hidden: true,
        skip_dirs: vec![],
        walker_threads: Some(2),
    };
    let got = collect_sorted(&walker.walk_collect(&cfg, &AllowAllPruner, None));
    let prefix = format!("{}/", link_root.to_string_lossy());
    assert!(got.contains(&prefix));
    assert!(got.contains(&format!("{prefix}inside.txt")));
    assert!(got.contains(&format!("{prefix}loop_back/")));
    assert!(!got.contains(&format!("{prefix}loop_back/inside.txt")));
}

#[cfg(target_os = "macos")]
#[test]
fn darwin_reader_invariants() {
    let reader = DarwinDirReader::new();
    assert!(reader.p_cores() >= 1);
    let rec = reader.recommended_walker_threads();
    assert!((1..=5).contains(&rec), "unexpected rec threads: {rec}");
    assert_eq!(reader.read_buffer_size(), 16_384);
    let budget = reader.fd_depth_budget(rec);
    assert!((1..=64).contains(&budget), "unexpected fd budget: {budget}");
    reader.configure_worker_thread();
}

#[test]
fn regular_file_walker_root_emits_normalized_path_and_respects_flags() {
    let tree = TempTree::new("fileroot");
    fs::create_dir_all(tree.path().join("sub")).unwrap();
    let rs_file = tree.path().join("sub/main.rs");
    let txt_file = tree.path().join("sub/notes.txt");
    fs::write(&rs_file, b"fn main(){}").unwrap();
    fs::write(&txt_file, b"hello").unwrap();

    let dirty_rs = format!("{}//sub/./main.rs", tree.path().to_string_lossy());
    let expected_rs = format!("{}/sub/main.rs", tree.path().to_string_lossy());
    let dirty_txt = format!("{}//sub/./notes.txt", tree.path().to_string_lossy());

    for reader in [
        default_os_dir_reader(),
        Arc::new(PortableDirReader::new()) as Arc<dyn OsDirReader>,
    ] {
        let walker = ParallelWalker::new(reader);

        let cfg_files = WalkerConfig {
            roots: vec![dirty_rs.clone()],
            include_files: true,
            include_dirs: false,
            follow_symlinks: true,
            include_hidden: true,
            skip_dirs: vec![],
            walker_threads: Some(2),
        };
        let got = collect_sorted(&walker.walk_collect(&cfg_files, &AllowAllPruner, None));
        assert_eq!(got, BTreeSet::from([expected_rs.clone()]));

        // `--walker=dir` must not emit regular file roots.
        let cfg_dirs_only = WalkerConfig {
            include_files: false,
            include_dirs: true,
            ..cfg_files.clone()
        };
        let got_dirs = collect_sorted(&walker.walk_collect(&cfg_dirs_only, &AllowAllPruner, None));
        assert!(got_dirs.is_empty());

        // Active prefix pruner matches `.rs` file root and rejects `.txt` file root.
        let got_pruned_rs = collect_sorted(&walker.walk_collect(&cfg_files, &RustOnlyPruner, None));
        assert_eq!(got_pruned_rs, BTreeSet::from([expected_rs.clone()]));

        let cfg_txt = WalkerConfig {
            roots: vec![dirty_txt.clone()],
            ..cfg_files
        };
        let got_pruned_txt = collect_sorted(&walker.walk_collect(&cfg_txt, &RustOnlyPruner, None));
        assert!(got_pruned_txt.is_empty());
    }
}

#[test]
fn parallel_walker_streaming_callback_panic_propagates_without_deadlock() {
    let tree = TempTree::new("panic");
    for d in 0..8 {
        let dir = tree.path().join(format!("dir_{d}"));
        fs::create_dir_all(&dir).unwrap();
        for f in 0..16 {
            fs::write(dir.join(format!("f_{f}.txt")), b"x").unwrap();
        }
    }

    let spy = Arc::new(SpyFdReader::new(default_os_dir_reader(), 16));
    let spy_for_thread = spy.clone();
    let root = tree.path().to_string_lossy().into_owned();

    let (done_tx, done_rx) = std::sync::mpsc::channel::<bool>();
    let handle = std::thread::spawn(move || {
        let walker = ParallelWalker::new(spy_for_thread);
        let cfg = WalkerConfig {
            roots: vec![root],
            include_files: true,
            include_dirs: false,
            follow_symlinks: false,
            include_hidden: true,
            skip_dirs: vec![],
            walker_threads: Some(4),
        };
        let cancel = AtomicBool::new(false);
        let panicked = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            walker.walk_streaming(&cfg, &AllowAllPruner, &cancel, 4, |_batch| {
                panic!("simulated consumer panic");
            });
        }))
        .is_err();
        let _ = done_tx.send(panicked);
    });

    let panicked = done_rx
        .recv_timeout(std::time::Duration::from_secs(5))
        .expect("parallel walker deadlocked after worker callback panic");
    handle.join().unwrap();
    assert!(panicked, "expected worker panic to propagate to caller");
    assert_eq!(
        spy.cur_open.load(Ordering::SeqCst),
        0,
        "FD leaked after worker panic"
    );
}

/// Wrapper returning `(dev = 0, ino = 0)` to simulate platforms without POSIX inode metadata.
#[cfg(unix)]
struct ZeroIdentityReader {
    inner: Arc<dyn OsDirReader>,
}

#[cfg(unix)]
impl OsDirReader for ZeroIdentityReader {
    fn open_dir(&self, path: &[u8]) -> Option<DirHandle> {
        self.inner.open_dir(path)
    }
    fn open_child_dir(&self, parent: DirHandle, child_name: &[u8]) -> Option<DirHandle> {
        self.inner.open_child_dir(parent, child_name)
    }
    fn close_dir(&self, handle: DirHandle) {
        self.inner.close_dir(handle)
    }
    fn read_dir_batch(
        &self,
        handle: DirHandle,
        buf: &mut [u8],
        pos: &mut i64,
        on_entry: &mut dyn FnMut(&[u8], DirEntryKind),
    ) -> DirBatchStatus {
        self.inner.read_dir_batch(handle, buf, pos, on_entry)
    }
    fn stat_entry(
        &self,
        parent: Option<DirHandle>,
        path_or_name: &[u8],
        follow: bool,
    ) -> Option<StatInfo> {
        self.inner
            .stat_entry(parent, path_or_name, follow)
            .map(|s| StatInfo {
                dev: 0,
                ino: 0,
                kind: s.kind,
            })
    }
    fn stat_open_dir(&self, handle: DirHandle) -> Option<StatInfo> {
        self.inner.stat_open_dir(handle).map(|s| StatInfo {
            dev: 0,
            ino: 0,
            kind: s.kind,
        })
    }
    fn recommended_walker_threads(&self) -> usize {
        2
    }
    fn fd_depth_budget(&self, walker_threads: usize) -> usize {
        self.inner.fd_depth_budget(walker_threads)
    }
    fn read_buffer_size(&self) -> usize {
        self.inner.read_buffer_size()
    }
}

#[cfg(unix)]
#[test]
fn zero_identity_skips_false_cycle_and_canonical_path_id_matches_symlink_target() {
    use std::os::unix::fs::symlink;
    let tree = TempTree::new("zeroid");
    let target_dir = tree.path().join("target_dir");
    let other_dir = tree.path().join("other_dir");
    fs::create_dir_all(&target_dir).unwrap();
    fs::create_dir_all(&other_dir).unwrap();
    fs::write(target_dir.join("leaf.txt"), b"ok").unwrap();
    let link = tree.path().join("link_to_target");
    symlink(&target_dir, &link).unwrap();

    // Canonical path hashing gives identical non-zero identity for a symlink and its target.
    let id_target = super::os_portable::canonical_path_id(&target_dir);
    let id_link = super::os_portable::canonical_path_id(&link);
    let id_other = super::os_portable::canonical_path_id(&other_dir);
    assert_ne!(id_target, (0, 0));
    assert_eq!(id_target, id_link);
    assert_ne!(id_target, id_other);

    // Even when a backend returns `(0, 0)`, acyclic directory symlinks are still followed.
    let reader = Arc::new(ZeroIdentityReader {
        inner: Arc::new(PortableDirReader::new()),
    });
    let walker = ParallelWalker::new(reader);
    let cfg = WalkerConfig {
        roots: vec![tree.path().to_string_lossy().into_owned()],
        include_files: true,
        include_dirs: false,
        follow_symlinks: true,
        include_hidden: true,
        skip_dirs: vec![],
        walker_threads: Some(2),
    };
    let got = collect_sorted(&walker.walk_collect(&cfg, &AllowAllPruner, None));
    let expected_via_link = format!("{}/link_to_target/leaf.txt", tree.path().to_string_lossy());
    assert!(
        got.contains(&expected_via_link),
        "expected followed symlink entry {expected_via_link} in {got:?}"
    );
}
