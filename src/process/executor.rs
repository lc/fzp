use std::collections::VecDeque;
#[cfg(unix)]
use std::fs::OpenOptions;
use std::io;
use std::process::{ChildStdout, ExitStatus, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{mpsc, Arc, Mutex};
use std::thread;

use crate::domain::WalkedBatch;
#[cfg(not(unix))]
use crate::ingest::stream::stream_reader_while;
#[cfg(unix)]
use crate::ingest::stream::stream_unix_fd_while;
use crate::ingest::stream::STREAM_CHANNEL_CAPACITY;
use crate::ports::ActionExecutor;
#[cfg(unix)]
use crate::process::reconnect_stdin_to_tty;
use crate::process::{
    set_new_process_group, shell_command, ManagedProcessGroup, ProcessGroupRegistry,
};

fn exit_status_code(status: ExitStatus) -> i32 {
    if let Some(code) = status.code() {
        return code;
    }
    #[cfg(unix)]
    {
        use std::os::unix::process::ExitStatusExt;
        if let Some(sig) = status.signal() {
            return 128 + sig;
        }
    }
    1
}

/// Streams a reload child's stdout pipe into `tx`.
///
/// Returns `true` strictly on natural EOF with all records delivered; returns `false` on
/// cancellation, receiver disconnect, or any `poll`/`read` error so the caller kills the
/// process group before reaping instead of waiting indefinitely.
#[cfg(unix)]
fn stream_reload_stdout(
    stdout: ChildStdout,
    delimiter: u8,
    cancel: &AtomicBool,
    group: &ManagedProcessGroup,
    tx: &mpsc::SyncSender<WalkedBatch>,
) -> bool {
    use std::os::fd::AsRawFd;

    let is_aborted = || cancel.load(Ordering::Acquire) || group.is_killed();
    let finished_normally =
        stream_unix_fd_while(stdout.as_raw_fd(), delimiter, false, &is_aborted, tx);
    drop(stdout);
    finished_normally
}

#[cfg(not(unix))]
fn stream_reload_stdout(
    mut stdout: ChildStdout,
    delimiter: u8,
    cancel: &AtomicBool,
    group: &ManagedProcessGroup,
    tx: &mpsc::SyncSender<WalkedBatch>,
) -> bool {
    let is_aborted = || cancel.load(Ordering::Acquire) || group.is_killed();
    stream_reader_while(&mut stdout, delimiter, false, &is_aborted, tx)
}

/// POSIX implementation of `ActionExecutor` for `--bind` shell actions and `FZP_DEFAULT_COMMAND`.
#[derive(Debug, Default, Clone)]
pub struct PosixActionExecutor {
    active_reloads: Arc<ProcessGroupRegistry>,
}

impl PosixActionExecutor {
    pub fn new() -> Self {
        Self::default()
    }
}

impl ActionExecutor for PosixActionExecutor {
    fn execute_foreground(&self, cmd: &str) -> io::Result<i32> {
        let mut command = shell_command(cmd);

        // Attach interactive foreground commands directly to `/dev/tty` so tools
        // like `$EDITOR` work even when `fzp`'s stdin/stdout are pipes.
        #[cfg(unix)]
        if let Ok(tty) = OpenOptions::new().read(true).write(true).open("/dev/tty") {
            if let (Ok(tty_in), Ok(tty_out)) = (tty.try_clone(), tty.try_clone()) {
                command
                    .stdin(Stdio::from(tty_in))
                    .stdout(Stdio::from(tty_out))
                    .stderr(Stdio::from(tty));
            }
        }

        let status = command.status()?;
        Ok(exit_status_code(status))
    }

    fn execute_silent(&self, cmd: &str) -> io::Result<i32> {
        let status = shell_command(cmd)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status()?;
        Ok(exit_status_code(status))
    }

    fn exec_become(&self, cmd: &str) -> io::Result<()> {
        #[cfg(unix)]
        {
            use std::os::unix::process::CommandExt;
            reconnect_stdin_to_tty();
            Err(shell_command(cmd).exec())
        }
        #[cfg(not(unix))]
        {
            let code = self.execute_foreground(cmd)?;
            std::process::exit(code);
        }
    }

    fn spawn_reload(
        &self,
        cmd: &str,
        delimiter: u8,
        cancel: Arc<AtomicBool>,
    ) -> io::Result<mpsc::Receiver<WalkedBatch>> {
        if cancel.load(Ordering::Acquire) {
            let (_tx, rx) = mpsc::sync_channel(1);
            return Ok(rx);
        }

        let mut command = shell_command(cmd);
        command
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::null());
        set_new_process_group(&mut command);

        let mut child = command.spawn()?;
        let group = self.active_reloads.register(child.id());

        let stdout = match child.stdout.take() {
            Some(s) => s,
            None => {
                group.reap(&mut child, true, || true);
                self.active_reloads.unregister(&group);
                return Err(io::Error::other("reload stdout pipe missing"));
            }
        };

        if cancel.load(Ordering::Acquire) || group.is_killed() {
            drop(stdout);
            group.reap(&mut child, true, || true);
            self.active_reloads.unregister(&group);
            let (_tx, rx) = mpsc::sync_channel(1);
            return Ok(rx);
        }

        let (tx, rx) = mpsc::sync_channel::<WalkedBatch>(STREAM_CHANNEL_CAPACITY);

        let child_slot = Arc::new(Mutex::new(Some((child, stdout))));
        let child_for_thread = Arc::clone(&child_slot);
        let group_for_thread = Arc::clone(&group);
        let registry_for_thread = Arc::clone(&self.active_reloads);

        let spawn_res = thread::Builder::new()
            .name("fzp-reload".to_string())
            .spawn(move || {
                let (mut child, stdout) = child_for_thread
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .take()
                    .expect("reload child moved to worker thread");

                let finished_normally =
                    stream_reload_stdout(stdout, delimiter, &cancel, &group_for_thread, &tx);

                // Signal stream EOF to the consumer before reaping the child.
                drop(tx);

                let force_kill = !finished_normally || cancel.load(Ordering::Acquire);
                group_for_thread.reap(&mut child, force_kill, || cancel.load(Ordering::Acquire));
                registry_for_thread.unregister(&group_for_thread);
            });

        if let Err(err) = spawn_res {
            if let Some((mut child, stdout)) =
                child_slot.lock().unwrap_or_else(|e| e.into_inner()).take()
            {
                drop(stdout);
                group.reap(&mut child, true, || true);
            }
            self.active_reloads.unregister(&group);
            return Err(err);
        }

        Ok(rx)
    }

    fn cancel_reloads(&self) {
        self.active_reloads.kill_all();
    }
}

/// Action invocation recorded by `MockActionExecutor`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RecordedAction {
    Foreground(String),
    Silent(String),
    Become(String),
    Reload { cmd: String, delimiter: u8 },
}

/// Deterministic in-memory `ActionExecutor` for headless TUI and unit tests.
#[derive(Debug, Default)]
pub struct MockActionExecutor {
    actions: Mutex<Vec<RecordedAction>>,
    reload_batches: Mutex<VecDeque<Vec<WalkedBatch>>>,
}

impl MockActionExecutor {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn push_reload_batches(&self, batches: Vec<WalkedBatch>) {
        self.reload_batches.lock().unwrap().push_back(batches);
    }

    pub fn recorded_actions(&self) -> Vec<RecordedAction> {
        self.actions.lock().unwrap().clone()
    }
}

impl ActionExecutor for MockActionExecutor {
    fn execute_foreground(&self, cmd: &str) -> io::Result<i32> {
        self.actions
            .lock()
            .unwrap()
            .push(RecordedAction::Foreground(cmd.to_string()));
        Ok(0)
    }

    fn execute_silent(&self, cmd: &str) -> io::Result<i32> {
        self.actions
            .lock()
            .unwrap()
            .push(RecordedAction::Silent(cmd.to_string()));
        Ok(0)
    }

    fn exec_become(&self, cmd: &str) -> io::Result<()> {
        self.actions
            .lock()
            .unwrap()
            .push(RecordedAction::Become(cmd.to_string()));
        Ok(())
    }

    fn spawn_reload(
        &self,
        cmd: &str,
        delimiter: u8,
        cancel: Arc<AtomicBool>,
    ) -> io::Result<mpsc::Receiver<WalkedBatch>> {
        self.actions.lock().unwrap().push(RecordedAction::Reload {
            cmd: cmd.to_string(),
            delimiter,
        });
        let (tx, rx) = mpsc::channel();
        if let Some(batches) = self.reload_batches.lock().unwrap().pop_front() {
            for batch in batches {
                if cancel.load(Ordering::Acquire) {
                    break;
                }
                if tx.send(batch).is_err() {
                    break;
                }
            }
        }
        Ok(rx)
    }
}
