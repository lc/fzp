# fzp

`fzp` is an interactive command-line fuzzy finder for files and text. Type a few characters to narrow a list, then press Enter to print your selection to standard output.

Run it on its own to pick a file, pipe in any list of lines, or use `--filter` to find matches in scripts. It implements fzf-style search syntax and a subset of fzf's options, with previews, multiple selection, and shell keybindings. It is written in Rust with no external crate dependencies; it does not require `fzf` to run.

## Install

Build from a source checkout with Rust 1.88+ and Cargo. Run these commands from the repository directory:

```bash
# Build release binary (target/release/fzp)
cargo build --release --locked

# Or install into ~/.cargo/bin
cargo install --path . --locked
fzp --version
```

Ensure `~/.cargo/bin` is on your `PATH` after installing. Interactive mode requires a terminal with `/dev/tty`; its backend targets macOS and Linux (x86_64, aarch64, riscv64, and arm on Linux). Other platforms are not supported for interactive use.

## Usage

```bash
# Pick a file in the current directory
fzp

# Pick from any list of lines
printf '%s\n' apple banana cherry | fzp

# Pick a tracked file and preview its contents (requires git and cat)
git ls-files | fzp --preview 'cat {}'

# Use part of the terminal, with the prompt at the top
fzp --walker-root /path/to/repo --height=40% --layout=reverse --border

# Filter piped stdin or regular files non-interactively
find /path/to/repo -type f | fzp -f "srcmainrs"
fzp -f "srcmainrs" < file_list.txt

# Walk a directory tree and filter in one pass
fzp --walker-root /path/to/repo -f "src .rs !test"
```

### Controls and input

| Key | Action |
|---|---|
| Type / Backspace | Edit the search query |
| Up / Down (or Ctrl-P / Ctrl-N) | Move through matches |
| Enter | Print the highlighted item, or selected items with `--multi`, and exit |
| Esc / Ctrl-C | Cancel |
| Tab / Shift-Tab | With `--multi`, toggle selection and move down / up |
| Shift-Up / Shift-Down | Scroll the preview |

Input is newline-delimited by default. Piped or redirected stdin supplies the list. When stdin is a terminal, `fzp` walks the current directory or runs the configured default command. An explicit `--walker-root DIR...` overrides stdin and the default command in both interactive and filter modes.

The walker includes hidden files and follows symlinks by default, skips directories named `.git` and `node_modules`, and does **not** read `.gitignore`. Use `--walker=file` to exclude hidden entries and stop following symlinks, or pipe `git ls-files` / `rg --files` to choose the file list yourself. `--walker-skip=.git,node_modules,target` replaces the default skip list.

Use `--read0 --print0` for NUL-delimited records, for example when filenames may contain newlines:

```bash
find . -type f -print0 | fzp --read0 --print0 -m
```

### Previews, fields, and bindings

`--preview` runs a shell command for the highlighted item. `{}` expands to that item, `{1}` / `{2}` to fields, `{q}` to the query, and `{+}` to selected items. These placeholders are shell-quoted automatically; keep the command template quoted when passing it to `fzp`.

```bash
# Search the text field of ripgrep output; preview the matching file
rg --line-number --color=always fn src/ \
  | fzp --ansi -d : --nth=3.. --preview 'cat {1}'

# Put the preview below the list and toggle it with Ctrl-T
fzp --preview 'cat {}' --preview-window 'down,40%,wrap' \
  --bind 'ctrl-t:toggle-preview'
```

The ripgrep example uses `:` as a field separator and assumes paths do not contain colons. Field indices start at 1; `-1` is the last field and `3..` means field 3 onward. `--nth` limits matching; `--with-nth` changes displayed and searchable text while selection output retains the original record (with ANSI codes removed when `--ansi` is enabled).

Bindings use `KEY:ACTION`, commas between bindings, and `+` between chained actions. For example, `--bind 'ctrl-a:select-all,ctrl-d:deselect-all'` adds selection shortcuts with `--multi`. Preview and execute commands require the programs named in those commands to be installed.

### Shell integration

Add **one** of these lines to the configuration file for your shell:

```bash
# ~/.zshrc
eval "$(fzp --zsh)"

# ~/.bashrc
eval "$(fzp --bash)"

# ~/.config/fish/config.fish
fzp --fish | source
```

These bind Ctrl-T to insert file paths, Ctrl-R to search command history, and Alt-C to change directory. They replace existing bindings for those keys.

## Query Syntax & Flags

### Extended-Search Syntax

| Token | Meaning |
|---|---|
| `term` | Fuzzy subsequence match |
| `'term` | Exact substring match (toggles to fuzzy under `-e`) |
| `^term` | Exact prefix match |
| `term$` | Exact suffix match |
| `^term$` | Exact full-line match |
| `!term` | Inverse exact match (`!'term` fuzzy, `!^term` prefix, `!term$` suffix) |
| `a b` | Logical AND (space-separated) |
| `a \| b` | Logical OR |

### Supported Flags, Environment & Exit Status

Run `fzp -h` for option descriptions and examples. Quote filter queries so the shell does not interpret spaces, `!`, `|`, or `$`.

- **Search**: `-f`/`--filter=QUERY`, `-q`/`--query=STR`, `-e`/`--exact`, `+x`/`--no-extended`, `-i`/`--ignore-case`, `+i`/`--no-ignore-case`, `--smart-case`, `--literal`, `--scheme=default|path|history`, `--tiebreak=length|pathname|begin|end|index`, `+s`/`--no-sort`, `--tac`
- **Fields & ANSI**: `--ansi`, `-d`/`--delimiter=STR`, `--nth=N[,..]`, `--with-nth=N[,..]`
- **Preview & Actions**: `--preview=CMD`, `--preview-window=OPTS`, `--bind=BINDINGS` (`reload`, `execute`, `execute-silent`, `become`, `change`, `start`, `load`, `focus`, preview & selection actions), `--expect=KEYS`, `--print-query`
- **Layout & Headers**: `--height=[~]HEIGHT[%]`, `--min-height=N`, `--border[=STYLE]`, `--reverse`, `--layout=default|reverse`, `--header=STR`, `--header-lines=N`, `--prompt=STR`, `--no-color`
- **Walker & Concurrency**: `--walker=[file][,dir][,follow][,hidden]`, `--walker-root DIR...`, `--walker-skip=DIRS`, `--walker-threads=N`, `--threads=N`
- **I/O & Shell**: `--read0`, `--print0`, `-m`/`--multi`, `-1`/`--select-1`, `-0`/`--exit-0`, `--zsh`, `--bash`, `--fish`, `-h`/`--help`, `--version`
- **Environment**: `FZP_DEFAULT_OPTS` (falls back to `FZF_DEFAULT_OPTS`); `FZP_DEFAULT_COMMAND` (falls back to `FZF_DEFAULT_COMMAND`) when stdin is a terminal and no explicit `--walker-root` is set, including with `--filter`; shell widgets read `FZP_CMD`, `FZP_CTRL_T_COMMAND`, `FZP_CTRL_T_OPTS`, `FZP_ALT_C_COMMAND`, `FZP_ALT_C_OPTS`, and `FZP_CTRL_R_OPTS`
- **Exit Status**: `0` match/selected, `1` no match, `2` error, `130` aborted

Command-line options override environment defaults. Fallback to an `FZF_*` variable happens only when its `FZP_*` counterpart is unset. If your fzf configuration contains unsupported options, use `FZP_DEFAULT_OPTS='' fzp` to start without them. An empty `FZP_DEFAULT_COMMAND` disables the fallback command and uses the walker.

Streaming pipe filters use up to 16 matcher workers, including for ANSI stripping, field selection and `--tac`. Set `--threads=N` to use fewer. Header skipping and empty queries with transforms or `--tac` still buffer the input.

### Current Limitations (vs `fzf`)

`fzp` is not a drop-in replacement for every fzf workflow. Search syntax, scoring, and ordering are tested against `fzf 0.70.0` for the covered cases; this is not a guarantee of complete compatibility. Unsupported options produce an error, including options inherited from `FZF_DEFAULT_OPTS`.

The following fzf features are not implemented:

- `-d`/`--delimiter` supports whitespace, literal strings, and positive or negated ASCII character classes (`[...]` / `[^...]`), but not arbitrary regexes such as `[:/]+`
- `--bind` does not yet support dynamic transform actions (`transform-*`, `bg-transform`, `pos`, or `preview(...)` command override)
- `--multi=MAX` count limits and custom selection markers (`-m`/`--multi` Tab toggling is supported)
- `--color=...` custom palettes, `--info=inline`, `--keep-right`, `--cycle`, and mouse scroll/click
- `--history=FILE` query history persistence
- `--tiebreak=chunk`, `--algo=v1`, `--tmux`, and `--listen` HTTP control server
- Interactive mode outside the macOS/Linux backends listed above; a portable `std::fs` walker exists but does not provide a native Windows TUI
- Vertical SIMD batch DP is implemented for `aarch64` NEON only (`x86_64` uses SSE2 byte scanning with scalar DP); regular-file `mmap` and directory prefix pruning apply to `-f` filter mode only

## Performance

For the effect of changes within `fzp`, see the [before-and-after measurements and methodology](benches/README.md). The following tables compare two different tools, `fzf 0.70.0` and `fzp` at `e6985bb`.

These measurements used an Apple M4 Max with 16 cores and an APFS tree of 805,936 files (77.5 MB). The harness built a million-line path list (96.5 MB) from that tree, cleared both tools' default options and commands, and drained output through a pipe. Filter, walk and load times are medians of three runs. Each filter matched the reference output and exit status on the measured input transport. Live filters returned the same file sets. Interactive pipe tests selected the same top record.

### Non-interactive filter (`-f`) through a POSIX pipe

| Workload (1M lines) | `fzf 0.70.0` | `fzp` | Speedup |
|---|---:|---:|---:|
| `""` (empty passthrough) | 413.5 ms | 34.1 ms | 12.12× |
| `a` (961k matches) | 607.9 ms | 59.7 ms | 10.18× |
| `srcmainrs` (63k matches) | 102.8 ms | 29.0 ms | 3.55× |
| `lib .h !test` (238k matches) | 261.0 ms | 37.0 ms | 7.06× |
| `zzzznonexistent` (0 matches, rare byte) | 55.5 ms | 24.8 ms | 2.23× |
| `eioauyrtns` (17k matches, common letters) | 73.3 ms | 26.5 ms | 2.77× |
| `--tiebreak=end,begin,length -f libbin` | 230.1 ms | 39.6 ms | 5.81× |
| `--ansi -f srcmainrs` (full SGR) | 303.9 ms | 33.8 ms | 9.00× |
| `-d / --nth=-1 -f mainrs` | 161.9 ms | 28.7 ms | 5.63× |
| `--tac -f ""` | 431.7 ms | 51.0 ms | 8.46× |
| `--ansi -d : --with-nth=3.. --nth=1 --tac --print-query -f fnmain` | 1741.5 ms | 158.0 ms | 11.02× |
| UTF-8 lines, `libbinpy` | 295.7 ms | 41.3 ms | 7.16× |
| UTF-8 lines, `cafélib` | 989.7 ms | 83.3 ms | 11.88× |

### Regular-file redirection, live walks and interactive load

The interactive load test runs each tool on a pseudoterminal with `--bind load:accept`.

| Workload | `fzf 0.70.0` | `fzp` | Speedup |
|---|---:|---:|---:|
| Regular file (`mmap`, 1M), `""` / `a` / `srcmainrs` | 428.3 / 649.3 / 108.7 ms | 21.1 / 45.1 / 12.7 ms | 20.26× / 14.38× / 8.59× |
| Regular file (`mmap`, 1M), `lib .h !test` / `eioauyrtns` | 261.7 / 73.1 ms | 21.9 / 9.6 ms | 11.97× / 7.62× |
| Live walk, `""` / `zzzznonexistent` / `eioauyrtns` | 1574.4 / 1240.7 / 1222.3 ms | 732.6 / 716.2 / 745.6 ms | 2.15× / 1.73× / 1.64× |
| Live walk, `srcmainrs` / `lib .h !test` | 1325.2 / 1589.7 ms | 912.2 / 645.2 ms | 1.45× / 2.46× |
| Interactive load (1M pipe), `""` / `srcmainrs` / `a` | 72.0 / 99.0 / 107.8 ms | 31.8 / 36.2 / 37.4 ms | 2.27× / 2.74× / 2.88× |
| Interactive load (1M pipe), `lib .h !test` | 215.4 ms | 39.0 ms | 5.53× |
| Interactive load (20k long lines), `handlerresult` | 193.5 ms | 39.2 ms | 4.94× |
| Interactive load (200k SGR, `--ansi -d : --with-nth=3..`), `fn` | 236.6 ms | 18.3 ms | 12.92× |
| Interactive load (live walk), `""` / `srcmainrs` | 1275.5 / 1382.5 ms | 778.2 / 808.3 ms | 1.64× / 1.71× |

### Interactive typing latency

The timer starts at the last key or paste write and stops at a complete result draw for the final query and expected count. Each case ran 21 times with 5 ms between keys except for the single-write paste. Earlier typing numbers subtracted scheduled delays and are no longer comparable.

| Workload | `fzf` p50 | `fzf` p95 | `fzp` p50 | `fzp` p95 |
|---|---:|---:|---:|---:|
| 1M, alternate `a`, `e`, `i`, `o`, `s` with backspaces | 17.31 ms | 21.90 ms | 5.38 ms | 5.64 ms |
| 1M, erase `srcmain` then type `lib` | 46.37 ms | 55.26 ms | 8.99 ms | 9.60 ms |
| 1M, paste `libbinpy` | 19.65 ms | 22.62 ms | 4.70 ms | 5.11 ms |
| 200k SGR with field selection, erase `srcmain` then type `lib` | 7.31 ms | 10.05 ms | 1.57 ms | 1.65 ms |
| 20k long lines, erase `handler` then type `speciaz` | 59.84 ms | 75.85 ms | 1.24 ms | 9.05 ms |

### Peak memory footprint

Each value comes from one `/usr/bin/time -l` run with stdout drained through a pipe.

| Workload | `fzf` | `fzp` |
|---|---:|---:|
| Live walk, `zzzznonexistent` | 168.4 MiB | 3.1 MiB |
| Pipe (1M), `srcmainrs` | 166.6 MiB | 23.5 MiB |
| Pipe (1M), `a` | 294.8 MiB | 172.6 MiB |
| Regular file (1M), `""` | 169.5 MiB | 1.1 MiB |

Run locally with Python 3.9+, `fzf 0.70.0`, and `/usr/bin/time` installed. Results depend on the machine, input tree and filesystem cache.

```bash
cargo build --release
python3 benches/compare_fzf.py /path/to/large/directory
```

## Development

`rust-toolchain.toml` pins Rust 1.95.0 with rustfmt and Clippy for development and CI. Rustup selects it automatically in this repository. The minimum supported compiler remains Rust 1.88; use an explicit toolchain override to check it.

Format Rust code with `cargo fmt --all`. The repository uses rustfmt's standard 2021 style, configured in `rustfmt.toml`; CI checks formatting, Clippy lints, tests, docs, and MSRV on pushes and pull requests.

Run the unit and integration tests and check formatting and lints:

```bash
cargo test --release --locked
python3 -B -m unittest discover -s benches -v
cargo fmt --all -- --check
cargo clippy --all-targets -- -D warnings
```

Install `fzf 0.70.0` to exercise differential parity tests and Python 3 for the real-terminal integration test. Those tests return early when their tools are unavailable; a passing test run without them does not verify parity or the real terminal. Shell syntax checks also depend on the corresponding shells being installed.

Source layout:

```text
src/
├── cli/               Argument parsing, env/bind parsers, and mode dispatch
├── domain/ & ports/   Core types, query/UI specs, and trait interfaces
├── pipeline/          Filter, streaming pipe, interactive controller, and renderer
├── text/              ANSI handling, field transforms, and placeholders
├── process/           Async preview runner and POSIX action/reload executor
├── walker/            Parallel directory traversal (macOS, Linux, portable)
├── ingest/            Read-only mmap, slab arena, streaming pipe, and output sink
├── matcher/ & ranker/ Query compiler, prefix pruner, SIMD scorer, and rankers
├── shell/             Embedded zsh, bash, and fish integration scripts
└── tui/               Raw /dev/tty backend (alt-screen + inline) and test mock
```
