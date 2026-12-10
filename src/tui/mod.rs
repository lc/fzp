mod inline_geom;
#[cfg(any(
    test,
    target_os = "macos",
    all(
        target_os = "linux",
        any(
            target_arch = "x86_64",
            target_arch = "aarch64",
            target_arch = "riscv64",
            target_arch = "arm"
        )
    )
))]
pub(crate) mod key_decode;
pub mod mock_tty;
pub mod raw_tty;

pub use mock_tty::MockTerminalBackend;
pub use raw_tty::{stdin_is_tty, RawTtyBackend};
