# Measuring filter changes

Use the same input, query, flags, build profile and thread budget for both revisions. The comparison measures the whole command. A scan-only microbenchmark can locate work but cannot establish the improvement users see.

## Reproduce a comparison

Run these commands from a checkout with the changes. They build the original revision in a temporary directory and keep its executable separate from the candidate. Replace the example root with a representative local tree. The list can also come from a real pipeline that emits one path per line.

```sh
work=$(mktemp -d)
git archive cff6a4f | tar -xf - -C "$work"
cargo build --release --locked --manifest-path "$work/Cargo.toml"
cargo build --release --locked
FZP_DEFAULT_OPTS='' "$work/target/release/fzp" --walker-root /path/to/tree -f '' > "$work/paths"
python3 -B benches/compare_filters.py "$work/target/release/fzp" target/release/fzp "$work/paths" --runs 15
```

The runner checks exact output and exit status through a pipe, then alternates which binary runs first. Each timed sample starts before launching `cat` and ends when both processes have exited and stdout has drained. The default is 11 runs per binary. Use `--runs` to change the sample count. The temporary build and path list remain in `$work` for repeat runs. Reuse that list when comparing later revisions. Parallel walks can return paths in a different order, changing which records repeat in the million-line fixture.

The first case uses the original list. Other cases cycle or truncate that list to one million records, as in `compare_fzf.py`. Repeated passes prepend `cluster_N/` to each path. The mixed and all-prefixed fixtures add `café/` to every twentieth record and every record respectively. They exercise different amounts of Unicode processing. These are synthetic stress cases. The ANSI fixture wraps paths in SGR color codes, and the field fixture includes a colored path, line number and searchable text.

## Local baseline

These medians compare `cff6a4f` with `e6985bb` on an Apple M4 Max using Rust 1.95.0 and the default thread count. The input list contained 805,936 paths from `/opt/homebrew`. Each build ran 15 times per case. All eleven untimed checks matched byte for byte with identical exit status.

| Workload | Before | After |
|---|---:|---:|
| Original paths, `srcmainrs` | 24.16 ms | 24.13 ms |
| Plain, `a` | 59.67 ms | 60.28 ms |
| Plain, `srcmainrs` | 28.90 ms | 28.80 ms |
| `--tac`, `srcmainrs` | 35.33 ms | 28.59 ms |
| `--ansi`, `srcmainrs` | 43.60 ms | 33.53 ms |
| Basenames, `mainrs` | 36.68 ms | 28.68 ms |
| ANSI, field selection and `--tac`, `fnmain` | 188.42 ms | 157.08 ms |
| 5% prefixed, `libbinpy` | 30.38 ms | 30.26 ms |
| All prefixed, `libbinpy` | 48.73 ms | 39.87 ms |
| All prefixed, `cafélib` | 95.53 ms | 89.64 ms |
| All prefixed, `-e main.rs` | 52.96 ms | 47.95 ms |

On this machine, transformed and reverse-order filters took 17–23% less time. The largest Unicode gain was on the all-prefixed, selective fuzzy query. The plain and 5% prefixed controls changed by about 1% or less. Other machines, trees and input orders will give different results.

### Small inputs and memory

With the combined ANSI and field filter on the first 4,000 and 12,000 records of the field fixture, 101 alternating runs per build gave medians of 4.53 → 4.48 ms and 5.70 → 5.65 ms. The ten-record case took 3.56 → 3.61 ms. These differences are small relative to process startup.

The table shows median peak memory footprint over five separate runs per build, measured with `/usr/bin/time -l` on the filter process. The oversized input contains 64 MiB of `x` followed by a newline and `match` on its own line. Its wall time fell from 49.14 to 22.59 ms over 15 runs, with a small increase in peak memory.

| Piped input | Before | After |
|---|---:|---:|
| Plain, `srcmainrs` | 23.23 MiB | 23.22 MiB |
| ANSI, `srcmainrs` | 110.20 MiB | 22.86 MiB |
| Basenames, `mainrs` | 96.30 MiB | 12.13 MiB |
| ANSI, field selection and `--tac`, `fnmain` | 271.06 MiB | 263.70 MiB |
| Oversized input, `--ansi -f match` | 65.28 MiB | 67.36 MiB |

## Review criteria

- Stop on any mismatch in exit status, selected records, ordering, scores or highlight positions. Include malformed UTF-8 and missing final delimiters.
- Require repeatable improvement in the intended workflow. Investigate regressions in ordinary ASCII, small inputs, single-character and exact Unicode queries, and peak memory before enabling a change.
- Report workload-specific medians. Recheck close results with independent runs on an idle system. Keep wall-clock thresholds out of CI.

## Design decisions

**Transformed filters.** Reuse the pipe reader and workers so scoring overlaps input. A worker evaluates the displayed fields but keeps the original record span. Sparse slabs retain only matching records. Restore slab order before assigning rank indices, including reversed indices for `--tac`. A read failure must not emit a query or partial results for previously buffered modes. Keep the corpus path for header skipping and empty transformed or reversed queries.

Each arriving slab starts one worker until the pool reaches its limit of at most 16. The job queue holds up to `max(4, 2 × worker limit)` slabs. With multiple workers, the first transformed jobs target 128 KiB to distribute short inputs. Subsequent jobs target 1 MiB. The queue limit bounds pending work. A long record can exceed the target and dense matches still require storage until ranking finishes.

**Unicode scoring.** Find the candidate window before computing character bonuses. Its left boundary depends on the original preceding character. Preserve lossy decoding and case folding, and keep byte offsets for traces. Raw ASCII presence checks can incorrectly exclude matches such as `K` for `k` under `-i --literal`.

The pipe and matcher changes are independent and can be reverted separately. Neither adds a command-line option or changes the C ABI. Revisit indexing or sparse dynamic programming if a representative typing trace shows that one of those steps dominates latency. A batch C interface needs a caller with a measured per-record bottleneck.

## Interactive timing

`compare_fzf.py` drives a pseudoterminal and drains it while sending keys. It times the final key write (or the whole paste write) to a completed terminal draw for the final query and expected match count. When a prompt echo shows the same count as the previous query, the harness waits for a fresh draw and fails on timeout. It checks the selected record against the reference filter. The reported p50 and nearest-rank p95 summarize separate runs. This measures observable terminal latency and includes scheduling and rendering. It does not measure total CPU time across the typing sequence.
