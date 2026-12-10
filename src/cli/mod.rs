use std::io::{self, Write};
use std::sync::atomic::AtomicBool;
use std::sync::{mpsc, Arc};

use crate::domain::{CaseMode, ScoreScheme, SearchConfig, TiebreakCriterion, WalkerConfig};
use crate::ingest::{BufferedStdoutSink, CorpusArena};
use crate::matcher::{AutomatonPrefixPruner, FzfQueryCompiler, FzfV2Evaluator};
use crate::pipeline::{
    FilterPipeline, InteractiveConfig, InteractiveController, InteractiveOutcome, LayoutMode,
    PrunerFactory,
};
use crate::ports::PrefixPruner;
use crate::ranker::{BucketRanker, TopKRanker};
use crate::tui::{stdin_is_tty, RawTtyBackend};
use crate::walker::{default_os_dir_reader, ParallelWalker};

pub const VERSION: &str = env!("CARGO_PKG_VERSION");

/// Parsed CLI options.
#[derive(Debug, Clone)]
pub struct CliOptions {
    pub filter: Option<String>,
    pub search: SearchConfig,
    pub walker: WalkerConfig,
    pub interactive: InteractiveConfig,
    pub explicit_walker_root: bool,
    pub explicit_tiebreak: bool,
    pub show_help: bool,
    pub show_version: bool,
}

impl Default for CliOptions {
    fn default() -> Self {
        Self {
            filter: None,
            search: SearchConfig::default(),
            walker: WalkerConfig::default(),
            interactive: InteractiveConfig::default(),
            explicit_walker_root: false,
            explicit_tiebreak: false,
            show_help: false,
            show_version: false,
        }
    }
}

/// Parses command-line arguments into mode and engine options:
/// `-f`/`--filter` selects non-interactive filter mode (otherwise interactive TUI),
/// search flags populate `opts.search`, `--walker*` flags populate `opts.walker`,
/// and TUI flags populate `opts.interactive`.
pub fn parse_args<I, S>(args: I) -> Result<CliOptions, String>
where
    I: IntoIterator<Item = S>,
    S: AsRef<str>,
{
    let mut opts = CliOptions::default();
    let argv: Vec<String> = args.into_iter().map(|s| s.as_ref().to_string()).collect();
    let mut i = 0usize;

    while i < argv.len() {
        let arg = &argv[i];
        match arg.as_str() {
            "-h" | "--help" => {
                opts.show_help = true;
            }
            "--version" => {
                opts.show_version = true;
            }
            "-f" | "--filter" => {
                i += 1;
                let val = argv.get(i).ok_or("--filter requires a query argument")?;
                opts.filter = Some(val.clone());
            }
            "-q" | "--query" => {
                i += 1;
                let val = argv.get(i).ok_or("--query requires an argument")?;
                opts.interactive.initial_query = val.clone();
            }
            "-e" | "--exact" => {
                opts.search.exact_default = true;
            }
            "+x" | "--no-extended" => {
                opts.search.extended = false;
            }
            "-i" | "--ignore-case" => {
                opts.search.case_mode = CaseMode::Ignore;
            }
            "+i" | "--no-ignore-case" => {
                opts.search.case_mode = CaseMode::Respect;
            }
            "--smart-case" => {
                opts.search.case_mode = CaseMode::Smart;
            }
            "--literal" => {
                opts.search.literal = true;
            }
            "+s" | "--no-sort" => {
                opts.search.sort = false;
            }
            "--read0" => {
                opts.search.delimiter = 0;
            }
            "--print0" => {
                opts.search.output_delimiter = 0;
            }
            "-m" | "--multi" => {
                opts.interactive.multi = true;
            }
            "-1" | "--select-1" => {
                opts.interactive.select_1 = true;
            }
            "-0" | "--exit-0" => {
                opts.interactive.exit_0 = true;
            }
            "--reverse" => {
                opts.interactive.layout = LayoutMode::Reverse;
            }
            "--no-color" => {
                opts.interactive.no_color = true;
            }
            "--prompt" => {
                i += 1;
                let val = argv.get(i).ok_or("--prompt requires an argument")?;
                opts.interactive.prompt = val.clone();
            }
            "--layout" => {
                i += 1;
                let val = argv.get(i).ok_or("--layout requires an argument")?;
                opts.interactive.layout = parse_layout(val)?;
            }
            "--scheme" => {
                i += 1;
                let val = argv.get(i).ok_or("--scheme requires an argument")?;
                opts.search.scheme = parse_scheme(val)?;
            }
            "--tiebreak" => {
                i += 1;
                let val = argv.get(i).ok_or("--tiebreak requires an argument")?;
                opts.search.tiebreaks = parse_tiebreaks(val)?;
                opts.search.explicit_tiebreak = true;
                opts.explicit_tiebreak = true;
                opts.interactive.explicit_tiebreak = true;
            }
            "--walker" => {
                i += 1;
                let val = argv.get(i).ok_or("--walker requires an argument")?;
                parse_walker_opts(val, &mut opts.walker)?;
            }
            "--walker-root" => {
                i += 1;
                let val = argv.get(i).ok_or("--walker-root requires a path")?;
                if !opts.explicit_walker_root {
                    opts.walker.roots.clear();
                    opts.explicit_walker_root = true;
                }
                opts.walker.roots.push(val.clone());
                // fzf allows multiple positional paths after --walker-root until next flag
                while i + 1 < argv.len()
                    && !argv[i + 1].starts_with('-')
                    && !argv[i + 1].starts_with('+')
                {
                    i += 1;
                    opts.walker.roots.push(argv[i].clone());
                }
            }
            "--walker-skip" => {
                i += 1;
                let val = argv.get(i).ok_or("--walker-skip requires a list")?;
                opts.walker.skip_dirs = parse_walker_skip(val);
            }
            "--threads" => {
                i += 1;
                let val = argv.get(i).ok_or("--threads requires a positive integer")?;
                let n: usize = val.parse().map_err(|_| format!("invalid --threads: {}", val))?;
                if n == 0 {
                    return Err("--threads must be >= 1".to_string());
                }
                opts.search.matcher_threads = Some(n);
            }
            "--walker-threads" => {
                i += 1;
                let val = argv
                    .get(i)
                    .ok_or("--walker-threads requires a positive integer")?;
                let n: usize = val
                    .parse()
                    .map_err(|_| format!("invalid --walker-threads: {}", val))?;
                if n == 0 {
                    return Err("--walker-threads must be >= 1".to_string());
                }
                opts.walker.walker_threads = Some(n);
            }
            other => {
                if let Some(val) = other.strip_prefix("--filter=") {
                    opts.filter = Some(val.to_string());
                } else if let Some(val) = other.strip_prefix("-f") {
                    if !val.is_empty() {
                        opts.filter = Some(val.to_string());
                    }
                } else if let Some(val) = other.strip_prefix("--query=") {
                    opts.interactive.initial_query = val.to_string();
                } else if let Some(val) = other.strip_prefix("--scheme=") {
                    opts.search.scheme = parse_scheme(val)?;
                } else if let Some(val) = other.strip_prefix("--tiebreak=") {
                    opts.search.tiebreaks = parse_tiebreaks(val)?;
                    opts.search.explicit_tiebreak = true;
                    opts.explicit_tiebreak = true;
                    opts.interactive.explicit_tiebreak = true;
                } else if let Some(val) = other.strip_prefix("--walker=") {
                    parse_walker_opts(val, &mut opts.walker)?;
                } else if let Some(val) = other.strip_prefix("--walker-root=") {
                    if !opts.explicit_walker_root {
                        opts.walker.roots.clear();
                        opts.explicit_walker_root = true;
                    }
                    opts.walker.roots.push(val.to_string());
                } else if let Some(val) = other.strip_prefix("--walker-skip=") {
                    opts.walker.skip_dirs = parse_walker_skip(val);
                } else if let Some(val) = other.strip_prefix("--layout=") {
                    opts.interactive.layout = parse_layout(val)?;
                } else if let Some(val) = other.strip_prefix("--prompt=") {
                    opts.interactive.prompt = val.to_string();
                } else if let Some(val) = other.strip_prefix("--threads=") {
                    let n: usize = val.parse().map_err(|_| format!("invalid --threads: {}", val))?;
                    if n == 0 {
                        return Err("--threads must be >= 1".to_string());
                    }
                    opts.search.matcher_threads = Some(n);
                } else if let Some(val) = other.strip_prefix("--walker-threads=") {
                    let n: usize = val
                        .parse()
                        .map_err(|_| format!("invalid --walker-threads: {}", val))?;
                    if n == 0 {
                        return Err("--walker-threads must be >= 1".to_string());
                    }
                    opts.walker.walker_threads = Some(n);
                } else {
                    return Err(format!("unknown option: {}", other));
                }
            }
        }
        i += 1;
    }

    Ok(opts)
}

fn parse_scheme(val: &str) -> Result<ScoreScheme, String> {
    match val {
        "default" => Ok(ScoreScheme::Default),
        "path" => Ok(ScoreScheme::Path),
        "history" => Ok(ScoreScheme::History),
        _ => Err(format!("invalid --scheme '{}': expected default|path|history", val)),
    }
}

fn parse_layout(val: &str) -> Result<LayoutMode, String> {
    match val {
        "default" => Ok(LayoutMode::Default),
        "reverse" | "reverse-list" => Ok(LayoutMode::Reverse),
        _ => Err(format!("invalid --layout '{}': expected default|reverse", val)),
    }
}

fn parse_tiebreaks(val: &str) -> Result<Vec<TiebreakCriterion>, String> {
    let mut out = Vec::new();
    for part in val.split(',') {
        let p = part.trim();
        if p.is_empty() {
            continue;
        }
        let crit = match p {
            "length" => TiebreakCriterion::Length,
            "pathname" => TiebreakCriterion::Pathname,
            "begin" => TiebreakCriterion::Begin,
            "end" => TiebreakCriterion::End,
            "index" => TiebreakCriterion::Index,
            _ => {
                return Err(format!(
                    "invalid --tiebreak '{}': expected length|pathname|begin|end|index",
                    p
                ))
            }
        };
        out.push(crit);
    }
    if out.is_empty() {
        out.push(TiebreakCriterion::Length);
    }
    Ok(out)
}

fn parse_walker_opts(val: &str, walker: &mut WalkerConfig) -> Result<(), String> {
    walker.include_files = false;
    walker.include_dirs = false;
    walker.follow_symlinks = false;
    walker.include_hidden = false;
    for part in val.split(',') {
        match part.trim() {
            "file" => walker.include_files = true,
            "dir" => walker.include_dirs = true,
            "follow" => walker.follow_symlinks = true,
            "hidden" => walker.include_hidden = true,
            "" => {}
            other => {
                return Err(format!(
                    "invalid --walker option '{}': expected file|dir|follow|hidden",
                    other
                ))
            }
        }
    }
    Ok(())
}

fn parse_walker_skip(val: &str) -> Vec<Vec<u8>> {
    val.split(',')
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(|s| s.as_bytes().to_vec())
        .collect()
}

fn print_help() {
    print!(
        "fzp {VERSION} - pure-Rust fuzzy finder\n\n\
USAGE:\n    fzp [OPTIONS]\n\n\
SEARCH:\n\
    -f, --filter=QUERY       Print matches for QUERY and exit (non-interactive)\n\
    -q, --query=STR          Initial interactive query\n\
    -e, --exact              Enable exact-match by default\n\
    +x, --no-extended        Disable extended-search syntax\n\
    -i, --ignore-case        Case-insensitive match\n\
    +i, --no-ignore-case     Case-sensitive match\n\
        --smart-case         Smart-case match (default)\n\
        --literal            Do not normalize latin script letters\n\
        --scheme=SCHEME      Scoring scheme [default|path|history]\n\
        --tiebreak=CRI[,..]  Tiebreak criteria [length|pathname|begin|end|index]\n\
    +s, --no-sort            Do not sort matches\n\n\
FILESYSTEM WALKER:\n\
        --walker=OPTS        [file][,dir][,follow][,hidden] (default: file,follow,hidden)\n\
        --walker-root=DIR    Directory root(s) to traverse (default: .)\n\
        --walker-skip=DIRS   Comma-separated directory names to skip (default: .git,node_modules)\n\
        --walker-threads=N   Override OS-tuned walker concurrency\n\
        --threads=N          Override matcher thread concurrency\n\n\
I/O & INTERFACE:\n\
        --read0              Read NUL-delimited input\n\
        --print0             Print NUL-delimited output\n\
    -m, --multi              Enable multi-select (Tab / Shift-Tab)\n\
    -1, --select-1           Auto-select if single match\n\
    -0, --exit-0             Exit immediately if no matches\n\
        --reverse            Top-down prompt layout\n\
        --layout=LAYOUT      Layout [default|reverse]\n\
        --prompt=STR         Prompt string (default: '> ')\n\
        --no-color           Disable ANSI colors\n\
    -h, --help               Show this help\n\
        --version            Show version\n"
    );
}

/// Parses argv, wires concrete backends into `FilterPipeline` or `InteractiveController`,
/// dispatches the selected execution path, and returns the process exit code.
pub fn run_from_env() -> i32 {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let opts = match parse_args(&args) {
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
        println!("fzp {}", VERSION);
        return 0;
    }

    // Wire concrete query compiler, matcher, OS directory reader, and prefix pruner.
    let compiler = Arc::new(FzfQueryCompiler);
    let evaluator = Arc::new(FzfV2Evaluator);
    let os_reader = default_os_dir_reader();
    let pruner_factory: PrunerFactory =
        Arc::new(|plan| Arc::new(AutomatonPrefixPruner::new(plan)) as Arc<dyn PrefixPruner>);

    // Walk the filesystem when --walker-root is given or stdin is a TTY; otherwise read stdin.
    let use_walker = opts.explicit_walker_root || stdin_is_tty();

    if let Some(ref query) = opts.filter {
        // Non-interactive filter mode (-f / --filter): wires BucketRanker into FilterPipeline.
        let ranker = Arc::new(BucketRanker);
        let pipeline = FilterPipeline::new(compiler, evaluator, ranker, pruner_factory);
        let stdout = io::stdout();
        let mut sink = BufferedStdoutSink::new(stdout.lock());

        let result = if use_walker {
            // Path 3: live filesystem walk with prefix pruning -> score -> rank -> emit.
            pipeline.filter_filesystem(
                os_reader,
                &opts.walker,
                query,
                &opts.search,
                opts.explicit_tiebreak,
                &mut sink,
            )
        } else if let Some(arena) = CorpusArena::try_mmap_stdin() {
            // Path 1: seekable regular-file stdin via MAP_SHARED mmap -> parallel scan -> rank -> emit.
            pipeline.filter_corpus(
                &arena,
                query,
                &opts.search,
                opts.explicit_tiebreak,
                &mut sink,
            )
        } else {
            // Path 2: piped/stream stdin over 1 MiB slabs -> persistent worker pool -> rank -> emit.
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

    // Path 4: interactive TUI mode; wires TopKRanker into InteractiveController over raw /dev/tty.
    let ranker = Arc::new(TopKRanker);
    let mut controller = InteractiveController::new(compiler, evaluator, ranker);
    let mut tty = match RawTtyBackend::open() {
        Ok(t) => t,
        Err(e) => {
            eprintln!("fzp: failed to open /dev/tty: {}", e);
            return 2;
        }
    };

    let outcome = if use_walker {
        // Stream walked batches from a background ParallelWalker into the TUI event loop.
        let (tx, rx) = mpsc::channel();
        let cancel = Arc::new(AtomicBool::new(false));
        let cancel_bg = Arc::clone(&cancel);
        let walker_cfg = opts.walker.clone();
        let reader_bg = Arc::clone(&os_reader);

        let bg_handle = std::thread::spawn(move || {
            let walker = ParallelWalker::new(reader_bg);
            let empty_plan = crate::domain::QueryPlan {
                raw_query: String::new(),
                clauses: Vec::new(),
                literal: false,
                forward: true,
            };
            let noop_pruner = AutomatonPrefixPruner::new(&empty_plan);
            walker.walk_streaming(&walker_cfg, &noop_pruner, &cancel_bg, 2048, |batch| {
                if tx.send(batch).is_err() {
                    cancel_bg.store(true, std::sync::atomic::Ordering::Relaxed);
                }
            });
        });

        let res = controller.run_streaming(&mut tty, rx, cancel, &opts.search, &opts.interactive);
        let _ = bg_handle.join();
        res
    } else {
        // Load static stdin (mmap or 4 MiB slabs) into the TUI event loop.
        match CorpusArena::from_stdin(opts.search.delimiter) {
            Ok(arena) => controller.run_static(&mut tty, arena, &opts.search, &opts.interactive),
            Err(e) => Err(e),
        }
    };

    match outcome {
        Ok(InteractiveOutcome::Selected(items)) => {
            let stdout = io::stdout();
            let mut lock = stdout.lock();
            for item in items {
                if lock.write_all(&item).is_err() {
                    return 0;
                }
                if lock.write_all(&[opts.search.output_delimiter]).is_err() {
                    return 0;
                }
            }
            let _ = lock.flush();
            0
        }
        Ok(InteractiveOutcome::NoMatch) => 1,
        Ok(InteractiveOutcome::Aborted) => 130,
        Err(e) => {
            eprintln!("fzp: {}", e);
            2
        }
    }
}
