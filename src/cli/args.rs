//! Command-line argument parsing and usage text.

use super::bind_parse;
use crate::domain::{
    BorderStyle, CaseMode, ExpectKey, HeightSpec, PreviewSpec, PreviewWindowSpec, ScoreScheme,
    SearchConfig, TiebreakCriterion, WalkerConfig,
};
use crate::pipeline::{InteractiveConfig, LayoutMode};
use crate::shell::ShellKind;
use crate::text::fields::{parse_delimiter, parse_field_ranges};

pub const VERSION: &str = env!("CARGO_PKG_VERSION");

/// Parsed CLI options.
#[derive(Debug, Clone, Default)]
pub struct CliOptions {
    pub filter: Option<String>,
    pub search: SearchConfig,
    pub walker: WalkerConfig,
    pub interactive: InteractiveConfig,
    pub explicit_walker_root: bool,
    pub explicit_tiebreak: bool,
    pub show_help: bool,
    pub show_version: bool,
    pub shell: Option<ShellKind>,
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
    parse_args_with_env(std::iter::empty::<&str>(), args)
}

/// Parses `FZP_DEFAULT_OPTS` / `FZF_DEFAULT_OPTS` tokens followed by CLI argv tokens.
///
/// Options in `cli_args` override `env_args`, and `--walker-root` only marks
/// `explicit_walker_root` when passed on CLI argv so default env options never hijack piped stdin.
pub fn parse_args_with_env<I1, S1, I2, S2>(env_args: I1, cli_args: I2) -> Result<CliOptions, String>
where
    I1: IntoIterator<Item = S1>,
    S1: AsRef<str>,
    I2: IntoIterator<Item = S2>,
    S2: AsRef<str>,
{
    let mut opts = CliOptions::default();
    let mut pending_preview_window = PreviewWindowSpec::default();
    parse_args_into(&mut opts, &mut pending_preview_window, env_args, true)?;
    parse_args_into(&mut opts, &mut pending_preview_window, cli_args, false)?;
    Ok(opts)
}

fn parse_args_into<I, S>(
    opts: &mut CliOptions,
    pending_preview_window: &mut PreviewWindowSpec,
    args: I,
    from_env: bool,
) -> Result<(), String>
where
    I: IntoIterator<Item = S>,
    S: AsRef<str>,
{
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
            "--zsh" => {
                opts.shell = Some(ShellKind::Zsh);
            }
            "--bash" => {
                opts.shell = Some(ShellKind::Bash);
            }
            "--fish" => {
                opts.shell = Some(ShellKind::Fish);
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
            "+e" | "--no-exact" => {
                opts.search.exact_default = false;
            }
            "-x" | "--extended" => {
                opts.search.extended = true;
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
            "--no-literal" => {
                opts.search.literal = false;
            }
            "--sort" => {
                opts.search.sort = true;
            }
            "+s" | "--no-sort" => {
                opts.search.sort = false;
            }
            "--tac" => {
                opts.search.tac = true;
            }
            "--no-tac" => {
                opts.search.tac = false;
            }
            "--ansi" => {
                opts.search.ansi = true;
            }
            "--no-ansi" => {
                opts.search.ansi = false;
            }
            "--print-query" => {
                opts.search.print_query = true;
            }
            "--no-print-query" => {
                opts.search.print_query = false;
            }
            "--read0" => {
                opts.search.delimiter = 0;
            }
            "--no-read0" => {
                opts.search.delimiter = b'\n';
            }
            "--print0" => {
                opts.search.output_delimiter = 0;
            }
            "--no-print0" => {
                opts.search.output_delimiter = b'\n';
            }
            "-d" | "--delimiter" => {
                i += 1;
                let val = argv.get(i).ok_or("--delimiter requires an argument")?;
                opts.search.field_transform.delimiter = parse_delimiter(val)?;
            }
            "--nth" => {
                i += 1;
                let val = argv.get(i).ok_or("--nth requires an argument")?;
                opts.search.field_transform.nth = parse_field_ranges(val)?;
            }
            "--with-nth" => {
                i += 1;
                let val = argv.get(i).ok_or("--with-nth requires an argument")?;
                opts.search.field_transform.with_nth = parse_field_ranges(val)?;
            }
            "--header" => {
                i += 1;
                let val = argv.get(i).ok_or("--header requires an argument")?;
                opts.interactive.header = parse_header_lines(val);
            }
            "--header-lines" => {
                i += 1;
                let val = argv
                    .get(i)
                    .ok_or("--header-lines requires a non-negative integer")?;
                opts.search.header_lines = parse_header_lines_count(val)?;
            }
            "-m" | "--multi" => {
                opts.interactive.multi = true;
            }
            "+m" | "--no-multi" => {
                opts.interactive.multi = false;
            }
            "-1" | "--select-1" => {
                opts.interactive.select_1 = true;
            }
            "--no-select-1" => {
                opts.interactive.select_1 = false;
            }
            "-0" | "--exit-0" => {
                opts.interactive.exit_0 = true;
            }
            "--no-exit-0" => {
                opts.interactive.exit_0 = false;
            }
            "--reverse" => {
                opts.interactive.layout = LayoutMode::Reverse;
            }
            "--no-color" => {
                opts.interactive.no_color = true;
            }
            "--height" => {
                i += 1;
                let val = argv.get(i).ok_or("--height requires an argument")?;
                opts.interactive.height = bind_parse::parse_height_spec(val)?;
            }
            "--no-height" => {
                opts.interactive.height = HeightSpec::FullScreen;
            }
            "--min-height" => {
                i += 1;
                let val = argv
                    .get(i)
                    .ok_or("--min-height requires a positive integer")?;
                opts.interactive.min_height = parse_min_height(val)?;
            }
            "--border" => {
                // Consume the next token as a border style unless it looks like another flag.
                if let Some(next) = argv.get(i + 1) {
                    if !next.starts_with('-') && !next.starts_with('+') {
                        opts.interactive.border = bind_parse::parse_border_style(next)?;
                        i += 1;
                    } else {
                        opts.interactive.border = BorderStyle::Rounded;
                    }
                } else {
                    opts.interactive.border = BorderStyle::Rounded;
                }
            }
            "--no-border" => {
                opts.interactive.border = BorderStyle::None;
            }
            "--preview" => {
                i += 1;
                let val = argv.get(i).ok_or("--preview requires a command argument")?;
                apply_preview_command(opts, pending_preview_window, val);
            }
            "--preview-window" => {
                i += 1;
                let val = argv
                    .get(i)
                    .ok_or("--preview-window requires a specification")?;
                apply_preview_window(opts, pending_preview_window, val)?;
            }
            "--bind" => {
                i += 1;
                let val = argv.get(i).ok_or("--bind requires a specification")?;
                opts.interactive
                    .bindings
                    .extend(bind_parse::parse_bind_spec(val)?);
            }
            "--expect" => {
                i += 1;
                let val = argv.get(i).ok_or("--expect requires a key list")?;
                extend_expect(
                    &mut opts.interactive.expect,
                    bind_parse::parse_expect_spec(val)?,
                );
            }
            "--no-expect" => {
                opts.interactive.expect.clear();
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
                let val = argv
                    .get(i)
                    .ok_or("--walker-root requires a path")?
                    .clone();
                apply_walker_roots(opts, val, &argv, &mut i, from_env);
            }
            "--walker-skip" => {
                i += 1;
                let val = argv.get(i).ok_or("--walker-skip requires a list")?;
                opts.walker.skip_dirs = parse_walker_skip(val);
            }
            "--threads" => {
                i += 1;
                let val = argv.get(i).ok_or("--threads requires a positive integer")?;
                opts.search.matcher_threads = Some(parse_positive_usize("--threads", val)?);
            }
            "--walker-threads" => {
                i += 1;
                let val = argv
                    .get(i)
                    .ok_or("--walker-threads requires a positive integer")?;
                opts.walker.walker_threads = Some(parse_positive_usize("--walker-threads", val)?);
            }
            other => {
                if let Some(val) = other.strip_prefix("--filter=") {
                    opts.filter = Some(val.to_string());
                } else if let Some(val) = other.strip_prefix("-f") {
                    opts.filter = Some(val.to_string());
                } else if let Some(val) = other.strip_prefix("--query=") {
                    opts.interactive.initial_query = val.to_string();
                } else if let Some(val) = other.strip_prefix("-q") {
                    opts.interactive.initial_query = val.to_string();
                } else if let Some(val) = other.strip_prefix("--delimiter=") {
                    opts.search.field_transform.delimiter = parse_delimiter(val)?;
                } else if let Some(val) = other.strip_prefix("-d") {
                    opts.search.field_transform.delimiter = parse_delimiter(val)?;
                } else if let Some(val) = other.strip_prefix("--nth=") {
                    opts.search.field_transform.nth = parse_field_ranges(val)?;
                } else if let Some(val) = other.strip_prefix("--with-nth=") {
                    opts.search.field_transform.with_nth = parse_field_ranges(val)?;
                } else if let Some(val) = other.strip_prefix("--header=") {
                    opts.interactive.header = parse_header_lines(val);
                } else if let Some(val) = other.strip_prefix("--header-lines=") {
                    opts.search.header_lines = parse_header_lines_count(val)?;
                } else if let Some(val) = other.strip_prefix("--height=") {
                    opts.interactive.height = bind_parse::parse_height_spec(val)?;
                } else if let Some(val) = other.strip_prefix("--min-height=") {
                    opts.interactive.min_height = parse_min_height(val)?;
                } else if let Some(val) = other.strip_prefix("--border=") {
                    opts.interactive.border = bind_parse::parse_border_style(val)?;
                } else if let Some(val) = other.strip_prefix("--preview=") {
                    apply_preview_command(opts, pending_preview_window, val);
                } else if let Some(val) = other.strip_prefix("--preview-window=") {
                    apply_preview_window(opts, pending_preview_window, val)?;
                } else if let Some(val) = other.strip_prefix("--bind=") {
                    opts.interactive
                        .bindings
                        .extend(bind_parse::parse_bind_spec(val)?);
                } else if let Some(val) = other.strip_prefix("--expect=") {
                    extend_expect(
                        &mut opts.interactive.expect,
                        bind_parse::parse_expect_spec(val)?,
                    );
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
                    apply_walker_roots(opts, val.to_string(), &argv, &mut i, from_env);
                } else if let Some(val) = other.strip_prefix("--walker-skip=") {
                    opts.walker.skip_dirs = parse_walker_skip(val);
                } else if let Some(val) = other.strip_prefix("--layout=") {
                    opts.interactive.layout = parse_layout(val)?;
                } else if let Some(val) = other.strip_prefix("--prompt=") {
                    opts.interactive.prompt = val.to_string();
                } else if let Some(val) = other.strip_prefix("--threads=") {
                    opts.search.matcher_threads = Some(parse_positive_usize("--threads", val)?);
                } else if let Some(val) = other.strip_prefix("--walker-threads=") {
                    opts.walker.walker_threads =
                        Some(parse_positive_usize("--walker-threads", val)?);
                } else {
                    return Err(format!("unknown option: {}", other));
                }
            }
        }
        i += 1;
    }

    Ok(())
}

fn apply_walker_roots(
    opts: &mut CliOptions,
    first_root: String,
    argv: &[String],
    i: &mut usize,
    from_env: bool,
) {
    opts.walker.roots.clear();
    if !from_env {
        opts.explicit_walker_root = true;
    }
    opts.walker.roots.push(first_root);
    // fzf allows multiple positional paths after --walker-root until the next flag.
    while *i + 1 < argv.len() && !argv[*i + 1].starts_with('-') && !argv[*i + 1].starts_with('+') {
        *i += 1;
        opts.walker.roots.push(argv[*i].clone());
    }
}

fn extend_expect(target: &mut Vec<ExpectKey>, parsed: Vec<ExpectKey>) {
    for ek in parsed {
        if let Some(existing) = target.iter_mut().find(|e| e.key == ek.key) {
            existing.name = ek.name;
        } else {
            target.push(ek);
        }
    }
}

fn apply_preview_command(
    opts: &mut CliOptions,
    pending_window: &PreviewWindowSpec,
    cmd: &str,
) {
    if cmd.is_empty() {
        opts.interactive.preview = None;
    } else if let Some(ref mut spec) = opts.interactive.preview {
        spec.command = cmd.to_string();
    } else {
        opts.interactive.preview = Some(PreviewSpec {
            command: cmd.to_string(),
            window: pending_window.clone(),
        });
    }
}

fn apply_preview_window(
    opts: &mut CliOptions,
    pending_window: &mut PreviewWindowSpec,
    val: &str,
) -> Result<(), String> {
    bind_parse::parse_preview_window_into(pending_window, val)?;
    if let Some(ref mut spec) = opts.interactive.preview {
        spec.window = pending_window.clone();
    }
    Ok(())
}

fn parse_header_lines(val: &str) -> Vec<String> {
    if val.is_empty() {
        Vec::new()
    } else {
        val.split('\n').map(String::from).collect()
    }
}

fn parse_header_lines_count(val: &str) -> Result<usize, String> {
    val.parse::<usize>()
        .map_err(|_| format!("invalid --header-lines '{}'", val))
}

fn parse_positive_usize(flag: &str, val: &str) -> Result<usize, String> {
    let n: usize = val
        .parse()
        .map_err(|_| format!("invalid {flag}: {val}"))?;
    if n == 0 {
        return Err(format!("{flag} must be >= 1"));
    }
    Ok(n)
}

fn parse_min_height(val: &str) -> Result<u16, String> {
    // Accept fzf's single trailing `+` form (e.g. `10+`) while rejecting repeated `+` suffixes.
    let digits = val.strip_suffix('+').unwrap_or(val);
    let n: u16 = digits
        .parse()
        .map_err(|_| format!("invalid --min-height '{}'", val))?;
    if n == 0 {
        return Err("--min-height must be >= 1".to_string());
    }
    Ok(n)
}

fn parse_scheme(val: &str) -> Result<ScoreScheme, String> {
    match val {
        "default" => Ok(ScoreScheme::Default),
        "path" => Ok(ScoreScheme::Path),
        "history" => Ok(ScoreScheme::History),
        _ => Err(format!(
            "invalid --scheme '{}': expected default|path|history",
            val
        )),
    }
}

fn parse_layout(val: &str) -> Result<LayoutMode, String> {
    match val {
        "default" => Ok(LayoutMode::Default),
        "reverse" => Ok(LayoutMode::Reverse),
        _ => Err(format!(
            "invalid --layout '{}': expected default|reverse",
            val
        )),
    }
}

fn parse_tiebreaks(val: &str) -> Result<Vec<TiebreakCriterion>, String> {
    let mut out = Vec::new();
    for part in val.split(',') {
        let p = part.trim();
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
    Ok(out)
}

fn parse_walker_opts(val: &str, walker: &mut WalkerConfig) -> Result<(), String> {
    let mut include_files = false;
    let mut include_dirs = false;
    let mut follow_symlinks = false;
    let mut include_hidden = false;
    for part in val.split(',') {
        match part.trim() {
            "file" => include_files = true,
            "dir" => include_dirs = true,
            "follow" => follow_symlinks = true,
            "hidden" => include_hidden = true,
            "" => {}
            other => {
                return Err(format!(
                    "invalid --walker option '{}': expected file|dir|follow|hidden",
                    other
                ))
            }
        }
    }
    if !include_files && !include_dirs {
        return Err(
            "invalid --walker: at least one of 'file' or 'dir' must be specified".to_string(),
        );
    }
    walker.include_files = include_files;
    walker.include_dirs = include_dirs;
    walker.follow_symlinks = follow_symlinks;
    walker.include_hidden = include_hidden;
    Ok(())
}

fn parse_walker_skip(val: &str) -> Vec<Vec<u8>> {
    val.split(',')
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(|s| s.as_bytes().to_vec())
        .collect()
}

pub fn print_help() {
    print!(
        "fzp {VERSION} - pure-Rust fuzzy finder\n\n\
USAGE:\n    fzp [OPTIONS]\n\n\
SEARCH:\n\
    -f, --filter=QUERY       Print matches for QUERY and exit (non-interactive)\n\
    -q, --query=STR          Initial interactive query\n\
    -e, --exact              Enable exact-match by default\n\
    +e, --no-exact           Disable exact-match by default\n\
    -x, --extended           Enable extended-search syntax (default)\n\
    +x, --no-extended        Disable extended-search syntax\n\
    -i, --ignore-case        Case-insensitive match\n\
    +i, --no-ignore-case     Case-sensitive match\n\
        --smart-case         Smart-case match (default)\n\
        --literal            Do not normalize latin script letters\n\
        --scheme=SCHEME      Scoring scheme [default|path|history]\n\
        --tiebreak=CRI[,..]  Tiebreak criteria [length|pathname|begin|end|index]\n\
    +s, --no-sort            Do not sort matches\n\
        --sort               Sort matches (default)\n\
        --tac                Reverse the order of input\n\
    -d, --delimiter=STR      Field delimiter for --nth / --with-nth\n\
        --nth=N[,..]         Limit search scope to selected fields\n\
        --with-nth=N[,..]    Transform displayed/searchable fields\n\n\
FILESYSTEM WALKER:\n\
        --walker=OPTS        [file][,dir][,follow][,hidden] (default: file,follow,hidden)\n\
        --walker-root=DIR    Directory root(s) to traverse (default: .)\n\
        --walker-skip=DIRS   Comma-separated directory names to skip (default: .git,node_modules)\n\
        --walker-threads=N   Override OS-tuned walker concurrency\n\
        --threads=N          Override matcher thread concurrency\n\n\
INTERFACE & PREVIEW:\n\
    -m, --multi              Enable multi-select (Tab / Shift-Tab)\n\
    +m, --no-multi           Disable multi-select\n\
    -1, --select-1           Auto-select if single match\n\
    -0, --exit-0             Exit immediately if no matches\n\
        --height=[~]HEIGHT[%] Display below cursor instead of fullscreen\n\
        --min-height=N       Minimum height when --height is given in percent\n\
        --layout=LAYOUT      Layout [default|reverse]\n\
        --reverse            Top-down prompt layout\n\
        --border[=STYLE]     Draw border [rounded|sharp|bold|double|horizontal|vertical|top|bottom|left|right|none]\n\
        --ansi               Enable processing of ANSI color codes\n\
        --no-color           Disable ANSI colors\n\
        --prompt=STR         Prompt string (default: '> ')\n\
        --header=STR         Static header text\n\
        --header-lines=N     Treat first N input lines as non-matchable header\n\
        --preview=CMD        Command to preview highlighted line\n\
        --preview-window=OPT Preview window geometry and behavior\n\
        --bind=BINDINGS      Custom key and event bindings\n\
        --expect=KEYS        Comma-separated keys that complete fzp and print the key\n\n\
I/O & SHELL:\n\
        --read0              Read NUL-delimited input\n\
        --print0             Print NUL-delimited output\n\
        --print-query        Print query as the first output line\n\
        --zsh                Print zsh keybinding integration script\n\
        --bash               Print bash keybinding integration script\n\
        --fish               Print fish keybinding integration script\n\
    -h, --help               Show this help\n\
        --version            Show version\n"
    );
}

pub fn print_version() {
    println!("fzp {}", VERSION);
}
