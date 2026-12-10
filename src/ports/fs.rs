use crate::domain::DirEntryKind;

/// Opaque directory handle managed by an `OsDirReader`.
/// On Unix backends this wraps a raw file descriptor; on portable/mock backends
/// it identifies an internal slot.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct DirHandle(pub i64);

/// Status returned by a single directory batch read.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DirBatchStatus {
    /// More entries may exist; invoke `read_dir_batch` again.
    More,
    /// Reached end of directory cleanly.
    Eof,
    /// Encountered a non-fatal read error (e.g., EACCES / ENOENT race).
    Error,
}

/// Minimal file identity & kind returned by `stat_entry` (used for symlink resolution & cycle checks).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct StatInfo {
    pub dev: u64,
    pub ino: u64,
    pub kind: DirEntryKind,
}

/// OS-specific directory traversal and worker scheduling interface used by `walker::engine`.
pub trait OsDirReader: Send + Sync {
    /// Open a root or full-path directory. `path` need NOT be NUL-terminated.
    fn open_dir(&self, path: &[u8]) -> Option<DirHandle>;

    /// Open a direct child directory relative to an already-open parent handle (`openat` on Unix).
    /// `child_name` is a single path component (no `/`), NOT NUL-terminated.
    fn open_child_dir(&self, parent: DirHandle, child_name: &[u8]) -> Option<DirHandle>;

    /// Close a previously opened directory handle.
    fn close_dir(&self, handle: DirHandle);

    /// Read a batch of directory entries into caller-owned `buf`, invoking `on_entry`
    /// for every entry EXCEPT `.` and `..`.
    fn read_dir_batch(
        &self,
        handle: DirHandle,
        buf: &mut [u8],
        pos: &mut i64,
        on_entry: &mut dyn FnMut(&[u8], DirEntryKind),
    ) -> DirBatchStatus;

    /// Stat an entry (either relative to `parent` if `Some`, or full path if `None`).
    /// When `follow == true`, resolves symlinks (`stat`/`fstatat(..., 0)`);
    /// when `follow == false`, does not follow (`lstat`/`fstatat(..., AT_SYMLINK_NOFOLLOW)`).
    fn stat_entry(
        &self,
        parent: Option<DirHandle>,
        path_or_name: &[u8],
        follow: bool,
    ) -> Option<StatInfo>;

    /// Stat an already-open directory handle (`fstat`) to get its `(dev, ino)` identity.
    fn stat_open_dir(&self, handle: DirHandle) -> Option<StatInfo>;

    /// Optimal number of concurrent directory-walking threads for this OS kernel.
    /// (e.g. XNU/APFS peaks at W <= 5 due to VFS lock convoying; Linux RCU-walk scales higher.)
    fn recommended_walker_threads(&self) -> usize;

    /// Maximum safe open-FD depth per worker: `floor((RLIMIT_NOFILE - reserved) / walker_threads)`.
    fn fd_depth_budget(&self, walker_threads: usize) -> usize;

    /// Preferred per-worker read buffer size in bytes.
    fn read_buffer_size(&self) -> usize;

    /// Optional per-worker OS thread hint (e.g. `QOS_CLASS_USER_INTERACTIVE` on macOS Apple Silicon).
    fn configure_worker_thread(&self) {}
}
