# fzp

`fzp` is a pure-Rust, `fzf`-compatible command-line fuzzy finder with zero external crate dependencies.
It implements `fzf`'s extended-search syntax, Smith-Waterman V2 scoring and tiebreaks, a parallel directory walker, and an interactive `/dev/tty` TUI.

## Install

Requires Rust 1.75+ (zero external crate dependencies).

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
fzp --walker-root /path/to/repo

# Filter piped stdin non-interactively
find /path/to/repo -type f | fzp -f "srcmainrs"

# Filter a regular file via read-only mmap
fzp -f "srcmainrs" < file_list.txt

# Walk a directory tree and filter in one pass
fzp --walker-root /path/to/repo -f "src .rs !test"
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

### Supported Flags

- **Search**: `-f`/`--filter=QUERY`, `-q`/`--query=STR`, `-e`/`--exact`, `+x`/`--no-extended`, `-i`/`--ignore-case`, `+i`/`--no-ignore-case`, `--smart-case`, `--literal`, `--scheme=default|path|history`, `--tiebreak=length|pathname|begin|end|index`, `+s`/`--no-sort`
- **Walker & Concurrency**: `--walker=[file][,dir][,follow][,hidden]`, `--walker-root=DIR...`, `--walker-skip=DIRS`, `--walker-threads=N`, `--threads=N`
- **I/O & Interface**: `--read0`, `--print0`, `-m`/`--multi`, `-1`/`--select-1`, `-0`/`--exit-0`, `--reverse`, `--layout=default|reverse`, `--prompt=STR`, `--no-color`, `-h`/`--help`, `--version`

### Current Limitations (vs `fzf`)

The following `fzf` features are not implemented yet:

- `--preview` and preview windows
- `--multi=MAX` count limits and custom selection markers (basic `-m`/`--multi` Tab toggling is implemented)
- `--nth`, `--with-nth`, and field `--delimiter`
- `--ansi` escape-sequence parsing
- `--bind` custom keybindings and actions
- `--tac` reversed input order
- Custom layouts, `--height`, borders, and color themes (only full-screen `default`/`reverse` layouts and `--no-color` are supported)
- Native Windows TUI and directory walker (`RawTtyBackend` targets POSIX `/dev/tty`; non-macOS/Linux platforms use the portable `std::fs` walker)

## Performance

Measured against `fzf 0.70.0` on Apple M4 Max (16 cores: 12P+4E, APFS) over a 341,071-file live tree and a 1,023,213-line (130.4 MB) path corpus. All stdin workloads matched `fzf 0.70.0` output byte for byte, and all live walks matched the exact file set.

| Workload | `fzf 0.70.0` | `fzp` | Speedup | Peak RSS (`fzf` -> `fzp`) |
|---|---:|---:|---:|---:|
| Live walk (341k files): `zzzznonexistent` | 638.6 ms | 363.1 ms | 1.76x | 85.2 MB -> 2.6 MB |
| Live walk (341k files): `src .rs !test` | 773.2 ms | 212.7 ms | 3.64x | — |
| Live walk (341k files): `^<root>/fzp` | 619.9 ms | 6.7 ms | 92.64x | — |
| Stdin 1M (`mmap`): `""` | 482.0 ms | 2.5 ms | 189.39x | 204.0 MB -> 1.1 MB |
| Stdin 1M (`mmap`): `a` | 622.5 ms | 14.5 ms | 43.03x | 350.1 MB -> 46.9 MB |
| Stdin 1M (`mmap`): `srcmainrs` | 335.8 ms | 19.4 ms | 17.28x | 238.9 MB -> 31.2 MB |
| Stdin 1M (`mmap`): `src .rs !test` | 498.1 ms | 20.8 ms | 23.93x | — |
| Stdin 1M (POSIX pipe): `srcmainrs` | 344.3 ms | 40.3 ms | 8.55x | — |

Peak RSS is measured via `/usr/bin/time -l` (marked `—` where not separately recorded). Reproduce locally:

```bash
cargo build --release
python3 benches/compare_fzf.py /path/to/large/directory
```

## Development

Run the full unit, integration, and differential `fzf` parity test suite:

```bash
cargo test --release
```

Source layout:

```text
src/
├── cli/               Argument parsing and execution-mode dispatch
├── domain/ & ports/   Core types, query AST, and trait interfaces
├── pipeline/          Non-interactive filter and interactive TUI loops
├── walker/            Parallel directory traversal (macOS, Linux, portable)
├── ingest/            Read-only mmap, slab arena, and buffered output sink
├── matcher/ & ranker/ Query compiler, prefix pruner, SIMD scorer, and rankers
└── tui/               Raw /dev/tty backend and headless test mock
```
