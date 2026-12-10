pub mod engine;
#[cfg(target_os = "linux")]
pub mod os_linux;
#[cfg(target_os = "macos")]
pub mod os_darwin;
pub mod os_portable;

pub use engine::*;
#[cfg(target_os = "macos")]
pub use os_darwin::DarwinDirReader;
#[cfg(target_os = "linux")]
pub use os_linux::LinuxDirReader;
pub use os_portable::PortableDirReader;

use std::sync::Arc;

use crate::ports::OsDirReader;

/// Returns the platform-specific `OsDirReader` implementation.
pub fn default_os_dir_reader() -> Arc<dyn OsDirReader> {
    #[cfg(target_os = "macos")]
    {
        Arc::new(DarwinDirReader::new())
    }
    #[cfg(target_os = "linux")]
    {
        Arc::new(LinuxDirReader::new())
    }
    #[cfg(not(any(target_os = "macos", target_os = "linux")))]
    {
        Arc::new(PortableDirReader::new())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::domain::{DirEntryKind, WalkerConfig};
    use crate::ports::{DirBatchStatus, DirHandle, PrefixDecision, PrefixPruner, PrefixState, StatInfo};
    use std::collections::BTreeSet;
    use std::fs;
    use std::path::{Path, PathBuf};
    use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
    use std::sync::{Arc, Mutex};
    use std::time::{SystemTime, UNIX_EPOCH};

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

                            // Skipped dirs must never appear.
                            for entry in &s_plat {
                                assert!(!entry.contains("/.git/"), "leaked .git: {entry}");
                                assert!(
                                    !entry.contains("/node_modules/"),
                                    "leaked node_modules: {entry}"
                                );
                            }
                            // Check ancestor cycle guards:
                            // - `a/b/c/loop_a` points to ancestor `a` -> must NOT descend.
                            // - `link_sib/c/loop_a` enters `a` once (`a` is not an ancestor of `link_sib`),
                            //   then must stop at `loop_a/b/c/loop_a` (cycle back to `a`).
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

        // Pre-cancelled walk emits zero items.
        cancel.store(true, Ordering::Relaxed);
        let after_cancel = AtomicUsize::new(0);
        walker.walk_streaming(&cfg, &pruner, &cancel, 17, |b| {
            after_cancel.fetch_add(b.len(), Ordering::Relaxed);
        });
        assert_eq!(after_cancel.load(Ordering::Relaxed), 0);
    }

    /// Spy `OsDirReader` enforcing a strict FD budget and tracking every open/close & opened path.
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
        // Build a 10-deep tree with multiple siblings at every level so `openat`
        // cannot purely tail-call and MUST respect `fd_budget`.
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
}
