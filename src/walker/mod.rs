mod emit;
pub mod engine;
#[cfg(target_os = "macos")]
pub mod os_darwin;
#[cfg(all(
    target_os = "linux",
    any(
        target_arch = "x86_64",
        target_arch = "aarch64",
        target_arch = "riscv64"
    )
))]
pub mod os_linux;
pub mod os_portable;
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
mod os_posix;
mod queue;

pub use engine::*;
#[cfg(target_os = "macos")]
pub use os_darwin::DarwinDirReader;
#[cfg(all(
    target_os = "linux",
    any(
        target_arch = "x86_64",
        target_arch = "aarch64",
        target_arch = "riscv64"
    )
))]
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
    #[cfg(all(
        target_os = "linux",
        any(
            target_arch = "x86_64",
            target_arch = "aarch64",
            target_arch = "riscv64"
        )
    ))]
    {
        Arc::new(LinuxDirReader::new())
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
        Arc::new(PortableDirReader::new())
    }
}

#[cfg(test)]
#[path = "walker_tests.rs"]
mod tests;
