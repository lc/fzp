# fzp

`fzp` is a command-line fuzzy finder compatible with `fzf`, matching `fzf`'s extended-search syntax, scoring, and tiebreaks.
It includes a parallel directory walker and an interactive `/dev/tty` TUI with live previews, inline height, borders, ANSI colors, field transforms, keybindings, and shell integration.

## Install

Requires Rust 1.88+ (pure Rust, zero external crate dependencies).

```bash
# Build release binary (target/release/fzp)
cargo build --release

# Or install into ~/.cargo/bin
cargo install --path .
```

## Usage

```bash
# Interactive TUI over the current directory (or an explicit root)
fzp
fzp --walker-root /path/to/repo --height=40% --layout=reverse --border

# Live preview + ANSI colors + field slicing
rg --line-number --color=always fn src/ \
  | fzp --ansi -d : --nth=3.. --preview='awk -v n={2} "NR>=n && NR<=n+20" {1}'

# Filter piped stdin or regular files non-interactively
find /path/to/repo -type f | fzp -f "srcmainrs"
fzp -f "srcmainrs" < file_list.txt

# Walk a directory tree and filter in one pass
fzp --walker-root /path/to/repo -f "src .rs !test"

# Shell integration (Ctrl-T files, Ctrl-R history, Alt-C cd)
eval "$(fzp --zsh)"
eval "$(fzp --bash)"
fzp --fish | source
```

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

- **Search**: `-f`/`--filter=QUERY`, `-q`/`--query=STR`, `-e`/`--exact`, `+x`/`--no-extended`, `-i`/`--ignore-case`, `+i`/`--no-ignore-case`, `--smart-case`, `--literal`, `--scheme=default|path|history`, `--tiebreak=length|pathname|begin|end|index`, `+s`/`--no-sort`, `--tac`
- **Fields & ANSI**: `--ansi`, `-d`/`--delimiter=STR`, `--nth=N[,..]`, `--with-nth=N[,..]`
- **Preview & Actions**: `--preview=CMD`, `--preview-window=OPTS`, `--bind=BINDINGS` (`reload`, `execute`, `execute-silent`, `become`, `change`, `start`, `load`, `focus`, preview & selection actions), `--expect=KEYS`, `--print-query`
- **Layout & Headers**: `--height=[~]HEIGHT[%]`, `--min-height=N`, `--border[=STYLE]`, `--reverse`, `--layout=default|reverse`, `--header=STR`, `--header-lines=N`, `--prompt=STR`, `--no-color`
- **Walker & Concurrency**: `--walker=[file][,dir][,follow][,hidden]`, `--walker-root DIR...`, `--walker-skip=DIRS`, `--walker-threads=N`, `--threads=N`
- **I/O & Shell**: `--read0`, `--print0`, `-m`/`--multi`, `-1`/`--select-1`, `-0`/`--exit-0`, `--zsh`, `--bash`, `--fish`, `-h`/`--help`, `--version`
- **Environment**: `FZP_DEFAULT_OPTS` (falls back to `FZF_DEFAULT_OPTS`); `FZP_DEFAULT_COMMAND` (falls back to `FZF_DEFAULT_COMMAND`) in interactive TUI mode when stdin is a TTY and `--walker-root` is not set; shell widgets read `FZP_CMD`, `FZP_CTRL_T_COMMAND`, `FZP_CTRL_T_OPTS`, `FZP_ALT_C_COMMAND`, `FZP_ALT_C_OPTS`, and `FZP_CTRL_R_OPTS`
- **Exit Status**: `0` match/selected, `1` no match, `2` error, `130` aborted

### Current Limitations (vs `fzf`)

The following `fzf` features are not implemented yet:

- `-d`/`--delimiter` supports whitespace, literal strings, and positive `[...]` ASCII character classes (not negated classes `[^...]` or arbitrary regexes such as `[:/]+`)
- `--bind` does not yet support dynamic transform actions (`transform-*`, `bg-transform`, `pos`, or `preview(...)` command override)
- `--multi=MAX` count limits and custom selection markers (`-m`/`--multi` Tab toggling is supported)
- `--color=...` custom palettes, `--info=inline`, `--keep-right`, `--cycle`, and mouse scroll/click
- `--history=FILE` query history persistence
- `--tiebreak=chunk`, `--algo=v1`, `--tmux`, and `--listen` HTTP control server
- Native Windows TUI and directory walker (interactive TUI targets POSIX `/dev/tty`; non-macOS/Linux platforms use a portable `std::fs` walker)

## Performance

Measured against `fzf 0.70.0` on Apple M4 Max (16 cores: 12P+4E, APFS) over a ~341k-file live tree and a ~1M-line (~130 MB) path corpus. All stdin workloads matched `fzf 0.70.0` output byte for byte, and all live walks matched the exact file set.

| Workload | `fzf 0.70.0` | `fzp` | Speedup |
|---|---:|---:|---:|
| Live walk (341k files): `zzzznonexistent` | 638.6 ms | 363.1 ms | 1.76x |
| Live walk (341k files): `src .rs !test` | 773.2 ms | 212.7 ms | 3.64x |
| Live walk (341k files): `^<root>/<subdir>` | 619.9 ms | 6.7 ms | 92.64x |
| Stdin 1M (`mmap`): `""` | 482.0 ms | 2.5 ms | 189.39x |
| Stdin 1M (`mmap`): `a` | 622.5 ms | 14.5 ms | 43.03x |
| Stdin 1M (`mmap`): `srcmainrs` | 335.8 ms | 19.4 ms | 17.28x |
| Stdin 1M (`mmap`): `src .rs !test` | 498.1 ms | 20.8 ms | 23.93x |
| Stdin 1M (POSIX pipe): `srcmainrs` | 344.3 ms | 40.3 ms | 8.55x |

Peak RSS (`/usr/bin/time -l`, `fzf` vs `fzp`): live walk `zzzznonexistent` 85.2 MB vs 2.6 MB;
stdin 1M `""` 204.0 MB vs 1.1 MB, `a` 350.1 MB vs 46.9 MB, `srcmainrs` 238.9 MB vs 31.2 MB.

1M-line `--ansi`, field-transform, and `--tac` workloads (same machine, exact byte-for-byte parity with `fzf 0.70.0`):

| Workload | `fzf 0.70.0` | `fzp` | Speedup |
|---|---:|---:|---:|
| Plain 1M: `--ansi -f srcmainrs` | 213.5 ms | 14.6 ms | 14.64x |
| Full SGR 1M: `--ansi -f srcmainrs` | 368.2 ms | 27.5 ms | 13.41x |
| 1M: `-d / --nth=-1 -f mainrs` | 221.3 ms | 10.2 ms | 21.63x |
| 1M: `--tac -f ""` | 443.9 ms | 11.6 ms | 38.16x |
| 1M: `--ansi -d : --with-nth=3.. --nth=1 --tac --print-query -f fnmain` | 1114.4 ms | 65.0 ms | 17.13x |

Reproduce locally:

```bash
cargo build --release
python3 benches/compare_fzf.py /path/to/large/directory
```

## Development

`rust-toolchain.toml` pins Rust 1.95.0 with rustfmt and Clippy for development and CI. Rustup selects it automatically in this repository. The minimum supported compiler remains Rust 1.88; use an explicit toolchain override to check it.

Format Rust code with `cargo fmt --all`. The repository uses rustfmt's standard 2021 style, configured in `rustfmt.toml`; CI checks formatting on pushes and pull requests.

Run the full unit, integration, and differential `fzf` parity test suite:

```bash
cargo test --release
```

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
