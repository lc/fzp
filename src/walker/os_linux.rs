#![cfg(target_os = "linux")]

use std::ffi::{c_char, c_int, c_long, c_void};
use std::io;
use std::mem::MaybeUninit;

use crate::domain::DirEntryKind;
use crate::ports::{DirBatchStatus, DirHandle, OsDirReader, StatInfo};

const O_RDONLY: c_int = 0;
const O_NONBLOCK: c_int = 0o4000;
const O_CLOEXEC: c_int = 0o2000000;

#[cfg(any(target_arch = "aarch64", target_arch = "arm"))]
const O_DIRECTORY: c_int = 0o40000;
#[cfg(any(target_arch = "aarch64", target_arch = "arm"))]
const O_NOFOLLOW: c_int = 0o100000;

#[cfg(not(any(target_arch = "aarch64", target_arch = "arm")))]
const O_DIRECTORY: c_int = 0o200000;
#[cfg(not(any(target_arch = "aarch64", target_arch = "arm")))]
const O_NOFOLLOW: c_int = 0o400000;

const AT_SYMLINK_NOFOLLOW: c_int = 0x100;
const RLIMIT_NOFILE: c_int = 7;

#[cfg(target_arch = "x86_64")]
const SYS_GETDENTS64: c_long = 217;
#[cfg(any(target_arch = "aarch64", target_arch = "riscv64"))]
const SYS_GETDENTS64: c_long = 61;
#[cfg(target_arch = "x86")]
const SYS_GETDENTS64: c_long = 220;
#[cfg(target_arch = "arm")]
const SYS_GETDENTS64: c_long = 217;

const DT_UNKNOWN: u8 = 0;
const DT_DIR: u8 = 4;
const DT_REG: u8 = 8;
const DT_LNK: u8 = 10;

const S_IFMT: u32 = 0o170000;
const S_IFDIR: u32 = 0o040000;
const S_IFREG: u32 = 0o100000;
const S_IFLNK: u32 = 0o120000;

/// Offsets inside `struct linux_dirent64`:
/// `d_ino`: 0 (u64), `d_off`: 8 (i64), `d_reclen`: 16 (u16),
/// `d_type`: 18 (u8), `d_name`: 19 (NUL-terminated byte array).
const DIRENT64_HEADER_LEN: usize = 19;
const DIRENT64_OFF_INO: usize = 0;
const DIRENT64_OFF_RECLEN: usize = 16;
const DIRENT64_OFF_TYPE: usize = 18;
const DIRENT64_OFF_NAME: usize = 19;

#[cfg(target_arch = "x86_64")]
#[repr(C)]
#[derive(Clone, Copy)]
struct Stat {
    st_dev: u64,
    st_ino: u64,
    st_nlink: u64,
    st_mode: u32,
    st_uid: u32,
    st_gid: u32,
    _pad0: i32,
    st_rdev: u64,
    st_size: i64,
    st_blksize: i64,
    st_blocks: i64,
    st_atime: i64,
    st_atime_nsec: i64,
    st_mtime: i64,
    st_mtime_nsec: i64,
    st_ctime: i64,
    st_ctime_nsec: i64,
    __unused: [i64; 3],
}

#[cfg(any(target_arch = "aarch64", target_arch = "riscv64"))]
#[repr(C)]
#[derive(Clone, Copy)]
struct Stat {
    st_dev: u64,
    st_ino: u64,
    st_mode: u32,
    st_nlink: u32,
    st_uid: u32,
    st_gid: u32,
    st_rdev: u64,
    __pad1: u64,
    st_size: i64,
    st_blksize: i32,
    __pad2: i32,
    st_blocks: i64,
    st_atime: i64,
    st_atime_nsec: i64,
    st_mtime: i64,
    st_mtime_nsec: i64,
    st_ctime: i64,
    st_ctime_nsec: i64,
    __unused: [i32; 2],
}

#[cfg(target_arch = "x86_64")]
const _: () = {
    assert!(std::mem::size_of::<Stat>() == 144);
    assert!(std::mem::offset_of!(Stat, st_dev) == 0);
    assert!(std::mem::offset_of!(Stat, st_ino) == 8);
    assert!(std::mem::offset_of!(Stat, st_mode) == 24);
    assert!(std::mem::offset_of!(Stat, st_size) == 48);
};

#[cfg(any(target_arch = "aarch64", target_arch = "riscv64"))]
const _: () = {
    assert!(std::mem::size_of::<Stat>() == 128);
    assert!(std::mem::offset_of!(Stat, st_dev) == 0);
    assert!(std::mem::offset_of!(Stat, st_ino) == 8);
    assert!(std::mem::offset_of!(Stat, st_mode) == 16);
    assert!(std::mem::offset_of!(Stat, st_size) == 48);
};

#[repr(C)]
#[derive(Clone, Copy)]
struct Rlimit {
    rlim_cur: u64,
    rlim_max: u64,
}

const _: () = assert!(std::mem::size_of::<Rlimit>() == 16);

extern "C" {
    fn open(path: *const c_char, oflag: c_int, ...) -> c_int;
    fn openat(fd: c_int, path: *const c_char, oflag: c_int, ...) -> c_int;
    fn close(fd: c_int) -> c_int;
    fn syscall(num: c_long, ...) -> c_long;
    fn stat(path: *const c_char, buf: *mut Stat) -> c_int;
    fn lstat(path: *const c_char, buf: *mut Stat) -> c_int;
    fn fstat(fd: c_int, buf: *mut Stat) -> c_int;
    fn fstatat(fd: c_int, path: *const c_char, buf: *mut Stat, flag: c_int) -> c_int;
    fn getrlimit(resource: c_int, rlp: *mut Rlimit) -> c_int;
}

#[inline]
fn with_c_path<R>(path: &[u8], f: impl FnOnce(*const c_char) -> R) -> Option<R> {
    if path.contains(&0) {
        return None;
    }
    if path.len() < 1024 {
        let mut stack_buf = MaybeUninit::<[u8; 1024]>::uninit();
        let ptr = stack_buf.as_mut_ptr() as *mut u8;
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
fn mode_to_kind(st_mode: u32) -> DirEntryKind {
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
        dev: st.st_dev,
        ino: st.st_ino,
        kind: mode_to_kind(st.st_mode),
    }
}

/// Linux directory reader using `openat` and `SYS_getdents64`.
pub struct LinuxDirReader {
    cpus: usize,
}

impl LinuxDirReader {
    pub fn new() -> Self {
        let cpus = std::thread::available_parallelism()
            .map(|n| n.get())
            .unwrap_or(4);
        Self { cpus }
    }
}

impl Default for LinuxDirReader {
    fn default() -> Self {
        Self::new()
    }
}

impl OsDirReader for LinuxDirReader {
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
        unsafe {
            let _ = close(handle.0 as c_int);
        }
    }

    fn read_dir_batch(
        &self,
        handle: DirHandle,
        buf: &mut [u8],
        _pos: &mut i64,
        on_entry: &mut dyn FnMut(&[u8], DirEntryKind),
    ) -> DirBatchStatus {
        let fd = handle.0 as c_int;
        let n = loop {
            let n = unsafe {
                syscall(
                    SYS_GETDENTS64,
                    fd as c_long,
                    buf.as_mut_ptr() as *mut c_void,
                    buf.len(),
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

        while off + DIRENT64_HEADER_LEN <= filled {
            let d_ino = u64::from_ne_bytes([
                buf[off + DIRENT64_OFF_INO],
                buf[off + DIRENT64_OFF_INO + 1],
                buf[off + DIRENT64_OFF_INO + 2],
                buf[off + DIRENT64_OFF_INO + 3],
                buf[off + DIRENT64_OFF_INO + 4],
                buf[off + DIRENT64_OFF_INO + 5],
                buf[off + DIRENT64_OFF_INO + 6],
                buf[off + DIRENT64_OFF_INO + 7],
            ]);
            let d_reclen = u16::from_ne_bytes([
                buf[off + DIRENT64_OFF_RECLEN],
                buf[off + DIRENT64_OFF_RECLEN + 1],
            ]) as usize;
            let d_type = buf[off + DIRENT64_OFF_TYPE];

            if d_reclen < DIRENT64_HEADER_LEN || off + d_reclen > filled {
                break;
            }

            if d_ino != 0 {
                let raw_name = &buf[off + DIRENT64_OFF_NAME..off + d_reclen];
                let name_len = raw_name
                    .iter()
                    .position(|&b| b == 0)
                    .unwrap_or(raw_name.len());
                let name = &raw_name[..name_len];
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
            let st = unsafe { st.assume_init() };
            Some(stat_to_info(&st))
        } else {
            None
        }
    }

    fn recommended_walker_threads(&self) -> usize {
        self.cpus.clamp(1, 16)
    }

    fn fd_depth_budget(&self, walker_threads: usize) -> usize {
        let mut rl = MaybeUninit::<Rlimit>::uninit();
        let cur = if unsafe { getrlimit(RLIMIT_NOFILE, rl.as_mut_ptr()) } == 0 {
            unsafe { rl.assume_init().rlim_cur }
        } else {
            1024
        };
        let usable = cur.saturating_sub(64);
        let per_worker = usable / (walker_threads.max(1) as u64);
        per_worker.clamp(1, 64) as usize
    }

    fn read_buffer_size(&self) -> usize {
        32_768
    }
}
