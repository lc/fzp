// slop-audit: ignore[scattered-unsafe] -- zero-dependency crate isolates POSIX FFI, SIMD intrinsics, and parallel radix scatter per domain module
use std::fmt;
use std::ops::Deref;
use std::ptr::NonNull;

#[cfg(any(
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
mod sys {
    use std::ffi::{c_int, c_void};
    use std::io;
    use std::mem::MaybeUninit;

    pub const PROT_READ: c_int = 1;
    pub const MAP_SHARED: c_int = 1;
    pub const MAP_PRIVATE: c_int = 2;
    pub const MADV_SEQUENTIAL: c_int = 2;
    pub const SEEK_CUR: c_int = 1;

    pub const S_IFMT: u32 = 0o170000;
    pub const S_IFREG: u32 = 0o100000;

    pub const MAP_FAILED: *mut c_void = (!0usize) as *mut c_void;

    #[cfg(target_os = "macos")]
    #[repr(C)]
    #[derive(Clone, Copy)]
    struct Timespec {
        tv_sec: i64,
        tv_nsec: i64,
    }

    #[cfg(target_os = "macos")]
    #[repr(C)]
    #[derive(Clone, Copy)]
    pub struct Stat {
        pub st_dev: i32,
        pub st_mode: u16,
        st_nlink: u16,
        pub st_ino: u64,
        st_uid: u32,
        st_gid: u32,
        st_rdev: i32,
        _pad0: i32,
        st_atimespec: Timespec,
        st_mtimespec: Timespec,
        st_ctimespec: Timespec,
        st_birthtimespec: Timespec,
        pub st_size: i64,
        st_blocks: i64,
        st_blksize: i32,
        st_flags: u32,
        st_gen: u32,
        st_lspare: i32,
        st_qspare: [i64; 2],
    }

    #[cfg(target_os = "macos")]
    const _: () = {
        assert!(std::mem::size_of::<Stat>() == 144);
        assert!(std::mem::offset_of!(Stat, st_mode) == 4);
        assert!(std::mem::offset_of!(Stat, st_size) == 96);
    };

    #[cfg(all(target_os = "linux", target_arch = "x86_64"))]
    #[repr(C)]
    #[derive(Clone, Copy)]
    pub struct Stat {
        pub st_dev: u64,
        pub st_ino: u64,
        st_nlink: u64,
        pub st_mode: u32,
        st_uid: u32,
        st_gid: u32,
        _pad0: i32,
        st_rdev: u64,
        pub st_size: i64,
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

    #[cfg(all(target_os = "linux", target_arch = "x86_64"))]
    const _: () = {
        assert!(std::mem::size_of::<Stat>() == 144);
        assert!(std::mem::offset_of!(Stat, st_mode) == 24);
        assert!(std::mem::offset_of!(Stat, st_size) == 48);
    };

    #[cfg(all(
        target_os = "linux",
        any(target_arch = "aarch64", target_arch = "riscv64")
    ))]
    #[repr(C)]
    #[derive(Clone, Copy)]
    pub struct Stat {
        pub st_dev: u64,
        pub st_ino: u64,
        pub st_mode: u32,
        st_nlink: u32,
        st_uid: u32,
        st_gid: u32,
        st_rdev: u64,
        __pad1: u64,
        pub st_size: i64,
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

    #[cfg(all(
        target_os = "linux",
        any(target_arch = "aarch64", target_arch = "riscv64")
    ))]
    const _: () = {
        assert!(std::mem::size_of::<Stat>() == 128);
        assert!(std::mem::offset_of!(Stat, st_mode) == 16);
        assert!(std::mem::offset_of!(Stat, st_size) == 48);
    };

    extern "C" {
        #[cfg_attr(
            all(target_os = "macos", target_arch = "x86_64"),
            link_name = "fstat$INODE64"
        )]
        fn fstat(fd: c_int, buf: *mut Stat) -> c_int;
        fn lseek(fd: c_int, offset: i64, whence: c_int) -> i64;
        pub fn mmap(
            addr: *mut c_void,
            len: usize,
            prot: c_int,
            flags: c_int,
            fd: c_int,
            offset: i64,
        ) -> *mut c_void;
        pub fn munmap(addr: *mut c_void, len: usize) -> c_int;
        pub fn madvise(addr: *mut c_void, len: usize, advice: c_int) -> c_int;
    }

    pub fn fstat_regular_size(fd: c_int) -> Option<usize> {
        let mut st = MaybeUninit::<Stat>::uninit();
        let rc = loop {
            // SAFETY: `st` is a properly aligned `MaybeUninit<Stat>` matching the platform ABI
            // (checked by compile-time `size_of`/`offset_of!` assertions above); `fstat(2)`
            // validates `fd` in the kernel without taking ownership.
            let rc = unsafe { fstat(fd, st.as_mut_ptr()) };
            if rc == 0 || io::Error::last_os_error().kind() != io::ErrorKind::Interrupted {
                break rc;
            }
        };
        if rc != 0 {
            return None;
        }
        // SAFETY: `fstat` returned `0`, so the kernel initialized all fields of `st`.
        let st = unsafe { st.assume_init() };
        #[allow(clippy::unnecessary_cast)] // `st_mode` is `u16` on macOS and `u32` on Linux.
        let mode = st.st_mode as u32;
        if (mode & S_IFMT) != S_IFREG {
            return None;
        }
        if st.st_size <= 0 {
            return None;
        }
        usize::try_from(st.st_size).ok()
    }

    pub fn is_fd_at_offset_zero(fd: c_int) -> bool {
        // SAFETY: `lseek(fd, 0, SEEK_CUR)` queries the current file offset without dereferencing
        // any pointers or mutating descriptor ownership.
        unsafe { lseek(fd, 0, SEEK_CUR) == 0 }
    }
}

/// Safe RAII wrapper around a read-only `mmap` mapping (`PROT_READ | MAP_SHARED`, falling back
/// to `PROT_READ | MAP_PRIVATE`) hinted with `MADV_SEQUENTIAL`. Automatically `munmap`s on `Drop`.
///
/// # Concurrent-modification semantics (`MAP_SHARED`)
/// `MAP_SHARED` avoids private copy-on-write shadow-object overhead on macOS/Linux page caches,
/// but as with any read-only shared file mapping, external concurrent writes to the mapped file
/// may become visible through the slice and external truncation below `len` can trigger `SIGBUS`.
/// This matches standard CLI tools (e.g., `ripgrep`) operating on regular-file inputs.
pub struct ReadOnlyMmap {
    ptr: NonNull<u8>,
    len: usize,
}

impl ReadOnlyMmap {
    /// Attempts to zero-copy `mmap` a regular file descriptor from offset 0.
    /// Tries `MAP_SHARED` first and falls back to `MAP_PRIVATE` if `MAP_SHARED` returns
    /// `MAP_FAILED` (e.g., on restricted FUSE, NFS, or sandboxed mounts).
    /// Returns `None` if `fd` is not a regular file (not `S_ISREG`), has size 0 or `> u32::MAX`,
    /// the OS is unsupported, or `mmap` fails.
    pub fn from_raw_fd(fd: i32) -> Option<Self> {
        #[cfg(any(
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
        {
            use std::ffi::c_int;
            let len = sys::fstat_regular_size(fd as c_int)?;
            // Enforce ItemSpan/ScoredItem `offset: u32` invariant: files exceeding 4 GiB - 1
            // fall back cleanly to 4 MiB slab streaming (supports up to 16 PiB without u32 truncation).
            if len == 0 || len > u32::MAX as usize {
                return None;
            }
            // SAFETY: `len` is in `1..=u32::MAX` from `fstat` on a regular file, `addr` is null
            // (kernel chooses address), `offset == 0`, and `PROT_READ` creates a read-only mapping.
            let mut raw = unsafe {
                sys::mmap(
                    std::ptr::null_mut(),
                    len,
                    sys::PROT_READ,
                    sys::MAP_SHARED,
                    fd as c_int,
                    0,
                )
            };
            if raw == sys::MAP_FAILED || raw.is_null() {
                // SAFETY: Same preconditions as above, falling back to `MAP_PRIVATE`.
                raw = unsafe {
                    sys::mmap(
                        std::ptr::null_mut(),
                        len,
                        sys::PROT_READ,
                        sys::MAP_PRIVATE,
                        fd as c_int,
                        0,
                    )
                };
            }
            if raw == sys::MAP_FAILED || raw.is_null() {
                return None;
            }
            // SAFETY: `raw` is a live `mmap` region of `len` bytes; `MADV_SEQUENTIAL` is an
            // advisory read-ahead hint that does not alter mapping validity or contents.
            unsafe {
                let _ = sys::madvise(raw, len, sys::MADV_SEQUENTIAL);
            }
            let ptr = NonNull::new(raw as *mut u8)?;
            Some(Self { ptr, len })
        }
        #[cfg(not(any(
            target_os = "macos",
            all(
                target_os = "linux",
                any(
                    target_arch = "x86_64",
                    target_arch = "aarch64",
                    target_arch = "riscv64"
                )
            )
        )))]
        {
            let _ = fd;
            None
        }
    }

    /// Convenience wrapper for mapping a `std::fs::File` on Unix systems.
    #[cfg(unix)]
    pub fn from_file(file: &std::fs::File) -> Option<Self> {
        use std::os::unix::io::AsRawFd;
        Self::from_raw_fd(file.as_raw_fd())
    }

    #[inline]
    pub fn as_slice(&self) -> &[u8] {
        // SAFETY: `self.ptr` points to a valid read-only mapping of `self.len` bytes
        // that remains mapped until `Drop`.
        unsafe { std::slice::from_raw_parts(self.ptr.as_ptr(), self.len) }
    }

    #[inline]
    pub fn len(&self) -> usize {
        self.len
    }

    #[inline]
    pub fn is_empty(&self) -> bool {
        self.len == 0
    }
}

/// Returns `true` iff `fd` is seekable and its current file offset is 0.
pub(crate) fn fd_is_at_start(fd: i32) -> bool {
    #[cfg(any(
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
    {
        sys::is_fd_at_offset_zero(fd as std::ffi::c_int)
    }
    #[cfg(not(any(
        target_os = "macos",
        all(
            target_os = "linux",
            any(
                target_arch = "x86_64",
                target_arch = "aarch64",
                target_arch = "riscv64"
            )
        )
    )))]
    {
        let _ = fd;
        false
    }
}

impl Deref for ReadOnlyMmap {
    type Target = [u8];

    #[inline]
    fn deref(&self) -> &[u8] {
        self.as_slice()
    }
}

impl AsRef<[u8]> for ReadOnlyMmap {
    #[inline]
    fn as_ref(&self) -> &[u8] {
        self.as_slice()
    }
}

impl fmt::Debug for ReadOnlyMmap {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("ReadOnlyMmap")
            .field("len", &self.len)
            .finish()
    }
}

impl Drop for ReadOnlyMmap {
    fn drop(&mut self) {
        #[cfg(any(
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
        // SAFETY: `self.ptr` and `self.len` were returned by `mmap` in `from_raw_fd`, remain
        // uniquely owned by `self`, and are unmapped exactly once here during `Drop`.
        unsafe {
            let _ = sys::munmap(self.ptr.as_ptr() as *mut std::ffi::c_void, self.len);
        }
    }
}

// SAFETY: `ReadOnlyMmap` exposes immutable `&[u8]` backed by a read-only OS mapping
// valid until `Drop`; safe to transfer or share across threads.
unsafe impl Send for ReadOnlyMmap {}
unsafe impl Sync for ReadOnlyMmap {}
