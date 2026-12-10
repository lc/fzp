use std::ffi::OsStr;
use std::fs::{self, FileType, Metadata};
use std::path::{Path, PathBuf};
use std::sync::Mutex;

use crate::domain::DirEntryKind;
use crate::ports::{DirBatchStatus, DirHandle, OsDirReader, StatInfo};

const PORTABLE_BATCH_ENTRIES: usize = 128;

struct OpenDirSlot {
    path: PathBuf,
    entries: Vec<(Vec<u8>, DirEntryKind)>,
}

#[derive(Default)]
struct SlotTable {
    slots: Vec<Option<OpenDirSlot>>,
    free_list: Vec<usize>,
}

impl SlotTable {
    fn insert(&mut self, slot: OpenDirSlot) -> DirHandle {
        if let Some(idx) = self.free_list.pop() {
            self.slots[idx] = Some(slot);
            DirHandle(idx as i64)
        } else {
            let idx = self.slots.len();
            self.slots.push(Some(slot));
            DirHandle(idx as i64)
        }
    }

    fn get(&self, handle: DirHandle) -> Option<&OpenDirSlot> {
        let idx = usize::try_from(handle.0).ok()?;
        self.slots.get(idx)?.as_ref()
    }

    fn remove(&mut self, handle: DirHandle) {
        if let Ok(idx) = usize::try_from(handle.0) {
            if idx < self.slots.len() && self.slots[idx].take().is_some() {
                self.free_list.push(idx);
            }
        }
    }
}

#[inline]
fn bytes_to_pathbuf(bytes: &[u8]) -> Option<PathBuf> {
    #[cfg(unix)]
    {
        use std::os::unix::ffi::OsStrExt;
        Some(PathBuf::from(OsStr::from_bytes(bytes)))
    }
    #[cfg(not(unix))]
    {
        let s = std::str::from_utf8(bytes).ok()?;
        Some(PathBuf::from(s))
    }
}

#[inline]
fn os_str_to_bytes(os: &OsStr) -> Vec<u8> {
    #[cfg(unix)]
    {
        use std::os::unix::ffi::OsStrExt;
        os.as_bytes().to_vec()
    }
    #[cfg(not(unix))]
    {
        os.to_string_lossy().into_owned().into_bytes()
    }
}

#[inline]
fn file_type_to_kind(ft: FileType) -> DirEntryKind {
    if ft.is_symlink() {
        DirEntryKind::Symlink
    } else if ft.is_dir() {
        DirEntryKind::Dir
    } else if ft.is_file() {
        DirEntryKind::File
    } else {
        DirEntryKind::Other
    }
}

/// Computes a non-zero 128-bit identity from a canonicalized path on platforms
/// without POSIX `(dev, ino)` metadata so symlink cycle detection works cleanly.
#[cfg(any(not(unix), test))]
pub(super) fn canonical_path_id(path: &Path) -> (u64, u64) {
    let Ok(canon) = fs::canonicalize(path) else {
        return (0, 0);
    };
    let bytes = canon.as_os_str().as_encoded_bytes();
    let mut h1: u64 = 0xcbf2_9ce4_8422_2325;
    let mut h2: u64 = 0xaf63_dc4c_8601_ec8c;
    for &b in bytes {
        h1 ^= b as u64;
        h1 = h1.wrapping_mul(0x0000_0100_0000_01b3);
        h2 = h2.wrapping_mul(0x0000_0100_0000_01b3);
        h2 ^= b as u64;
    }
    if h1 == 0 && h2 == 0 {
        h2 = 1;
    }
    (h1, h2)
}

#[cfg(unix)]
#[inline]
fn stat_identity(meta: &Metadata, _path: &Path) -> (u64, u64) {
    use std::os::unix::fs::MetadataExt;
    (meta.dev(), meta.ino())
}

#[cfg(not(unix))]
#[inline]
fn stat_identity(meta: &Metadata, path: &Path) -> (u64, u64) {
    if meta.file_type().is_dir() {
        canonical_path_id(path)
    } else {
        (0u64, 0u64)
    }
}

#[inline]
fn metadata_to_stat(meta: &Metadata, path: &Path) -> StatInfo {
    let (dev, ino) = stat_identity(meta, path);
    StatInfo {
        dev,
        ino,
        kind: file_type_to_kind(meta.file_type()),
    }
}

fn read_all_entries(path: &PathBuf) -> Option<Vec<(Vec<u8>, DirEntryKind)>> {
    let rd = fs::read_dir(path).ok()?;
    let mut entries = Vec::new();
    for item in rd {
        let Ok(entry) = item else {
            continue;
        };
        let name = os_str_to_bytes(&entry.file_name());
        if name.is_empty() || name == b"." || name == b".." {
            continue;
        }
        let kind = match entry.file_type() {
            Ok(ft) => file_type_to_kind(ft),
            Err(_) => DirEntryKind::Unknown,
        };
        entries.push((name, kind));
    }
    Some(entries)
}

/// Portable `std::fs`-backed `OsDirReader` available on all platforms.
/// Used both as a fallback backend and as a reference oracle for cross-validating
/// platform-specific syscall readers (`DarwinDirReader` / `LinuxDirReader`).
pub struct PortableDirReader {
    table: Mutex<SlotTable>,
}

impl PortableDirReader {
    pub fn new() -> Self {
        Self {
            table: Mutex::new(SlotTable::default()),
        }
    }
}

impl Default for PortableDirReader {
    fn default() -> Self {
        Self::new()
    }
}

impl OsDirReader for PortableDirReader {
    fn open_dir(&self, path: &[u8]) -> Option<DirHandle> {
        let pb = bytes_to_pathbuf(path)?;
        let entries = read_all_entries(&pb)?;
        let mut tbl = self.table.lock().unwrap_or_else(|e| e.into_inner());
        Some(tbl.insert(OpenDirSlot { path: pb, entries }))
    }

    fn open_child_dir(&self, parent: DirHandle, child_name: &[u8]) -> Option<DirHandle> {
        let parent_path = {
            let tbl = self.table.lock().unwrap_or_else(|e| e.into_inner());
            tbl.get(parent)?.path.clone()
        };
        let child_comp = bytes_to_pathbuf(child_name)?;
        let child_path = parent_path.join(child_comp);

        // Enforce O_NOFOLLOW semantics: refuse symlinks on `open_child_dir`.
        let meta = fs::symlink_metadata(&child_path).ok()?;
        if !meta.file_type().is_dir() {
            return None;
        }

        let entries = read_all_entries(&child_path)?;
        let mut tbl = self.table.lock().unwrap_or_else(|e| e.into_inner());
        Some(tbl.insert(OpenDirSlot {
            path: child_path,
            entries,
        }))
    }

    fn close_dir(&self, handle: DirHandle) {
        let mut tbl = self.table.lock().unwrap_or_else(|e| e.into_inner());
        tbl.remove(handle);
    }

    fn read_dir_batch(
        &self,
        handle: DirHandle,
        _buf: &mut [u8],
        pos: &mut i64,
        on_entry: &mut dyn FnMut(&[u8], DirEntryKind),
    ) -> DirBatchStatus {
        // Clone a bounded slice and release the table lock BEFORE calling `on_entry`
        // so callbacks may re-enter `stat_entry` / `open_child_dir` without deadlocking.
        let batch: Vec<(Vec<u8>, DirEntryKind)> = {
            let tbl = self.table.lock().unwrap_or_else(|e| e.into_inner());
            let Some(slot) = tbl.get(handle) else {
                return DirBatchStatus::Error;
            };
            let start = (*pos).max(0) as usize;
            if start >= slot.entries.len() {
                return DirBatchStatus::Eof;
            }
            let end = (start + PORTABLE_BATCH_ENTRIES).min(slot.entries.len());
            *pos = end as i64;
            slot.entries[start..end].to_vec()
        };

        for (name, kind) in &batch {
            on_entry(name.as_slice(), *kind);
        }

        DirBatchStatus::More
    }

    fn stat_entry(
        &self,
        parent: Option<DirHandle>,
        path_or_name: &[u8],
        follow: bool,
    ) -> Option<StatInfo> {
        let full_path = match parent {
            Some(h) => {
                let parent_path = {
                    let tbl = self.table.lock().unwrap_or_else(|e| e.into_inner());
                    tbl.get(h)?.path.clone()
                };
                parent_path.join(bytes_to_pathbuf(path_or_name)?)
            }
            None => bytes_to_pathbuf(path_or_name)?,
        };
        let meta = if follow {
            fs::metadata(&full_path).ok()?
        } else {
            fs::symlink_metadata(&full_path).ok()?
        };
        Some(metadata_to_stat(&meta, &full_path))
    }

    fn stat_open_dir(&self, handle: DirHandle) -> Option<StatInfo> {
        let path = {
            let tbl = self.table.lock().unwrap_or_else(|e| e.into_inner());
            tbl.get(handle)?.path.clone()
        };
        let meta = fs::metadata(&path).ok()?;
        Some(metadata_to_stat(&meta, &path))
    }

    fn recommended_walker_threads(&self) -> usize {
        std::thread::available_parallelism()
            .map(|n| n.get())
            .unwrap_or(4)
            .clamp(1, 5)
    }

    fn fd_depth_budget(&self, _walker_threads: usize) -> usize {
        64
    }

    fn read_buffer_size(&self) -> usize {
        16_384
    }
}
