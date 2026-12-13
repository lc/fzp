#!/usr/bin/env python3
"""Compare two fzp builds on identical piped input, including output costs."""

import argparse
from pathlib import Path
from statistics import median
from tempfile import TemporaryDirectory

from compare_fzf import bench_pipe, build_corpora, check_parity


def cases(tmp, paths):
    # Keep an unmodified workload alongside the deliberate stress cases.
    with paths.open("rb") as source:
        lines = list(source)
    if not lines:
        raise ValueError("the input list is empty")
    if not lines[-1].endswith(b"\n"):
        lines[-1] += b"\n"
    plain, sgr, fields, utf8, _, _, _ = build_corpora(tmp, lines)
    mixed = tmp / "mixed.txt"
    with open(plain, "rb") as source, mixed.open("wb") as out:
        for i, line in enumerate(source):
            if i % 20 == 0:
                out.write("café/".encode())
            out.write(line)

    yield "Original paths", paths, ["-f", "srcmainrs"]
    yield "Plain, dense", plain, ["-f", "a"]
    yield "Plain, selective", plain, ["-f", "srcmainrs"]
    yield "Reverse ties", plain, ["--tac", "-f", "srcmainrs"]
    yield "ANSI", sgr, ["--ansi", "-f", "srcmainrs"]
    yield "Basenames", plain, ["-d", "/", "--nth=-1", "-f", "mainrs"]
    yield "ANSI and fields", fields, [
        "--ansi", "-d", ":", "--with-nth=3..", "--nth=1", "--tac",
        "--print-query", "-f", "fnmain",
    ]
    yield "5% prefixed", mixed, ["-f", "libbinpy"]
    yield "All prefixed", utf8, ["-f", "libbinpy"]
    yield "Unicode query", utf8, ["-f", "cafélib"]
    yield "Unicode exact", utf8, ["-e", "-f", "main.rs"]


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("before")
    parser.add_argument("after")
    parser.add_argument("paths", type=Path, help="newline-delimited path list")
    parser.add_argument("--runs", type=int, default=11, help="timed runs per build")
    args = parser.parse_args()
    if args.runs < 1:
        parser.error("--runs must be positive")

    binaries = [args.before, args.after]
    print(f"Median wall time over {args.runs} runs per build, including cat and drain")
    print(f"{'Workload':20} {'Before':>10} {'After':>10} {'Speedup':>9}  Parity")
    with TemporaryDirectory(prefix="fzp_filters_") as tmp:
        for label, path, flags in cases(Path(tmp), args.paths):
            # The untimed comparison also warms both binaries and the file cache.
            ok, message = check_parity(args.after, args.before, flags, path, use_pipe=True)
            if not ok:
                raise SystemExit(f"{label} {flags} {message}")
            samples = [[], []]
            for i in range(args.runs):
                for idx in (i % 2, 1 - i % 2):
                    elapsed = bench_pipe([binaries[idx], *flags], path, runs=1)
                    samples[idx].append(elapsed)
            before, after = map(median, samples)
            print(
                f"{label:20} {before:8.2f}ms {after:8.2f}ms {before / after:8.2f}x  {message}",
                flush=True,
            )


if __name__ == "__main__":
    main()
