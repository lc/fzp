//! Shared POSIX directory-traversal FFI helpers for macOS and 64-bit Linux.

#![cfg(any(
    target_os = "macos",
    all(
        target_os = "linux",
        any(
            target_arch = "x86_64",
            target_arch = "aarch64",
            target_arch = "riscv64"
        )
    )
))]

use std::ffi::{c_char, c_int};
use std::io;
use std::mem::MaybeUninit;

use crate::domain::DirEntryKind;
use crate::ports::{DirBatchStatus, DirHandle, StatInfo};

const DT_UNKNOWN: u8 = 0;
const DT_DIR: u8 = 4;
const DT_REG: u8 = 8;
const DT_LNK: u8 = 10;

const S_IFMT: u32 = 0o170000;
const S_IFDIR: u32 = 0o040000;
const S_IFREG: u32 = 0o100000;
const S_IFLNK: u32 = 0o120000;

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
    fn getrlimit(resource: c_int, rlp: *mut Rlimit) -> c_int;
}

/// Stack-buffered NUL-termination helper for paths < 1024 bytes.
/// Returns `None` if `path` contains an interior NUL byte.
#[inline]
pub(super) fn with_c_path<R>(path: &[u8], f: impl FnOnce(*const c_char) -> R) -> Option<R> {
    if path.contains(&0) {
        return None;
    }
    if path.len() < 1024 {
        let mut stack_buf = MaybeUninit::<[u8; 1024]>::uninit();
        let ptr = stack_buf.as_mut_ptr() as *mut u8;
        // SAFETY: `path.len() < 1024`, so copying `path.len()` bytes plus one trailing NUL
        // byte stays strictly within the 1024-byte stack buffer.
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
pub(super) fn is_eintr() -> bool {
    io::Error::last_os_error().kind() == io::ErrorKind::Interrupted
}

#[inline]
pub(super) fn mode_to_kind(st_mode: u32) -> DirEntryKind {
    match st_mode & S_IFMT {
        S_IFREG => DirEntryKind::File,
        S_IFDIR => DirEntryKind::Dir,
        S_IFLNK => DirEntryKind::Symlink,
        _ => DirEntryKind::Other,
    }
}

#[inline]
pub(super) fn dtype_to_kind(d_type: u8) -> DirEntryKind {
    match d_type {
        DT_REG => DirEntryKind::File,
        DT_DIR => DirEntryKind::Dir,
        DT_LNK => DirEntryKind::Symlink,
        DT_UNKNOWN => DirEntryKind::Unknown,
        _ => DirEntryKind::Other,
    }
}

#[inline]
pub(super) fn open_dir_flags(path: &[u8], flags: c_int) -> Option<DirHandle> {
    let fd = with_c_path(path, |cpath| loop {
        // SAFETY: `cpath` is a NUL-terminated path built by `with_c_path`, and `flags` never
        // includes `O_CREAT`, so `open(2)` does not read a variadic mode argument.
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

#[inline]
pub(super) fn open_child_dir_flags(
    parent: DirHandle,
    child_name: &[u8],
    flags: c_int,
) -> Option<DirHandle> {
    let pfd = parent.0 as c_int;
    let fd = with_c_path(child_name, |cpath| loop {
        // SAFETY: `cpath` is NUL-terminated by `with_c_path`, `flags` omits `O_CREAT`, and
        // `openat(2)` validates `pfd` in the kernel.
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

#[inline]
pub(super) fn close_dir_fd(handle: DirHandle) {
    // Do NOT retry close() on EINTR on Darwin/POSIX; the FD is already released.
    // SAFETY: `handle` is an open directory descriptor owned by this walker and closed once.
    unsafe {
        let _ = close(handle.0 as c_int);
    }
}

pub(super) struct StatOps<S> {
    pub at_nofollow: c_int,
    pub fstatat: unsafe extern "C" fn(c_int, *const c_char, *mut S, c_int) -> c_int,
    pub stat: unsafe extern "C" fn(*const c_char, *mut S) -> c_int,
    pub lstat: unsafe extern "C" fn(*const c_char, *mut S) -> c_int,
    pub to_info: fn(&S) -> StatInfo,
}

/// Invokes the OS `stat`/`lstat`/`fstatat` entry points with EINTR retry and converts `S`.
#[inline(always)]
pub(super) fn stat_entry_with<S>(
    parent: Option<DirHandle>,
    path_or_name: &[u8],
    follow: bool,
    ops: &StatOps<S>,
) -> Option<StatInfo> {
    let mut st = MaybeUninit::<S>::uninit();
    let ret = with_c_path(path_or_name, |cpath| loop {
        let rc = match parent {
            Some(dir_h) => {
                let flag = if follow { 0 } else { ops.at_nofollow };
                // SAFETY: `cpath` is NUL-terminated and `st.as_mut_ptr()` points to a valid,
                // aligned `MaybeUninit<S>` matching the platform `struct stat` ABI.
                unsafe { (ops.fstatat)(dir_h.0 as c_int, cpath, st.as_mut_ptr(), flag) }
            }
            None => {
                if follow {
                    // SAFETY: `cpath` is NUL-terminated and `st.as_mut_ptr()` is a valid `S`.
                    unsafe { (ops.stat)(cpath, st.as_mut_ptr()) }
                } else {
                    // SAFETY: `cpath` is NUL-terminated and `st.as_mut_ptr()` is a valid `S`.
                    unsafe { (ops.lstat)(cpath, st.as_mut_ptr()) }
                }
            }
        };
        if rc == 0 || !is_eintr() {
            return rc;
        }
    })?;
    if ret == 0 {
        // SAFETY: The stat syscall returned `0`, initializing all fields of `st`.
        let st = unsafe { st.assume_init() };
        Some((ops.to_info)(&st))
    } else {
        None
    }
}

#[inline(always)]
pub(super) fn stat_open_dir_with<S>(
    handle: DirHandle,
    fstat_fn: unsafe extern "C" fn(c_int, *mut S) -> c_int,
    to_info: fn(&S) -> StatInfo,
) -> Option<StatInfo> {
    let mut st = MaybeUninit::<S>::uninit();
    let fd = handle.0 as c_int;
    let ret = loop {
        // SAFETY: `st.as_mut_ptr()` points to a valid, aligned `MaybeUninit<S>` matching the
        // platform `struct stat` ABI; `fstat` validates `fd` in the kernel.
        let rc = unsafe { fstat_fn(fd, st.as_mut_ptr()) };
        if rc == 0 || !is_eintr() {
            break rc;
        }
    };
    if ret == 0 {
        // SAFETY: `fstat` returned `0`, initializing all fields of `st`.
        let st = unsafe { st.assume_init() };
        Some(to_info(&st))
    } else {
        None
    }
}

pub(super) struct DirentLayout {
    pub header_len: usize,
    pub off_ino: usize,
    pub off_reclen: usize,
    pub off_type: usize,
    pub off_name: usize,
    pub off_namlen: Option<usize>,
}

/// Calls a raw directory-entry fill callback with `EINTR` retry and decodes all non-`.`/`..`
/// entries according to `layout`.
#[inline]
pub(super) fn read_dirent_batch<FFill>(
    buf: &mut [u8],
    layout: DirentLayout,
    mut fill: FFill,
    on_entry: &mut dyn FnMut(&[u8], DirEntryKind),
) -> DirBatchStatus
where
    FFill: FnMut(&mut [u8]) -> isize,
{
    let n = loop {
        let n = fill(buf);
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

    while off + layout.header_len <= filled {
        let d_ino = u64::from_ne_bytes([
            buf[off + layout.off_ino],
            buf[off + layout.off_ino + 1],
            buf[off + layout.off_ino + 2],
            buf[off + layout.off_ino + 3],
            buf[off + layout.off_ino + 4],
            buf[off + layout.off_ino + 5],
            buf[off + layout.off_ino + 6],
            buf[off + layout.off_ino + 7],
        ]);
        let d_reclen = u16::from_ne_bytes([
            buf[off + layout.off_reclen],
            buf[off + layout.off_reclen + 1],
        ]) as usize;
        let d_type = buf[off + layout.off_type];

        if d_reclen < layout.header_len || off + d_reclen > filled {
            break;
        }

        if d_ino != 0 {
            let raw_name = &buf[off + layout.off_name..off + d_reclen];
            let name_len = match layout.off_namlen {
                Some(off_nl) => {
                    let nl =
                        u16::from_ne_bytes([buf[off + off_nl], buf[off + off_nl + 1]]) as usize;
                    nl.min(raw_name.len())
                }
                None => crate::matcher::simd::find_byte(raw_name, 0).unwrap_or(raw_name.len()),
            };
            let name = &raw_name[..name_len];
            if !name.is_empty() && name != b"." && name != b".." {
                on_entry(name, dtype_to_kind(d_type));
            }
        }

        off += d_reclen;
    }

    DirBatchStatus::More
}

pub(super) fn fd_depth_budget_rlimit(
    rlimit_nofile: c_int,
    fallback_limit: u64,
    walker_threads: usize,
) -> usize {
    let mut rl = MaybeUninit::<Rlimit>::uninit();
    // SAFETY: `rl.as_mut_ptr()` points to a valid 16-byte `Rlimit` matching `struct rlimit`.
    let cur = if unsafe { getrlimit(rlimit_nofile, rl.as_mut_ptr()) } == 0 {
        // SAFETY: `getrlimit` returned `0`, initializing `rl`.
        unsafe { rl.assume_init().rlim_cur }
    } else {
        fallback_limit
    };
    let usable = cur.saturating_sub(64);
    let per_worker = usable / (walker_threads.max(1) as u64);
    per_worker.clamp(1, 64) as usize
}

/// Implements the shared POSIX `OsDirReader` methods (`open_dir`, `open_child_dir`, `close_dir`,
/// `stat_entry`, `stat_open_dir`, `fd_depth_budget`) using platform-specific constants and stat FFI.
macro_rules! impl_posix_common_dir_methods {
    (
        open_flags: $open_flags:expr,
        child_flags: $child_flags:expr,
        at_nofollow: $at_nofollow:expr,
        rlimit_nofile: $rlimit_nofile:expr,
        fallback_rlimit: $fallback_rlimit:expr,
        fstatat: $fstatat:path,
        stat: $stat:path,
        lstat: $lstat:path,
        fstat: $fstat:path,
        to_info: $to_info:path $(,)?
    ) => {
        fn open_dir(&self, path: &[u8]) -> Option<DirHandle> {
            $crate::walker::os_posix::open_dir_flags(path, $open_flags)
        }

        fn open_child_dir(&self, parent: DirHandle, child_name: &[u8]) -> Option<DirHandle> {
            $crate::walker::os_posix::open_child_dir_flags(parent, child_name, $child_flags)
        }

        fn close_dir(&self, handle: DirHandle) {
            $crate::walker::os_posix::close_dir_fd(handle);
        }

        fn stat_entry(
            &self,
            parent: Option<DirHandle>,
            path_or_name: &[u8],
            follow: bool,
        ) -> Option<StatInfo> {
            let ops = $crate::walker::os_posix::StatOps {
                at_nofollow: $at_nofollow,
                fstatat: $fstatat,
                stat: $stat,
                lstat: $lstat,
                to_info: $to_info,
            };
            $crate::walker::os_posix::stat_entry_with(parent, path_or_name, follow, &ops)
        }

        fn stat_open_dir(&self, handle: DirHandle) -> Option<StatInfo> {
            $crate::walker::os_posix::stat_open_dir_with(handle, $fstat, $to_info)
        }

        fn fd_depth_budget(&self, walker_threads: usize) -> usize {
            $crate::walker::os_posix::fd_depth_budget_rlimit(
                $rlimit_nofile,
                $fallback_rlimit,
                walker_threads,
            )
        }
    };
}

pub(super) use impl_posix_common_dir_methods;
