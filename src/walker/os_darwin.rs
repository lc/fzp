#![cfg(target_os = "macos")]

use std::ffi::{c_char, c_int, c_void};
use std::io;
use std::mem::MaybeUninit;

use crate::domain::DirEntryKind;
use crate::ports::{DirBatchStatus, DirHandle, OsDirReader, StatInfo};

// Verified macOS ARM64 / x86_64 (64-bit inode) ABI constants.
const O_RDONLY: c_int = 0x0;
const O_NONBLOCK: c_int = 0x4;
const O_NOFOLLOW: c_int = 0x100;
const O_DIRECTORY: c_int = 0x10_0000;
const O_CLOEXEC: c_int = 0x100_0000;

const AT_SYMLINK_NOFOLLOW: c_int = 0x0020;

const RLIMIT_NOFILE: c_int = 8;
const QOS_CLASS_USER_INTERACTIVE: u32 = 0x21;

const DT_UNKNOWN: u8 = 0;
const DT_DIR: u8 = 4;
const DT_REG: u8 = 8;
const DT_LNK: u8 = 10;

const S_IFMT: u16 = 0o170000;
const S_IFDIR: u16 = 0o040000;
const S_IFREG: u16 = 0o100000;
const S_IFLNK: u16 = 0o120000;

/// Offsets inside macOS `struct dirent` (sizeof = 1048):
/// `d_ino`: 0 (u64), `d_seekoff`: 8 (u64), `d_reclen`: 16 (u16),
/// `d_namlen`: 18 (u16), `d_type`: 20 (u8), `d_name`: 21 ([c_char; 1024]).
const DIRENT_HEADER_LEN: usize = 21;
const DIRENT_OFF_INO: usize = 0;
const DIRENT_OFF_RECLEN: usize = 16;
const DIRENT_OFF_NAMLEN: usize = 18;
const DIRENT_OFF_TYPE: usize = 20;
const DIRENT_OFF_NAME: usize = 21;

#[repr(C)]
#[derive(Clone, Copy)]
struct Timespec {
    tv_sec: i64,
    tv_nsec: i64,
}

#[repr(C)]
#[derive(Clone, Copy)]
struct Stat {
    st_dev: i32,
    st_mode: u16,
    st_nlink: u16,
    st_ino: u64,
    st_uid: u32,
    st_gid: u32,
    st_rdev: i32,
    _pad0: i32,
    st_atimespec: Timespec,
    st_mtimespec: Timespec,
    st_ctimespec: Timespec,
    st_birthtimespec: Timespec,
    st_size: i64,
    st_blocks: i64,
    st_blksize: i32,
    st_flags: u32,
    st_gen: u32,
    st_lspare: i32,
    st_qspare: [i64; 2],
}

#[repr(C)]
#[derive(Clone, Copy)]
struct Rlimit {
    rlim_cur: u64,
    rlim_max: u64,
}

// Compile-time ABI layout verification against measured macOS headers.
const _: () = {
    assert!(std::mem::size_of::<Stat>() == 144);
    assert!(std::mem::offset_of!(Stat, st_dev) == 0);
    assert!(std::mem::offset_of!(Stat, st_mode) == 4);
    assert!(std::mem::offset_of!(Stat, st_ino) == 8);
    assert!(std::mem::offset_of!(Stat, st_size) == 96);
    assert!(std::mem::size_of::<Rlimit>() == 16);
};

extern "C" {
    fn open(path: *const c_char, oflag: c_int, ...) -> c_int;
    fn openat(fd: c_int, path: *const c_char, oflag: c_int, ...) -> c_int;
    fn close(fd: c_int) -> c_int;

    fn __getdirentries64(fd: c_int, buf: *mut c_void, bufsize: usize, position: *mut i64) -> isize;

    #[cfg_attr(target_arch = "x86_64", link_name = "stat$INODE64")]
    fn stat(path: *const c_char, buf: *mut Stat) -> c_int;

    #[cfg_attr(target_arch = "x86_64", link_name = "lstat$INODE64")]
    fn lstat(path: *const c_char, buf: *mut Stat) -> c_int;

    #[cfg_attr(target_arch = "x86_64", link_name = "fstat$INODE64")]
    fn fstat(fd: c_int, buf: *mut Stat) -> c_int;

    #[cfg_attr(target_arch = "x86_64", link_name = "fstatat$INODE64")]
    fn fstatat(fd: c_int, path: *const c_char, buf: *mut Stat, flag: c_int) -> c_int;

    fn getrlimit(resource: c_int, rlp: *mut Rlimit) -> c_int;

    fn sysctlbyname(
        name: *const c_char,
        oldp: *mut c_void,
        oldlenp: *mut usize,
        newp: *const c_void,
        newlen: usize,
    ) -> c_int;

    fn pthread_set_qos_class_self_np(qos_class: u32, relative_priority: c_int) -> c_int;
}

/// Stack-buffered NUL-termination helper for paths < 1024 bytes.
/// Returns `None` if `path` contains an interior NUL byte.
#[inline]
fn with_c_path<R>(path: &[u8], f: impl FnOnce(*const c_char) -> R) -> Option<R> {
    if path.contains(&0) {
        return None;
    }
    if path.len() < 1024 {
        let mut stack_buf = MaybeUninit::<[u8; 1024]>::uninit();
        let ptr = stack_buf.as_mut_ptr() as *mut u8;
        // SAFETY: `path.len() < 1024`, so copying `path.len()` bytes + 1 NUL byte
        // stays strictly within the 1024-byte stack buffer.
        unsafe {
            std::ptr::copy_nonoverlapping(path.as_ptr(), ptr, path.len());
            *ptr.add(path.len()) = 0;
        }
        Some(f(ptr as *const c_char))
    } else {
        let mut heap_buf = Vec::with_capacity(path.len() + 1);
        heap_buf.extend_from_slice(path);
        heap_buf.push(0);
        Some(f(heap_buf.as_ptr() as *const c_char))
    }
}

#[inline]
fn is_eintr() -> bool {
    io::Error::last_os_error().kind() == io::ErrorKind::Interrupted
}

#[inline]
fn mode_to_kind(st_mode: u16) -> DirEntryKind {
    match st_mode & S_IFMT {
        S_IFREG => DirEntryKind::File,
        S_IFDIR => DirEntryKind::Dir,
        S_IFLNK => DirEntryKind::Symlink,
        _ => DirEntryKind::Other,
    }
}

#[inline]
fn dtype_to_kind(d_type: u8) -> DirEntryKind {
    match d_type {
        DT_REG => DirEntryKind::File,
        DT_DIR => DirEntryKind::Dir,
        DT_LNK => DirEntryKind::Symlink,
        DT_UNKNOWN => DirEntryKind::Unknown,
        _ => DirEntryKind::Other,
    }
}

#[inline]
fn stat_to_info(st: &Stat) -> StatInfo {
    StatInfo {
        dev: st.st_dev as u32 as u64,
        ino: st.st_ino,
        kind: mode_to_kind(st.st_mode),
    }
}

/// macOS / XNU directory reader using `__getdirentries64`, `openat`,
/// P-core topology (`hw.perflevel0.physicalcpu`), and `QOS_CLASS_USER_INTERACTIVE`
/// worker scheduling.
pub struct DarwinDirReader {
    p_cores: usize,
}

impl DarwinDirReader {
    pub fn new() -> Self {
        let p_cores = query_perflevel0_physicalcpu().unwrap_or_else(|| {
            std::thread::available_parallelism()
                .map(|n| n.get())
                .unwrap_or(4)
        });
        Self { p_cores }
    }

    #[inline]
    pub fn p_cores(&self) -> usize {
        self.p_cores
    }
}

impl Default for DarwinDirReader {
    fn default() -> Self {
        Self::new()
    }
}

fn query_perflevel0_physicalcpu() -> Option<usize> {
    const NAME: &[u8] = b"hw.perflevel0.physicalcpu\0";
    let mut val: c_int = 0;
    let mut len: usize = std::mem::size_of::<c_int>();
    let ret = unsafe {
        sysctlbyname(
            NAME.as_ptr() as *const c_char,
            (&mut val as *mut c_int) as *mut c_void,
            &mut len,
            std::ptr::null(),
            0,
        )
    };
    if ret == 0 && val > 0 {
        Some(val as usize)
    } else {
        None
    }
}

impl OsDirReader for DarwinDirReader {
    fn open_dir(&self, path: &[u8]) -> Option<DirHandle> {
        let flags = O_RDONLY | O_DIRECTORY | O_CLOEXEC | O_NONBLOCK;
        let fd = with_c_path(path, |cpath| loop {
            let fd = unsafe { open(cpath, flags) };
            if fd >= 0 || !is_eintr() {
                return fd;
            }
        })?;
        if fd >= 0 {
            Some(DirHandle(fd as i64))
        } else {
            None
        }
    }

    fn open_child_dir(&self, parent: DirHandle, child_name: &[u8]) -> Option<DirHandle> {
        let flags = O_RDONLY | O_DIRECTORY | O_CLOEXEC | O_NOFOLLOW | O_NONBLOCK;
        let pfd = parent.0 as c_int;
        let fd = with_c_path(child_name, |cpath| loop {
            let fd = unsafe { openat(pfd, cpath, flags) };
            if fd >= 0 || !is_eintr() {
                return fd;
            }
        })?;
        if fd >= 0 {
            Some(DirHandle(fd as i64))
        } else {
            None
        }
    }

    fn close_dir(&self, handle: DirHandle) {
        // Do NOT retry close() on EINTR on Darwin/POSIX; the FD is already released.
        unsafe {
            let _ = close(handle.0 as c_int);
        }
    }

    fn read_dir_batch(
        &self,
        handle: DirHandle,
        buf: &mut [u8],
        pos: &mut i64,
        on_entry: &mut dyn FnMut(&[u8], DirEntryKind),
    ) -> DirBatchStatus {
        let fd = handle.0 as c_int;
        let n = loop {
            let n = unsafe {
                __getdirentries64(
                    fd,
                    buf.as_mut_ptr() as *mut c_void,
                    buf.len(),
                    pos as *mut i64,
                )
            };
            if n >= 0 || !is_eintr() {
                break n;
            }
        };

        if n < 0 {
            return DirBatchStatus::Error;
        }
        if n == 0 {
            return DirBatchStatus::Eof;
        }

        let filled = (n as usize).min(buf.len());
        let mut off = 0usize;

        while off + DIRENT_HEADER_LEN <= filled {
            let d_ino = u64::from_ne_bytes([
                buf[off + DIRENT_OFF_INO],
                buf[off + DIRENT_OFF_INO + 1],
                buf[off + DIRENT_OFF_INO + 2],
                buf[off + DIRENT_OFF_INO + 3],
                buf[off + DIRENT_OFF_INO + 4],
                buf[off + DIRENT_OFF_INO + 5],
                buf[off + DIRENT_OFF_INO + 6],
                buf[off + DIRENT_OFF_INO + 7],
            ]);
            let d_reclen = u16::from_ne_bytes([
                buf[off + DIRENT_OFF_RECLEN],
                buf[off + DIRENT_OFF_RECLEN + 1],
            ]) as usize;
            let d_namlen = u16::from_ne_bytes([
                buf[off + DIRENT_OFF_NAMLEN],
                buf[off + DIRENT_OFF_NAMLEN + 1],
            ]) as usize;
            let d_type = buf[off + DIRENT_OFF_TYPE];

            if d_reclen < DIRENT_HEADER_LEN || off + d_reclen > filled {
                break;
            }

            if d_ino != 0 {
                let max_name = d_reclen - DIRENT_OFF_NAME;
                let name_len = d_namlen.min(max_name);
                let name = &buf[off + DIRENT_OFF_NAME..off + DIRENT_OFF_NAME + name_len];
                if !name.is_empty() && name != b"." && name != b".." {
                    on_entry(name, dtype_to_kind(d_type));
                }
            }

            off += d_reclen;
        }

        DirBatchStatus::More
    }

    fn stat_entry(
        &self,
        parent: Option<DirHandle>,
        path_or_name: &[u8],
        follow: bool,
    ) -> Option<StatInfo> {
        let mut st = MaybeUninit::<Stat>::uninit();
        let ret = with_c_path(path_or_name, |cpath| loop {
            let rc = match parent {
                Some(dir_h) => {
                    let flag = if follow { 0 } else { AT_SYMLINK_NOFOLLOW };
                    unsafe { fstatat(dir_h.0 as c_int, cpath, st.as_mut_ptr(), flag) }
                }
                None => {
                    if follow {
                        unsafe { stat(cpath, st.as_mut_ptr()) }
                    } else {
                        unsafe { lstat(cpath, st.as_mut_ptr()) }
                    }
                }
            };
            if rc == 0 || !is_eintr() {
                return rc;
            }
        })?;
        if ret == 0 {
            // SAFETY: syscall succeeded and initialized `st`.
            let st = unsafe { st.assume_init() };
            Some(stat_to_info(&st))
        } else {
            None
        }
    }

    fn stat_open_dir(&self, handle: DirHandle) -> Option<StatInfo> {
        let mut st = MaybeUninit::<Stat>::uninit();
        let fd = handle.0 as c_int;
        let ret = loop {
            let rc = unsafe { fstat(fd, st.as_mut_ptr()) };
            if rc == 0 || !is_eintr() {
                break rc;
            }
        };
        if ret == 0 {
            // SAFETY: `fstat` succeeded and initialized `st`.
            let st = unsafe { st.assume_init() };
            Some(stat_to_info(&st))
        } else {
            None
        }
    }

    fn recommended_walker_threads(&self) -> usize {
        // Cap walker concurrency at W <= 5 to avoid XNU VFS/APFS lock contention on Apple Silicon.
        self.p_cores.clamp(1, 5)
    }

    fn fd_depth_budget(&self, walker_threads: usize) -> usize {
        let mut rl = MaybeUninit::<Rlimit>::uninit();
        let cur = if unsafe { getrlimit(RLIMIT_NOFILE, rl.as_mut_ptr()) } == 0 {
            unsafe { rl.assume_init().rlim_cur }
        } else {
            256
        };
        let usable = cur.saturating_sub(64);
        let per_worker = usable / (walker_threads.max(1) as u64);
        per_worker.clamp(1, 64) as usize
    }

    fn read_buffer_size(&self) -> usize {
        // 1 Apple Silicon VM page (16 KiB).
        16_384
    }

    fn configure_worker_thread(&self) {
        unsafe {
            let _ = pthread_set_qos_class_self_np(QOS_CLASS_USER_INTERACTIVE, 0);
        }
    }
}
