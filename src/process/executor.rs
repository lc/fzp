use std::collections::VecDeque;
#[cfg(unix)]
use std::fs::OpenOptions;
use std::io;
use std::process::{ExitStatus, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{mpsc, Arc, Mutex};
use std::thread;
use std::time::Duration;

use crate::domain::WalkedBatch;
#[cfg(not(unix))]
use crate::ingest::stream::stream_reader_to_sender;
#[cfg(unix)]
use crate::ingest::stream::stream_unix_fd_to_sender;
use crate::ports::ActionExecutor;
use crate::process::{kill_process_group, set_new_process_group, shell_command};

const RELOAD_CHANNEL_CAPACITY: usize = 16;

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

/// POSIX implementation of `ActionExecutor` for `--bind` shell actions.
#[derive(Debug, Default, Clone, Copy)]
pub struct PosixActionExecutor;

impl PosixActionExecutor {
    pub fn new() -> Self {
        Self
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
        let pid = child.id();
        let stdout = child.stdout.take().ok_or_else(|| {
            kill_process_group(pid);
            let _ = child.kill();
            let _ = child.wait();
            io::Error::other("reload stdout pipe missing")
        })?;

        let (tx, rx) = mpsc::sync_channel::<WalkedBatch>(RELOAD_CHANNEL_CAPACITY);

        let child_slot = Arc::new(Mutex::new(Some((child, stdout))));
        let child_for_thread = Arc::clone(&child_slot);
        let spawn_res = thread::Builder::new()
            .name("fzp-reload".to_string())
            .spawn(move || {
                let (mut child, stdout) = child_for_thread
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .take()
                    .expect("reload child moved to worker thread");
                let finished_normally = {
                    #[cfg(unix)]
                    {
                        use std::os::fd::AsRawFd;
                        let ok =
                            stream_unix_fd_to_sender(stdout.as_raw_fd(), delimiter, &cancel, &tx);
                        drop(stdout);
                        ok
                    }
                    #[cfg(not(unix))]
                    {
                        let mut reader = stdout;
                        stream_reader_to_sender(&mut reader, delimiter, &cancel, &tx)
                    }
                };

                // Signal stream EOF to the consumer before reaping the child.
                drop(tx);

                if !finished_normally || cancel.load(Ordering::Acquire) {
                    kill_process_group(pid);
                    let _ = child.kill();
                    let _ = child.wait();
                } else {
                    loop {
                        match child.try_wait() {
                            Ok(Some(_)) | Err(_) => break,
                            Ok(None) => {
                                if cancel.load(Ordering::Acquire) {
                                    kill_process_group(pid);
                                    let _ = child.kill();
                                    let _ = child.wait();
                                    break;
                                }
                                thread::sleep(Duration::from_millis(5));
                            }
                        }
                    }
                }
            });

        if let Err(err) = spawn_res {
            if let Some((mut child, stdout)) = child_slot
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .take()
            {
                drop(stdout);
                kill_process_group(pid);
                let _ = child.kill();
                let _ = child.wait();
            }
            return Err(err);
        }

        Ok(rx)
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
