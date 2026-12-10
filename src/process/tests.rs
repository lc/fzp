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
#[cfg(unix)]
use crate::process::{
    AsyncPreviewRunner, PosixActionExecutor, MAX_PREVIEW_BYTES, MAX_PREVIEW_LINES,
};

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
    assert_eq!(
        exec.execute_silent("echo noisy; echo err >&2").unwrap(),
        0
    );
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

    let (rx_empty, handle_empty) =
        spawn_reader_stream(io::Cursor::new(Vec::<u8>::new()), b'\n', Arc::new(AtomicBool::new(false)));
    assert!(collect_batch_items(rx_empty).is_empty());
    handle_empty.join().unwrap();

    let (rx_blank, handle_blank) =
        spawn_reader_stream(io::Cursor::new(b"\n".to_vec()), b'\n', Arc::new(AtomicBool::new(false)));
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
