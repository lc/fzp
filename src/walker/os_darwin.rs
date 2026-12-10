#![cfg(target_os = "macos")]

use std::ffi::{c_char, c_int, c_void};

use crate::domain::DirEntryKind;
use crate::ports::{DirBatchStatus, DirHandle, OsDirReader, StatInfo};
use crate::walker::os_posix::{
    impl_posix_common_dir_methods, mode_to_kind, read_dirent_batch, DirentLayout,
};

// Verified macOS ARM64 / x86_64 (64-bit inode) ABI constants.
const O_RDONLY: c_int = 0x0;
const O_NONBLOCK: c_int = 0x4;
const O_NOFOLLOW: c_int = 0x100;
const O_DIRECTORY: c_int = 0x10_0000;
const O_CLOEXEC: c_int = 0x100_0000;

const AT_SYMLINK_NOFOLLOW: c_int = 0x0020;

const RLIMIT_NOFILE: c_int = 8;
const QOS_CLASS_USER_INTERACTIVE: u32 = 0x21;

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

// Compile-time ABI layout verification against macOS headers.
const _: () = {
    assert!(std::mem::size_of::<Stat>() == 144);
    assert!(std::mem::offset_of!(Stat, st_dev) == 0);
    assert!(std::mem::offset_of!(Stat, st_mode) == 4);
    assert!(std::mem::offset_of!(Stat, st_ino) == 8);
    assert!(std::mem::offset_of!(Stat, st_size) == 96);
};

extern "C" {
    fn __getdirentries64(fd: c_int, buf: *mut c_void, bufsize: usize, position: *mut i64) -> isize;

    #[cfg_attr(target_arch = "x86_64", link_name = "stat$INODE64")]
    fn stat(path: *const c_char, buf: *mut Stat) -> c_int;

    #[cfg_attr(target_arch = "x86_64", link_name = "lstat$INODE64")]
    fn lstat(path: *const c_char, buf: *mut Stat) -> c_int;

    #[cfg_attr(target_arch = "x86_64", link_name = "fstat$INODE64")]
    fn fstat(fd: c_int, buf: *mut Stat) -> c_int;

    #[cfg_attr(target_arch = "x86_64", link_name = "fstatat$INODE64")]
    fn fstatat(fd: c_int, path: *const c_char, buf: *mut Stat, flag: c_int) -> c_int;

    fn sysctlbyname(
        name: *const c_char,
        oldp: *mut c_void,
        oldlenp: *mut usize,
        newp: *const c_void,
        newlen: usize,
    ) -> c_int;

    fn pthread_set_qos_class_self_np(qos_class: u32, relative_priority: c_int) -> c_int;
}

#[inline]
fn stat_to_info(st: &Stat) -> StatInfo {
    StatInfo {
        dev: st.st_dev as u32 as u64,
        ino: st.st_ino,
        kind: mode_to_kind(st.st_mode as u32),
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
    // SAFETY: `NAME` is static and NUL-terminated; `val` and `len` are valid stack
    // pointers matching `sizeof(c_int)`, and `newp` is null (`newlen == 0`) for read-only query.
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
    impl_posix_common_dir_methods!(
        open_flags: O_RDONLY | O_DIRECTORY | O_CLOEXEC | O_NONBLOCK,
        child_flags: O_RDONLY | O_DIRECTORY | O_CLOEXEC | O_NOFOLLOW | O_NONBLOCK,
        at_nofollow: AT_SYMLINK_NOFOLLOW,
        rlimit_nofile: RLIMIT_NOFILE,
        fallback_rlimit: 256,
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
        pos: &mut i64,
        on_entry: &mut dyn FnMut(&[u8], DirEntryKind),
    ) -> DirBatchStatus {
        const LAYOUT: DirentLayout = DirentLayout {
            header_len: DIRENT_HEADER_LEN,
            off_ino: DIRENT_OFF_INO,
            off_reclen: DIRENT_OFF_RECLEN,
            off_type: DIRENT_OFF_TYPE,
            off_name: DIRENT_OFF_NAME,
            off_namlen: Some(DIRENT_OFF_NAMLEN),
        };
        let fd = handle.0 as c_int;
        read_dirent_batch(
            buf,
            LAYOUT,
            |dst| {
                // SAFETY: `dst` is an exclusively borrowed writable slice of `dst.len()` bytes
                // and `pos` is a valid aligned `&mut i64` cookie for `__getdirentries64`.
                unsafe {
                    __getdirentries64(
                        fd,
                        dst.as_mut_ptr() as *mut c_void,
                        dst.len(),
                        pos as *mut i64,
                    )
                }
            },
            on_entry,
        )
    }

    fn recommended_walker_threads(&self) -> usize {
        // Cap walker concurrency at W <= 5 to avoid XNU VFS/APFS lock contention on Apple Silicon.
        self.p_cores.clamp(1, 5)
    }

    fn read_buffer_size(&self) -> usize {
        // 1 Apple Silicon VM page (16 KiB).
        16_384
    }

    fn configure_worker_thread(&self) {
        // SAFETY: `pthread_set_qos_class_self_np` adjusts only the calling thread's QoS
        // scheduling hint and touches no Rust memory.
        unsafe {
            let _ = pthread_set_qos_class_self_np(QOS_CLASS_USER_INTERACTIVE, 0);
        }
    }
}
