use std::io;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
#[cfg(unix)]
use std::thread;
use std::time::{Duration, Instant};

use crate::domain::WalkedBatch;
use crate::ingest::spawn_reader_stream;
#[cfg(unix)]
use crate::ports::{ActionExecutor, PreviewRequest, PreviewRunner, PreviewSnapshot};
use crate::process::MAX_PREVIEW_BYTES;
#[cfg(unix)]
use crate::process::{AsyncPreviewRunner, PosixActionExecutor, MAX_PREVIEW_LINES};

#[cfg(unix)]
fn wait_for_final_snapshot(
    runner: &mut AsyncPreviewRunner,
    expected_gen: u64,
    timeout: Duration,
) -> PreviewSnapshot {
    let deadline = Instant::now() + timeout;
    loop {
        if let Some(snap) = runner.poll_update() {
            assert_eq!(
                snap.generation, expected_gen,
                "stale generation snapshot leaked"
            );
            if !snap.running {
                return snap;
            }
        }
        assert!(
            Instant::now() < deadline,
            "timed out waiting for preview generation {}",
            expected_gen
        );
        thread::sleep(Duration::from_millis(5));
    }
}

fn collect_batch_items(batches: impl IntoIterator<Item = WalkedBatch>) -> Vec<Vec<u8>> {
    let mut out = Vec::new();
    for batch in batches {
        for i in 0..batch.len() {
            out.push(batch.get(i).to_vec());
        }
    }
    out
}

#[cfg(unix)]
#[test]
fn preview_runner_basic_output() {
    let mut runner = AsyncPreviewRunner::new();
    runner.submit(PreviewRequest {
        generation: 1,
        command: r#"printf "line1\nline2\n""#.to_string(),
    });

    let snap = wait_for_final_snapshot(&mut runner, 1, Duration::from_secs(3));
    assert_eq!(snap.generation, 1);
    assert!(!snap.running);
    assert_eq!(snap.lines, vec![b"line1".to_vec(), b"line2".to_vec()]);
}

#[cfg(unix)]
#[test]
fn preview_runner_merges_stderr_into_output() {
    let mut runner = AsyncPreviewRunner::new();
    runner.submit(PreviewRequest {
        generation: 7,
        command: r#"printf "stdout_line\n"; printf "stderr_line\n" >&2"#.to_string(),
    });

    let snap = wait_for_final_snapshot(&mut runner, 7, Duration::from_secs(3));
    assert!(!snap.running);
    assert_eq!(
        snap.lines,
        vec![b"stdout_line".to_vec(), b"stderr_line".to_vec()]
    );
}

#[cfg(unix)]
#[test]
fn preview_runner_rapid_supersede_cancels_slow_subprocess() {
    let mut runner = AsyncPreviewRunner::new();
    runner.submit(PreviewRequest {
        generation: 1,
        command: "sleep 10".to_string(),
    });
    // Allow the child shell and `sleep` to start so process-group kill is exercised.
    thread::sleep(Duration::from_millis(30));

    let start = Instant::now();
    // Rapidly supersede multiple generations to exercise both active-group kill
    // and latest-request-wins coalescing.
    runner.submit(PreviewRequest {
        generation: 2,
        command: "sleep 10".to_string(),
    });
    runner.submit(PreviewRequest {
        generation: 3,
        command: "sleep 10".to_string(),
    });
    runner.submit(PreviewRequest {
        generation: 4,
        command: r#"printf "fresh\n""#.to_string(),
    });

    let snap = wait_for_final_snapshot(&mut runner, 4, Duration::from_secs(3));
    let elapsed = start.elapsed();

    assert_eq!(snap.generation, 4);
    assert!(!snap.running);
    assert_eq!(snap.lines, vec![b"fresh".to_vec()]);
    assert!(
        elapsed < Duration::from_millis(300),
        "superseding sleep 10 took {:?}, expected < 300ms",
        elapsed
    );
}

#[cfg(unix)]
fn wait_for_pid_file(path: &std::path::Path, timeout: Duration) -> String {
    let deadline = Instant::now() + timeout;
    loop {
        if let Ok(text) = std::fs::read_to_string(path) {
            let trimmed = text.trim();
            if !trimmed.is_empty() && trimmed.chars().all(|c| c.is_ascii_digit()) {
                return trimmed.to_string();
            }
        }
        assert!(
            Instant::now() < deadline,
            "timed out waiting for subprocess pid file {:?}",
            path
        );
        thread::sleep(Duration::from_millis(5));
    }
}

#[cfg(unix)]
fn wait_for_pid_exit(pid: &str, timeout: Duration) {
    let deadline = Instant::now() + timeout;
    loop {
        let alive = std::process::Command::new("kill")
            .args(["-0", pid])
            .stderr(std::process::Stdio::null())
            .status()
            .map(|s| s.success())
            .unwrap_or(false);
        if !alive {
            return;
        }
        assert!(
            Instant::now() < deadline,
            "subprocess pid {} still alive after cancel/drop",
            pid
        );
        thread::sleep(Duration::from_millis(5));
    }
}

#[cfg(unix)]
#[test]
fn preview_runner_cancel_and_drop_kill_active_group() {
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_nanos();
    let pid_file_1 =
        std::env::temp_dir().join(format!("fzp_prev_pid1_{}_{}", std::process::id(), nanos));
    let pid_file_2 =
        std::env::temp_dir().join(format!("fzp_prev_pid2_{}_{}", std::process::id(), nanos));

    let mut runner = AsyncPreviewRunner::new();
    runner.submit(PreviewRequest {
        generation: 1,
        command: format!("echo $$ > '{}'; exec sleep 10", pid_file_1.display()),
    });
    let pid1 = wait_for_pid_file(&pid_file_1, Duration::from_secs(2));
    runner.cancel();
    wait_for_pid_exit(&pid1, Duration::from_millis(500));
    assert!(runner.poll_update().is_none());

    runner.submit(PreviewRequest {
        generation: 2,
        command: format!("echo $$ > '{}'; exec sleep 10", pid_file_2.display()),
    });
    let pid2 = wait_for_pid_file(&pid_file_2, Duration::from_secs(2));

    let start = Instant::now();
    drop(runner);
    assert!(
        start.elapsed() < Duration::from_millis(300),
        "drop took {:?}, expected < 300ms",
        start.elapsed()
    );
    wait_for_pid_exit(&pid2, Duration::from_millis(500));

    let _ = std::fs::remove_file(&pid_file_1);
    let _ = std::fs::remove_file(&pid_file_2);
}

#[cfg(unix)]
#[test]
fn preview_runner_enforces_line_cap_without_oom() {
    let mut runner = AsyncPreviewRunner::new();
    runner.submit(PreviewRequest {
        generation: 1,
        command: "yes preview_line".to_string(),
    });

    let snap = wait_for_final_snapshot(&mut runner, 1, Duration::from_secs(3));
    assert!(!snap.running);
    assert_eq!(snap.lines.len(), MAX_PREVIEW_LINES);
    assert_eq!(snap.lines[0], b"preview_line");
}

#[cfg(unix)]
#[test]
fn preview_runner_enforces_byte_cap_without_oom() {
    let mut runner = AsyncPreviewRunner::new();
    runner.submit(PreviewRequest {
        generation: 1,
        command: "dd if=/dev/zero bs=65536 count=64 2>/dev/null".to_string(),
    });

    let snap = wait_for_final_snapshot(&mut runner, 1, Duration::from_secs(3));
    assert!(!snap.running);
    let total_bytes: usize = snap.lines.iter().map(Vec::len).sum();
    assert_eq!(total_bytes, MAX_PREVIEW_BYTES);
    assert_eq!(snap.lines.len(), 1);
}

#[cfg(unix)]
#[test]
fn posix_executor_execute_silent_exit_codes() {
    let exec = PosixActionExecutor::new();
    assert_eq!(exec.execute_silent("true").unwrap(), 0);
    assert_eq!(exec.execute_silent("exit 42").unwrap(), 42);
    assert_eq!(exec.execute_silent("echo noisy; echo err >&2").unwrap(), 0);
}

#[cfg(unix)]
#[test]
fn posix_executor_spawn_reload_streams_and_cancels_promptly() {
    let exec = PosixActionExecutor::new();

    let cancel = Arc::new(AtomicBool::new(false));
    let rx = exec
        .spawn_reload(r#"printf "alpha\nbeta\ngamma\n""#, b'\n', cancel)
        .unwrap();
    let items = collect_batch_items(rx);
    assert_eq!(
        items,
        vec![b"alpha".to_vec(), b"beta".to_vec(), b"gamma".to_vec()]
    );

    let cancel_nul = Arc::new(AtomicBool::new(false));
    let rx_nul = exec
        .spawn_reload(r#"printf "one\0two\0three""#, 0, cancel_nul)
        .unwrap();
    let items_nul = collect_batch_items(rx_nul);
    assert_eq!(
        items_nul,
        vec![b"one".to_vec(), b"two".to_vec(), b"three".to_vec()]
    );

    // Slow reloader emits one line and sleeps; first line must arrive before EOF
    // and setting `cancel` must terminate the process group promptly.
    let cancel_slow = Arc::new(AtomicBool::new(false));
    let rx_slow = exec
        .spawn_reload(
            r#"printf "first\n"; sleep 10"#,
            b'\n',
            Arc::clone(&cancel_slow),
        )
        .unwrap();

    let first_batch = rx_slow
        .recv_timeout(Duration::from_millis(500))
        .expect("first batch should flush before sleep finishes");
    assert_eq!(collect_batch_items([first_batch]), vec![b"first".to_vec()]);

    let start = Instant::now();
    cancel_slow.store(true, Ordering::Release);
    for _ in rx_slow {}
    assert!(
        start.elapsed() < Duration::from_millis(300),
        "cancelling slow reload took {:?}, expected < 300ms",
        start.elapsed()
    );
}

struct FragmentedReader {
    data: Vec<u8>,
    pos: usize,
    chunk_sizes: Vec<usize>,
    step: usize,
}

impl FragmentedReader {
    fn new(data: &[u8], chunk_sizes: &[usize]) -> Self {
        Self {
            data: data.to_vec(),
            pos: 0,
            chunk_sizes: chunk_sizes.to_vec(),
            step: 0,
        }
    }
}

impl io::Read for FragmentedReader {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        if self.pos >= self.data.len() {
            return Ok(0);
        }
        let max_chunk = self.chunk_sizes[self.step % self.chunk_sizes.len()];
        self.step += 1;
        let n = (self.data.len() - self.pos).min(max_chunk).min(buf.len());
        buf[..n].copy_from_slice(&self.data[self.pos..self.pos + n]);
        self.pos += n;
        Ok(n)
    }
}

#[test]
fn stream_reader_handles_fragmented_utf8_missing_trailing_delim_and_nul() {
    // Fragmented reads split multi-byte UTF-8 across read boundaries and omit
    // the trailing newline.
    let input = "alpha\n日本語\nomega".as_bytes();
    let reader = FragmentedReader::new(input, &[1, 2, 3, 1, 2]);
    let cancel = Arc::new(AtomicBool::new(false));
    let (rx, handle) = spawn_reader_stream(reader, b'\n', cancel);
    let items = collect_batch_items(rx);
    handle.join().unwrap();
    assert_eq!(
        items,
        vec![
            b"alpha".to_vec(),
            "日本語".as_bytes().to_vec(),
            b"omega".to_vec(),
        ]
    );

    // NUL-delimited stream with embedded newline inside a record and no trailing NUL.
    let nul_input = b"a\nb\0c\0d";
    let reader_nul = FragmentedReader::new(nul_input, &[2, 1, 2]);
    let cancel_nul = Arc::new(AtomicBool::new(false));
    let (rx_nul, handle_nul) = spawn_reader_stream(reader_nul, 0, cancel_nul);
    let items_nul = collect_batch_items(rx_nul);
    handle_nul.join().unwrap();
    assert_eq!(
        items_nul,
        vec![b"a\nb".to_vec(), b"c".to_vec(), b"d".to_vec()]
    );

    let (rx_empty, handle_empty) = spawn_reader_stream(
        io::Cursor::new(Vec::<u8>::new()),
        b'\n',
        Arc::new(AtomicBool::new(false)),
    );
    assert!(collect_batch_items(rx_empty).is_empty());
    handle_empty.join().unwrap();

    let (rx_blank, handle_blank) = spawn_reader_stream(
        io::Cursor::new(b"\n".to_vec()),
        b'\n',
        Arc::new(AtomicBool::new(false)),
    );
    assert_eq!(collect_batch_items(rx_blank), vec![Vec::<u8>::new()]);
    handle_blank.join().unwrap();
}

struct InfiniteLineReader;

impl io::Read for InfiniteLineReader {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        let pattern = b"stream_row\n";
        let mut written = 0usize;
        while written + pattern.len() <= buf.len() {
            buf[written..written + pattern.len()].copy_from_slice(pattern);
            written += pattern.len();
        }
        Ok(written)
    }
}

#[test]
fn stream_reader_honors_early_cancel_under_backpressure() {
    let cancel = Arc::new(AtomicBool::new(false));
    let (rx, handle) = spawn_reader_stream(InfiniteLineReader, b'\n', Arc::clone(&cancel));

    let first = rx
        .recv_timeout(Duration::from_secs(2))
        .expect("should receive initial batch");
    assert!(!first.is_empty());
    assert_eq!(first.get(0), b"stream_row");

    // Keep `rx` alive while cancelling to verify backpressure send does not deadlock.
    let start = Instant::now();
    cancel.store(true, Ordering::Release);
    handle.join().unwrap();
    drop(rx);
    assert!(
        start.elapsed() < Duration::from_millis(300),
        "reader stream cancel took {:?}, expected < 300ms",
        start.elapsed()
    );
}

#[cfg(unix)]
#[test]
fn managed_process_group_concurrent_kill_and_reap_clears_pgid_before_return() {
    use crate::process::{
        set_new_process_group, shell_command, ManagedProcessGroup, ProcessGroupRegistry,
    };

    // Short-lived children: hammer concurrent `kill()` while `reap()` runs to verify
    // mutex serialization clears `active_pgid` without deadlock or post-reap state leak.
    for _ in 0..25 {
        let mut cmd = shell_command("exit 0");
        cmd.stdin(std::process::Stdio::null())
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null());
        set_new_process_group(&mut cmd);
        let mut child = cmd.spawn().unwrap();
        let pid = child.id();
        let group = Arc::new(ManagedProcessGroup::new(pid));
        assert_eq!(group.active_pgid(), Some(pid));

        let killer_group = Arc::clone(&group);
        let killer = thread::spawn(move || {
            killer_group.kill();
        });
        group.reap(&mut child, false, || false);
        assert_eq!(group.active_pgid(), None);
        killer.join().unwrap();
        // Calling `kill()` after reap must be a no-op with `active_pgid == None`.
        group.kill();
        assert_eq!(group.active_pgid(), None);
    }

    // Long-running child tracked in `ProcessGroupRegistry`: concurrent `kill_all()`
    // must wake `reap()` immediately, terminate the group, and allow clean unregistration.
    let registry = Arc::new(ProcessGroupRegistry::new());
    let mut cmd = shell_command("sleep 10");
    cmd.stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null());
    set_new_process_group(&mut cmd);
    let mut child = cmd.spawn().unwrap();
    let group = registry.register(child.id());
    assert_eq!(registry.active_count(), 1);
    let killer_reg = Arc::clone(&registry);
    let start = Instant::now();
    let killer = thread::spawn(move || {
        thread::sleep(Duration::from_millis(20));
        killer_reg.kill_all();
    });
    group.reap(&mut child, false, || false);
    registry.unregister(&group);
    killer.join().unwrap();
    assert_eq!(group.active_pgid(), None);
    assert_eq!(registry.active_count(), 0);
    assert!(
        start.elapsed() < Duration::from_millis(300),
        "reap did not wake promptly after concurrent kill: {:?}",
        start.elapsed()
    );
}

#[cfg(unix)]
#[test]
fn preview_runner_cancel_kills_child_that_closed_stdio_before_exiting() {
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_nanos();
    let pid_file = std::env::temp_dir().join(format!(
        "fzp_prev_closed_io_{}_{}",
        std::process::id(),
        nanos
    ));

    let mut runner = AsyncPreviewRunner::new();
    runner.submit(PreviewRequest {
        generation: 1,
        command: format!(
            "echo $$ > '{}'; echo done; exec 1>&- 2>&-; exec sleep 10",
            pid_file.display()
        ),
    });
    let pid = wait_for_pid_file(&pid_file, Duration::from_secs(2));
    // Give the shell a moment to close stdout/stderr and enter `reap`.
    thread::sleep(Duration::from_millis(40));

    let start = Instant::now();
    runner.cancel();
    wait_for_pid_exit(&pid, Duration::from_millis(500));
    drop(runner);
    assert!(
        start.elapsed() < Duration::from_millis(400),
        "cancel/drop took {:?} on closed-stdio child",
        start.elapsed()
    );

    let _ = std::fs::remove_file(&pid_file);
}

#[cfg(unix)]
#[test]
fn posix_executor_cancel_reloads_kills_descendant_process_trees() {
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_nanos();
    let pid_file =
        std::env::temp_dir().join(format!("fzp_reload_tree_{}_{}", std::process::id(), nanos));

    let exec = PosixActionExecutor::new();
    let cancel = Arc::new(AtomicBool::new(false));
    let rx = exec
        .spawn_reload(
            &format!(
                "sleep 10 & child=$!; echo $child > '{}'; echo ready; wait $child",
                pid_file.display()
            ),
            b'\n',
            Arc::clone(&cancel),
        )
        .unwrap();

    let first = rx
        .recv_timeout(Duration::from_secs(2))
        .expect("should receive initial line before wait");
    assert_eq!(collect_batch_items([first]), vec![b"ready".to_vec()]);
    let descendant_pid = wait_for_pid_file(&pid_file, Duration::from_secs(2));

    let start = Instant::now();
    exec.cancel_reloads();
    wait_for_pid_exit(&descendant_pid, Duration::from_millis(500));
    for _ in rx {}
    assert!(
        start.elapsed() < Duration::from_millis(400),
        "cancel_reloads took {:?}",
        start.elapsed()
    );

    let _ = std::fs::remove_file(&pid_file);
}

#[cfg(unix)]
#[test]
fn posix_executor_spawn_reload_kills_child_when_receiver_dropped() {
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_nanos();
    let pid_file =
        std::env::temp_dir().join(format!("fzp_reload_drop_{}_{}", std::process::id(), nanos));

    let exec = PosixActionExecutor::new();
    let cancel = Arc::new(AtomicBool::new(false));
    let rx = exec
        .spawn_reload(
            &format!(
                "echo $$ > '{}'; while true; do echo line; done",
                pid_file.display()
            ),
            b'\n',
            cancel,
        )
        .unwrap();

    let pid = wait_for_pid_file(&pid_file, Duration::from_secs(2));
    let _ = rx.recv_timeout(Duration::from_secs(2)).unwrap();
    drop(rx);
    wait_for_pid_exit(&pid, Duration::from_millis(500));

    let _ = std::fs::remove_file(&pid_file);
}

#[test]
fn line_collector_handles_bare_cr_crlf_utf8_cap_errors_and_dirty_gating() {
    use crate::process::preview::LineCollector;

    // Progress-bar bare `\r` overwrites, CRLF across chunk boundaries, and trailing `\r`.
    let mut lc = LineCollector::new();
    assert!(lc.snapshot_if_dirty(1).is_none());
    lc.push_chunk(b"10%\r50%\r100%\nhello\r");
    let snap = lc.snapshot_if_dirty(1).expect("dirty after chunk");
    assert_eq!(snap.lines, vec![b"100%".to_vec(), b"hello".to_vec()]);
    assert!(
        lc.snapshot_if_dirty(1).is_none(),
        "must not re-snapshot when no new bytes arrived"
    );

    // Split `\r\n`: `\n` completes `"hello"` rather than wiping it.
    lc.push_chunk(b"\nkeep\r");
    // Split bare `\r` followed by replacement text: wipes `"keep"`.
    lc.push_chunk(b"overwritten\ndone\r");
    let final_snap = lc.finish(1);
    assert_eq!(
        final_snap.lines,
        vec![
            b"100%".to_vec(),
            b"hello".to_vec(),
            b"overwritten".to_vec(),
            b"done".to_vec(),
        ]
    );

    // UTF-8 boundary cap: splitting a 4-byte emoji right at `MAX_PREVIEW_BYTES` walks back
    // to a valid UTF-8 boundary instead of leaving truncated bytes.
    let mut utf8_lc = LineCollector::new();
    let prefix = vec![b'a'; MAX_PREVIEW_BYTES - 2];
    utf8_lc.push_chunk(&prefix);
    utf8_lc.push_chunk("🦀tail".as_bytes());
    assert!(utf8_lc.is_capped());
    // Error lines must still append after reaching the byte cap.
    utf8_lc.push_error_line(b"preview read error: io".to_vec());
    let utf8_snap = utf8_lc.finish(2);
    assert_eq!(utf8_snap.lines.len(), 2);
    assert!(std::str::from_utf8(&utf8_snap.lines[0]).is_ok());
    assert_eq!(utf8_snap.lines[0].len(), MAX_PREVIEW_BYTES - 2);
    assert_eq!(utf8_snap.lines[1], b"preview read error: io");

    // Cross-chunk multi-byte UTF-8 split across the cap boundary.
    let mut split_lc = LineCollector::new();
    let base = vec![b'x'; MAX_PREVIEW_BYTES - 2];
    let emoji = "🦀".as_bytes();
    split_lc.push_chunk(&base);
    split_lc.push_chunk(&emoji[..1]);
    split_lc.push_chunk(&emoji[1..]);
    assert!(split_lc.is_capped());
    let split_snap = split_lc.finish(3);
    assert!(std::str::from_utf8(&split_snap.lines[0]).is_ok());
    assert_eq!(split_snap.lines[0].len(), MAX_PREVIEW_BYTES - 2);
}
