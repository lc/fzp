use std::io;
use std::sync::atomic::AtomicBool;
use std::sync::{mpsc, Arc};

use crate::domain::WalkedBatch;

/// Request submitted to a `PreviewRunner`.
#[derive(Debug, Clone)]
pub struct PreviewRequest {
    pub generation: u64,
    pub command: String,
}

/// Output snapshot produced by a `PreviewRunner`.
#[derive(Debug, Clone)]
pub struct PreviewSnapshot {
    pub generation: u64,
    pub lines: Vec<Vec<u8>>,
    pub running: bool,
}

/// Asynchronous preview command runner with latest-request-wins cancellation.
pub trait PreviewRunner: Send {
    /// Submits a new preview command, cancelling any older running command.
    fn submit(&mut self, req: PreviewRequest);

    /// Cancels any currently running preview command and drops queued work.
    fn cancel(&mut self);

    /// Non-blocking poll for the latest preview output snapshot.
    fn poll_update(&mut self) -> Option<PreviewSnapshot>;

    /// Registers an optional wakeup callback invoked whenever a new snapshot is published.
    fn set_on_update(&mut self, _on_update: Option<Arc<dyn Fn() + Send + Sync>>) {}
}

/// Subprocess executor for `--bind` actions (`execute`, `execute-silent`, `become`, `reload`).
pub trait ActionExecutor: Send + Sync {
    /// Runs `cmd` synchronously in the foreground attached to `/dev/tty` (caller suspends raw mode).
    fn execute_foreground(&self, cmd: &str) -> io::Result<i32>;

    /// Runs `cmd` synchronously with stdio redirected to `/dev/null`.
    fn execute_silent(&self, cmd: &str) -> io::Result<i32>;

    /// Replaces the current process with `sh -c <cmd>` (`execvp`). Only returns on exec failure.
    fn exec_become(&self, cmd: &str) -> io::Result<()>;

    /// Spawns `sh -c <cmd>` and streams delimiter-separated batches into the returned receiver.
    /// Setting `cancel` terminates the spawned process group promptly.
    fn spawn_reload(
        &self,
        cmd: &str,
        delimiter: u8,
        cancel: Arc<AtomicBool>,
    ) -> io::Result<mpsc::Receiver<WalkedBatch>>;

    /// Synchronously terminates any active process groups started via `spawn_reload`.
    fn cancel_reloads(&self) {}
}
