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

Measured against `fzf 0.70.0` on Apple M4 Max (16 cores: 12P+4E, APFS) over a 786,847-file live tree (76.0 MB) and a 1,000,000-line (97.7 MB) path corpus built from it, with `FZP_DEFAULT_OPTS`/`FZF_DEFAULT_OPTS` cleared. All runs drain stdout through a real pipe (never `/dev/null`). All stdin filter workloads matched `fzf 0.70.0` byte for byte, all live walks matched the exact file set, and interactive pipe runs matched the top selected item.

### Non-interactive filter (`-f`), POSIX pipe (`cat corpus | tool | drain`)

| Workload (1M lines, 97.7 MB) | `fzf 0.70.0` | `fzp` | Speedup |
|---|---:|---:|---:|
| `""` (empty passthrough) | 426.3 ms | 34.1 ms | 12.48x |
| `a` (962k matches) | 616.8 ms | 62.2 ms | 9.92x |
| `srcmainrs` (65k matches) | 107.3 ms | 29.7 ms | 3.62x |
| `lib .h !test` (244k matches) | 263.1 ms | 37.3 ms | 7.06x |
| `zzzznonexistent` (0 matches, rare byte) | 61.2 ms | 29.4 ms | 2.08x |
| `eioauyrtns` (18k matches, common letters) | 84.7 ms | 26.6 ms | 3.18x |
| `--tiebreak=end,begin,length -f libbin` | 232.6 ms | 38.2 ms | 6.09x |
| `--ansi -f srcmainrs` (full SGR) | 312.3 ms | 44.5 ms | 7.01x |
| `-d / --nth=-1 -f mainrs` | 160.3 ms | 38.3 ms | 4.18x |
| `--tac -f ""` | 427.6 ms | 48.7 ms | 8.79x |
| `--ansi -d : --with-nth=3.. --nth=1 --tac --print-query -f fnmain` | 1746.8 ms | 204.8 ms | 8.53x |
| UTF-8 lines: `libbinpy` / UTF-8 query: `cafélib` | 313.8 / 926.9 ms | 51.3 / 89.1 ms | 6.11x / 10.40x |

### Regular-file redirection (`< file | drain`, `mmap`), live walks, and interactive TUI

| Workload | `fzf 0.70.0` | `fzp` | Speedup |
|---|---:|---:|---:|
| Regular file (`mmap`, 1M): `""` / `a` / `srcmainrs` | 436.6 / 624.3 / 107.9 ms | 21.3 / 44.3 / 12.5 ms | 20.48x / 14.11x / 8.61x |
| Live walk (787k files): `""` / `zzzznonexistent` | 1536.1 / 1274.8 ms | 601.9 / 544.9 ms | 2.55x / 2.34x |
| Live walk (787k files): `srcmainrs` / `lib .h !test` | 1247.6 / 1399.3 ms | 622.2 / 516.6 ms | 2.01x / 2.71x |
| Interactive TUI load (1M pipe, `--bind load:accept`): `""` / `srcmainrs` / `a` | 60.6 / 91.5 / 106.5 ms | 29.0 / 35.6 / 36.9 ms | 2.09x / 2.57x / 2.89x |
| Interactive TUI load (1M pipe, `--bind load:accept`): `lib .h !test` | 212.0 ms | 36.3 ms | 5.84x |
| Interactive TUI load (20k × 4 KB lines, `--bind load:accept`): `handlerresult` | 200.3 ms | 35.5 ms | 5.65x |
| Interactive TUI load (200k SGR, `--ansi -d : --with-nth=3..`): `fn` | 248.9 ms | 17.8 ms | 13.99x |
| Interactive TUI load (787k live walk, `--bind load:accept`): `""` / `srcmainrs` | 1277.1 / 1183.2 ms | 582.6 / 739.3 ms | 2.19x / 1.60x |
| Interactive TUI typing (1M, net to settled frame): `a,BS,e,BS,i,BS,o,BS,s` / `srcmain+7×BS+lib` | 34.8 / 74.1 ms | 15.4 / 23.5 ms | 2.26x / 3.16x |
| Interactive TUI typing (1M burst paste `libbinpy`, 0 ms inter-key) | 19.2 ms | 4.6 ms | 4.21x |
| Interactive TUI typing (200k SGR `--ansi -d : --with-nth=3..`): `srcmain+7×BS+lib` | 26.7 ms | 20.2 ms | 1.32x |
| Interactive TUI typing (20k × 4 KB lines): `handler+7×BS+speciaz` | 150.3 ms | 23.4 ms | 6.42x |

Peak RSS (`/usr/bin/time -l`, draining real stdout, `fzf` vs `fzp`): live walk `zzzznonexistent` 162.6 MB vs 3.0 MB;
pipe 1M `srcmainrs` 168.4 MB vs 23.9 MB, `a` 292.4 MB vs 173.6 MB; regular-file `mmap` 1M `""` 170.6 MB vs 1.1 MB.

Reproduce locally with Python 3, `fzf 0.70.0`, and `/usr/bin/time` installed. Results depend on the machine, input tree, and filesystem cache; these tables describe a specific run, not a general speedup guarantee.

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
