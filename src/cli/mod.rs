//! CLI entry point, option parsing re-exports, and execution-mode dispatch.

pub mod args;
pub mod bind_parse;
pub mod env_opts;

#[cfg(test)]
mod args_tests;
#[cfg(test)]
mod bind_parse_tests;

pub use args::{parse_args, parse_args_with_env, print_help, print_version, CliOptions, VERSION};

use std::io::{self, Write};
use std::process::Stdio;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{mpsc, Arc};
use std::time::Duration;

use crate::domain::QueryPlan;
use crate::ingest::{spawn_stdin_stream, BufferedStdoutSink, CorpusArena};
use crate::matcher::{AutomatonPrefixPruner, FzfQueryCompiler, FzfV2Evaluator};
use crate::pipeline::{
    FilterPipeline, FilterStats, InteractiveController, InteractiveOutcome, PrunerFactory,
};
use crate::ports::{ActionExecutor, PrefixPruner, ResultSink, TerminalBackend};
use crate::process::{
    kill_process_group, set_new_process_group, shell_command, AsyncPreviewRunner,
    PosixActionExecutor,
};
use crate::ranker::{BucketRanker, TopKRanker};
use crate::shell;
use crate::tui::{stdin_is_tty, RawTtyBackend};
use crate::walker::{default_os_dir_reader, ParallelWalker};

const WALKER_CHANNEL_CAPACITY: usize = 16;

/// Parses env defaults + argv, dispatches filter or interactive mode, and returns the exit code.
pub fn run_from_env() -> i32 {
    let env_args = match env_opts::read_default_opts() {
        Ok(v) => v,
        Err(msg) => {
            eprintln!("fzp: {}", msg);
            return 2;
        }
    };

    let opts = match parse_args_with_env(&env_args, std::env::args().skip(1)) {
        Ok(o) => o,
        Err(msg) => {
            eprintln!("fzp: {}", msg);
            return 2;
        }
    };

    if opts.show_help {
        print_help();
        return 0;
    }
    if opts.show_version {
        print_version();
        return 0;
    }
    if let Some(kind) = opts.shell {
        print!("{}", shell::script(kind));
        return 0;
    }

    let compiler = Arc::new(FzfQueryCompiler);
    let evaluator = Arc::new(FzfV2Evaluator);
    let os_reader = default_os_dir_reader();
    let pruner_factory: PrunerFactory =
        Arc::new(|plan| Arc::new(AutomatonPrefixPruner::new(plan)) as Arc<dyn PrefixPruner>);

    // Walk the filesystem (or run `FZP_DEFAULT_COMMAND`) when `--walker-root` was passed on
    // CLI argv or stdin is a TTY; otherwise read piped/redirected stdin.
    let use_walker = opts.explicit_walker_root || stdin_is_tty();
    let default_cmd = if use_walker && !opts.explicit_walker_root {
        match env_opts::read_default_command() {
            Ok(cmd) => cmd,
            Err(msg) => {
                eprintln!("fzp: {}", msg);
                return 2;
            }
        }
    } else {
        None
    };

    if let Some(ref query) = opts.filter {
        let ranker = Arc::new(BucketRanker);
        let pipeline = FilterPipeline::new(compiler, evaluator, ranker, pruner_factory);
        let stdout = io::stdout();
        let mut sink = BufferedStdoutSink::new(stdout.lock());

        let result = if use_walker {
            if let Some(ref cmd) = default_cmd {
                run_filter_default_command(&pipeline, cmd, query, &opts, &mut sink)
            } else {
                // Live filesystem walk with prefix pruning -> score -> rank -> emit.
                pipeline.filter_filesystem(
                    os_reader,
                    &opts.walker,
                    query,
                    &opts.search,
                    opts.explicit_tiebreak,
                    &mut sink,
                )
            }
        } else if let Some(arena) = CorpusArena::try_mmap_stdin() {
            // Seekable regular-file stdin via MAP_SHARED mmap -> parallel scan -> rank -> emit.
            pipeline.filter_corpus(
                &arena,
                query,
                &opts.search,
                opts.explicit_tiebreak,
                &mut sink,
            )
        } else {
            // Piped/stream stdin over 1 MiB slabs -> persistent worker pool -> rank -> emit.
            let stdin = io::stdin();
            pipeline.filter_reader_streaming(
                stdin.lock(),
                query,
                &opts.search,
                opts.explicit_tiebreak,
                &mut sink,
            )
        };

        return match result {
            Ok(stats) => {
                if stats.matched_count > 0 {
                    0
                } else {
                    1
                }
            }
            Err(e) if e.kind() == io::ErrorKind::BrokenPipe => 0,
            Err(e) => {
                eprintln!("fzp: {}", e);
                2
            }
        };
    }

    // Interactive TUI mode.
    let ranker = Arc::new(TopKRanker);
    let executor: Arc<dyn ActionExecutor> = Arc::new(PosixActionExecutor::new());
    let mut controller = InteractiveController::new(compiler, evaluator, ranker)
        .with_action_executor(Arc::clone(&executor));
    if opts.interactive.preview.is_some() {
        controller = controller.with_preview_runner(Box::new(AsyncPreviewRunner::new()));
    }

    let open_tty = || -> io::Result<Box<dyn TerminalBackend>> {
        RawTtyBackend::open()
            .map(|t| Box::new(t) as Box<dyn TerminalBackend>)
            .map_err(|e| io::Error::new(e.kind(), format!("failed to open /dev/tty: {e}")))
    };

    let outcome = if use_walker {
        if let Some(cmd) = default_cmd {
            let cancel = Arc::new(AtomicBool::new(false));
            match executor.spawn_reload(&cmd, opts.search.delimiter, Arc::clone(&cancel)) {
                Ok(rx) => {
                    let res = controller.run_streaming_lazy(
                        open_tty,
                        rx,
                        Arc::clone(&cancel),
                        &opts.search,
                        &opts.interactive,
                    );
                    cancel.store(true, Ordering::Release);
                    res
                }
                Err(e) => Err(e),
            }
        } else {
            // Stream walked batches over a bounded channel from a background ParallelWalker.
            let (tx, rx) = mpsc::sync_channel(WALKER_CHANNEL_CAPACITY);
            let cancel = Arc::new(AtomicBool::new(false));
            let cancel_bg = Arc::clone(&cancel);
            let walker_cfg = opts.walker.clone();
            let reader_bg = Arc::clone(&os_reader);

            let bg_handle = std::thread::spawn(move || {
                let walker = ParallelWalker::new(reader_bg);
                let empty_plan = QueryPlan {
                    clauses: Vec::new(),
                    literal: false,
                    forward: true,
                };
                let noop_pruner = AutomatonPrefixPruner::new(&empty_plan);
                walker.walk_streaming(&walker_cfg, &noop_pruner, &cancel_bg, 2048, |mut batch| {
                    loop {
                        if cancel_bg.load(Ordering::Acquire) {
                            return;
                        }
                        match tx.try_send(batch) {
                            Ok(()) => return,
                            Err(mpsc::TrySendError::Full(b)) => {
                                batch = b;
                                std::thread::sleep(Duration::from_millis(1));
                            }
                            Err(mpsc::TrySendError::Disconnected(_)) => {
                                cancel_bg.store(true, Ordering::Release);
                                return;
                            }
                        }
                    }
                });
            });

            let res = controller.run_streaming_lazy(
                open_tty,
                rx,
                Arc::clone(&cancel),
                &opts.search,
                &opts.interactive,
            );
            cancel.store(true, Ordering::Release);
            // Detach the walker thread so exit is never blocked by slow filesystems.
            drop(bg_handle);
            res
        }
    } else {
        // Stream piped or redirected stdin live into the TUI without blocking to EOF.
        let cancel = Arc::new(AtomicBool::new(false));
        let (rx, bg_handle) = spawn_stdin_stream(opts.search.delimiter, Arc::clone(&cancel));
        let res = controller.run_streaming_lazy(
            open_tty,
            rx,
            Arc::clone(&cancel),
            &opts.search,
            &opts.interactive,
        );
        cancel.store(true, Ordering::Release);
        // Detach the stdin reader thread on exit so slow or infinite producers cannot delay exit.
        drop(bg_handle);
        res
    };

    executor.cancel_reloads();

    let out_delim = opts.search.output_delimiter;
    let expect_active = !opts.interactive.expect.is_empty();
    match outcome {
        Ok(InteractiveOutcome::Selected(items)) => {
            match write_interactive_output(
                opts.search.print_query,
                &controller.last_query,
                expect_active,
                controller.last_expect_key.as_deref(),
                &items,
                out_delim,
            ) {
                Ok(()) => 0,
                Err(e) if e.kind() == io::ErrorKind::BrokenPipe => 0,
                Err(e) => {
                    eprintln!("fzp: {}", e);
                    2
                }
            }
        }
        Ok(InteractiveOutcome::NoMatch) => {
            if opts.search.print_query || expect_active {
                match write_interactive_output(
                    opts.search.print_query,
                    &controller.last_query,
                    expect_active,
                    controller.last_expect_key.as_deref(),
                    &[],
                    out_delim,
                ) {
                    Ok(()) => 1,
                    Err(e) if e.kind() == io::ErrorKind::BrokenPipe => 1,
                    Err(e) => {
                        eprintln!("fzp: {}", e);
                        2
                    }
                }
            } else {
                1
            }
        }
        Ok(InteractiveOutcome::Aborted) => 130,
        Err(e) => {
            eprintln!("fzp: {}", e);
            2
        }
    }
}

fn run_filter_default_command(
    pipeline: &FilterPipeline,
    cmd: &str,
    query: &str,
    opts: &CliOptions,
    sink: &mut dyn ResultSink,
) -> io::Result<FilterStats> {
    let mut command = shell_command(cmd);
    command
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::inherit());
    set_new_process_group(&mut command);

    let mut child = command.spawn()?;
    let pid = child.id();
    let stdout = child.stdout.take().ok_or_else(|| {
        kill_process_group(pid);
        let _ = child.kill();
        let _ = child.wait();
        io::Error::other("default command stdout pipe missing")
    })?;

    let res = pipeline.filter_reader_streaming(
        stdout,
        query,
        &opts.search,
        opts.explicit_tiebreak,
        sink,
    );
    if res.is_err() {
        kill_process_group(pid);
        let _ = child.kill();
    }
    let _ = child.wait();
    res
}

fn write_interactive_output(
    print_query: bool,
    last_query: &str,
    expect_active: bool,
    expect_key: Option<&str>,
    items: &[Vec<u8>],
    out_delim: u8,
) -> io::Result<()> {
    let stdout = io::stdout();
    let mut lock = stdout.lock();
    if print_query {
        lock.write_all(last_query.as_bytes())?;
        lock.write_all(&[out_delim])?;
    }
    if expect_active {
        lock.write_all(expect_key.unwrap_or("").as_bytes())?;
        lock.write_all(&[out_delim])?;
    }
    for item in items {
        lock.write_all(item)?;
        lock.write_all(&[out_delim])?;
    }
    lock.flush()
}
