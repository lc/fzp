#![cfg(all(
    target_os = "linux",
    any(
        target_arch = "x86_64",
        target_arch = "aarch64",
        target_arch = "riscv64"
    )
))]

use std::ffi::{c_char, c_int, c_long, c_uint, c_void};

use crate::domain::DirEntryKind;
use crate::ports::{DirBatchStatus, DirHandle, OsDirReader, StatInfo};
use crate::walker::os_posix::{
    impl_posix_common_dir_methods, mode_to_kind, read_dirent_batch, DirentLayout,
};

const O_RDONLY: c_int = 0;
const O_NONBLOCK: c_int = 0o4000;
const O_CLOEXEC: c_int = 0o2000000;

#[cfg(target_arch = "aarch64")]
const O_DIRECTORY: c_int = 0o40000;
#[cfg(target_arch = "aarch64")]
const O_NOFOLLOW: c_int = 0o100000;

#[cfg(not(target_arch = "aarch64"))]
const O_DIRECTORY: c_int = 0o200000;
#[cfg(not(target_arch = "aarch64"))]
const O_NOFOLLOW: c_int = 0o400000;

const AT_SYMLINK_NOFOLLOW: c_int = 0x100;
const RLIMIT_NOFILE: c_int = 7;

#[cfg(target_arch = "x86_64")]
const SYS_GETDENTS64: c_long = 217;
#[cfg(any(target_arch = "aarch64", target_arch = "riscv64"))]
const SYS_GETDENTS64: c_long = 61;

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

extern "C" {
    fn syscall(num: c_long, ...) -> c_long;
    fn stat(path: *const c_char, buf: *mut Stat) -> c_int;
    fn lstat(path: *const c_char, buf: *mut Stat) -> c_int;
    fn fstat(fd: c_int, buf: *mut Stat) -> c_int;
    fn fstatat(fd: c_int, path: *const c_char, buf: *mut Stat, flag: c_int) -> c_int;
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
    impl_posix_common_dir_methods!(
        open_flags: O_RDONLY | O_DIRECTORY | O_CLOEXEC | O_NONBLOCK,
        child_flags: O_RDONLY | O_DIRECTORY | O_CLOEXEC | O_NOFOLLOW | O_NONBLOCK,
        at_nofollow: AT_SYMLINK_NOFOLLOW,
        rlimit_nofile: RLIMIT_NOFILE,
        fallback_rlimit: 1024,
        fstatat: fstatat,
        stat: stat,
        lstat: lstat,
        fstat: fstat,
        to_info: stat_to_info,
    );

    fn read_dir_batch(
        &self,
        handle: DirHandle,
        buf: &mut [u8],
        _pos: &mut i64,
        on_entry: &mut dyn FnMut(&[u8], DirEntryKind),
    ) -> DirBatchStatus {
        const LAYOUT: DirentLayout = DirentLayout {
            header_len: DIRENT64_HEADER_LEN,
            off_ino: DIRENT64_OFF_INO,
            off_reclen: DIRENT64_OFF_RECLEN,
            off_type: DIRENT64_OFF_TYPE,
            off_name: DIRENT64_OFF_NAME,
            off_namlen: None,
        };
        let fd = handle.0 as c_int;
        read_dirent_batch(
            buf,
            LAYOUT,
            |dst| {
                let count = dst.len().min(u32::MAX as usize) as c_uint;
                // SAFETY: `dst` is an exclusively borrowed writable slice of at least `count` bytes
                // (`count <= u32::MAX` matches `getdents64`'s `unsigned int count` parameter).
                unsafe {
                    syscall(
                        SYS_GETDENTS64,
                        fd as c_long,
                        dst.as_mut_ptr() as *mut c_void,
                        count,
                    ) as isize
                }
            },
            on_entry,
        )
    }

    fn recommended_walker_threads(&self) -> usize {
        self.cpus.clamp(1, 16)
    }

    fn read_buffer_size(&self) -> usize {
        32_768
    }
}
