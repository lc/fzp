#!/usr/bin/env python3
"""Reproducible benchmark harness comparing `fzp` against `fzf` across:
1. Live large-filesystem traversal + filtering (with & without prefix/negated pruning)
2. Stdin regular-file (mmap) fuzzy matching on a 3x path corpus
2B. Adversarial skewed-width synthetic corpus (NEON 2-bin/3-bin width-skew check)
2C. Stdin --ansi, field-transform (--nth/--with-nth), and --tac workloads
3. Stdin POSIX pipe (non-mmap) fuzzy matching
4. Exact output parity & peak memory footprint (/usr/bin/time)
"""

import os
import platform
import re
import subprocess
import sys
import tempfile
import time


def parse_rusage(stderr_text: str):
    if platform.system() == "Darwin":
        m_real = re.search(
            r"([0-9.]+)\s+real\s+([0-9.]+)\s+user\s+([0-9.]+)\s+sys", stderr_text
        )
        m_rss = re.search(r"(\d+)\s+peak memory footprint", stderr_text)
        if not m_rss:
            m_rss = re.search(r"(\d+)\s+maximum resident set size", stderr_text)
        m_iv = re.search(r"(\d+)\s+involuntary context switches", stderr_text)
        return {
            "real_s": float(m_real.group(1)) if m_real else 0.0,
            "user_s": float(m_real.group(2)) if m_real else 0.0,
            "sys_s": float(m_real.group(3)) if m_real else 0.0,
            "peak_mb": (int(m_rss.group(1)) / (1024 * 1024)) if m_rss else 0.0,
            "ivcsw": int(m_iv.group(1)) if m_iv else 0,
        }

    # GNU `/usr/bin/time -v` format on Linux (RSS is reported in KiB).
    m_user = re.search(r"User time \(seconds\):\s*([0-9.]+)", stderr_text)
    m_sys = re.search(r"System time \(seconds\):\s*([0-9.]+)", stderr_text)
    m_rss = re.search(r"Maximum resident set size \(kbytes\):\s*(\d+)", stderr_text)
    m_iv = re.search(r"Involuntary context switches:\s*(\d+)", stderr_text)
    return {
        "real_s": 0.0,
        "user_s": float(m_user.group(1)) if m_user else 0.0,
        "sys_s": float(m_sys.group(1)) if m_sys else 0.0,
        "peak_mb": (int(m_rss.group(1)) / 1024.0) if m_rss else 0.0,
        "ivcsw": int(m_iv.group(1)) if m_iv else 0,
    }


def check_filter_exit(cmd, rc: int):
    if rc not in (0, 1):
        raise RuntimeError(f"command {cmd!r} exited with unexpected status {rc}")


def bench_devnull(cmd, stdin_path=None, runs=5) -> float:
    times = []
    for _ in range(runs):
        t0 = time.perf_counter()
        if stdin_path:
            with open(stdin_path, "rb") as fin:
                res = subprocess.run(
                    cmd, stdin=fin, stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL
                )
        else:
            res = subprocess.run(
                cmd, stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL
            )
        check_filter_exit(cmd, res.returncode)
        times.append((time.perf_counter() - t0) * 1000.0)
    times.sort()
    return times[len(times) // 2]


def bench_pipe(cmd, stdin_path, runs=3) -> float:
    times = []
    for _ in range(runs):
        t0 = time.perf_counter()
        c = subprocess.Popen(["cat", stdin_path], stdout=subprocess.PIPE)
        p = subprocess.Popen(
            cmd, stdin=c.stdout, stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL
        )
        c.stdout.close()
        rc = p.wait()
        c.wait()
        check_filter_exit(cmd, rc)
        times.append((time.perf_counter() - t0) * 1000.0)
    times.sort()
    return times[len(times) // 2]


def check_parity(fzp, fzf, args, stdin_path=None, exact_order=True):
    if stdin_path:
        with open(stdin_path, "rb") as f1:
            fo = subprocess.run([fzf] + args, stdin=f1, stdout=subprocess.PIPE)
        with open(stdin_path, "rb") as f2:
            ro = subprocess.run([fzp] + args, stdin=f2, stdout=subprocess.PIPE)
    else:
        fo = subprocess.run([fzf] + args, stdout=subprocess.PIPE)
        ro = subprocess.run([fzp] + args, stdout=subprocess.PIPE)

    check_filter_exit([fzf] + args, fo.returncode)
    check_filter_exit([fzp] + args, ro.returncode)

    if exact_order:
        ok = fo.stdout == ro.stdout and fo.returncode == ro.returncode
        return (
            ok,
            f"EXACT ({fo.stdout.count(b'\n')} lines)"
            if ok
            else f"DIFF(rc={fo.returncode}/{ro.returncode})",
        )
    fset = set(fo.stdout.splitlines())
    rset = set(ro.stdout.splitlines())
    ok = fset == rset and fo.returncode == ro.returncode
    return (
        ok,
        f"EXACT_SET ({len(fset)} files)"
        if ok
        else f"SET_DIFF(f={len(fset)},r={len(rset)})",
    )


def main():
    root = sys.argv[1] if len(sys.argv) > 1 else os.getcwd()
    fzp = os.path.abspath(
        os.path.join(os.path.dirname(__file__), "..", "target", "release", "fzp")
    )
    fzf = "fzf"

    if not os.path.exists(fzp):
        print(
            f"ERROR: build release binary first (`cargo build --release`): {fzp}",
            file=sys.stderr,
        )
        sys.exit(2)

    with tempfile.TemporaryDirectory(prefix="fzp_bench_") as tmp:
        p_1m = os.path.join(tmp, "paths_1m.txt")
        p_sgr = os.path.join(tmp, "paths_sgr.txt")
        p_fields = os.path.join(tmp, "paths_fields.txt")

        raw = subprocess.run(
            [fzp, "--walker-root", root, "--filter", ""],
            stdout=subprocess.PIPE,
            check=True,
        ).stdout
        raw_lines = raw.splitlines(True)
        n_real = len(raw_lines)
        mb_real = len(raw) / 1e6
        with open(p_1m, "wb") as f:
            for i in range(3):
                pref = f"cluster_{i}/".encode()
                for line in raw_lines:
                    f.write(pref + line)
        n_1m = n_real * 3
        mb_1m = os.path.getsize(p_1m) / 1e6
        print(
            f"Benchmark root: {root} ({n_real:,} files, {mb_real:.1f} MB | "
            f"3x corpus: {n_1m:,} lines, {mb_1m:.1f} MB)\n"
        )

        all_ok = True

        prefix_dir = os.path.join(root, "fzp")
        if not os.path.isdir(prefix_dir):
            subdirs = [
                d
                for d in sorted(os.listdir(root))
                if os.path.isdir(os.path.join(root, d)) and not d.startswith(".")
            ]
            prefix_dir = os.path.join(root, subdirs[0]) if subdirs else root

        print("=== 1. LIVE FILESYSTEM WALK + FILTER (direct to /dev/null) ===")
        walk_cases = [
            ("walk: empty filter", ["--walker-root", root, "--filter", ""]),
            ("walk: Cargo.toml", ["--walker-root", root, "--filter", "Cargo.toml"]),
            ("walk: srcmainrs", ["--walker-root", root, "--filter", "srcmainrs"]),
            (
                "walk: zzzznonexistent",
                ["--walker-root", root, "--filter", "zzzznonexistent"],
            ),
            (
                "walk: src .rs !test",
                ["--walker-root", root, "--filter", "src .rs !test"],
            ),
            (f"walk: ^{prefix_dir}", ["--walker-root", root, "--filter", f"^{prefix_dir}"]),
        ]
        for label, args in walk_cases:
            fm = bench_devnull([fzf] + args, runs=3)
            rm = bench_devnull([fzp] + args, runs=3)
            ok, msg = check_parity(fzp, fzf, args, exact_order=False)
            all_ok &= ok
            print(f"{label:48s} | fzf={fm:6.1f}ms | fzp={rm:6.1f}ms | {fm/rm:6.2f}x | {msg}")

        print(f"\n=== 2. STDIN REGULAR-FILE MMAP ({n_1m:,} lines, {mb_1m:.1f} MB) ===")
        stdin_cases = [
            ("stdin 1M: empty", ["-f", ""]),
            ("stdin 1M: Cargo.toml", ["-f", "Cargo.toml"]),
            ("stdin 1M: zzzznonexistent", ["-f", "zzzznonexistent"]),
            ("stdin 1M: srcmainrs", ["-f", "srcmainrs"]),
            ("stdin 1M: src", ["-f", "src"]),
            ("stdin 1M: a", ["-f", "a"]),
            ("stdin 1M: a --scheme=path", ["-f", "a", "--scheme=path"]),
            ("stdin 1M: src --scheme=path", ["-f", "src", "--scheme=path"]),
            ("stdin 1M: src .rs !test", ["-f", "src .rs !test"]),
            ("stdin 1M: src .rs$ !test", ["-f", "src .rs$ !test"]),
            ("stdin 1M: srcmainrs --scheme=path", ["-f", "srcmainrs", "--scheme=path"]),
            ("stdin 1M: srcmainrs --no-sort", ["-f", "srcmainrs", "--no-sort"]),
        ]
        for label, args in stdin_cases:
            fm = bench_devnull([fzf] + args, p_1m, runs=5)
            rm = bench_devnull([fzp] + args, p_1m, runs=5)
            ok, msg = check_parity(fzp, fzf, args, p_1m, exact_order=True)
            all_ok &= ok
            print(f"{label:48s} | fzf={fm:6.1f}ms | fzp={rm:6.1f}ms | {fm/rm:6.2f}x | {msg}")

        # Adversarial skewed-width synthetic corpus (2-bin/3-bin NEON width-skew check).
        p_skew = os.path.join(tmp, "adversarial_skew.txt")
        short_line = b"src/m_rs.rs\n"
        long_line = b"src/" + b"x" * 200 + b"/main_" + b"y" * 200 + b"/mod.rs\n"
        with open(p_skew, "wb") as f:
            for i in range(400_000):
                f.write(long_line if (i % 8 == 7) else short_line)
        print(
            f"\n=== 2B. ADVERSARIAL SKEWED-WIDTH SYNTHETIC CORPUS "
            f"(400k lines: 7x{len(short_line) - 1}B + 1x{len(long_line) - 1}B) ==="
        )
        for label, args in [
            ("skew 400k: src (m=3 2-bin 16-lane)", ["-f", "src"]),
            ("skew 400k: srcmrs (m=6 3-bin 8-lane)", ["-f", "srcmrs"]),
            ("skew 400k: srcmrs --scheme=path", ["-f", "srcmrs", "--scheme=path"]),
        ]:
            fm = bench_devnull([fzf] + args, p_skew, runs=5)
            rm = bench_devnull([fzp] + args, p_skew, runs=5)
            ok, msg = check_parity(fzp, fzf, args, p_skew, exact_order=True)
            all_ok &= ok
            print(f"{label:48s} | fzf={fm:6.1f}ms | fzp={rm:6.1f}ms | {fm/rm:6.2f}x | {msg}")

        with open(p_1m, "rb") as src, open(p_sgr, "wb") as f_sgr, open(p_fields, "wb") as f_fld:
            for idx, line in enumerate(src):
                body = line.rstrip(b"\n")
                f_sgr.write(b"\x1b[32m" + body + b"\x1b[0m\n")
                f_fld.write(
                    b"\x1b[35m" + body + b"\x1b[0m:" + str(idx + 1).encode() + b":fn " + body + b"\n"
                )

        print(f"\n=== 2C. STDIN --ANSI, FIELD TRANSFORMS & --TAC ({n_1m:,} lines) ===")
        transform_cases = [
            ("plain: --ansi -f srcmainrs", ["--ansi", "-f", "srcmainrs"], p_1m),
            ("full SGR: --ansi -f srcmainrs", ["--ansi", "-f", "srcmainrs"], p_sgr),
            ("fields: -d / --nth=-1 -f mainrs", ["-d", "/", "--nth=-1", "-f", "mainrs"], p_1m),
            ("tac: --tac -f ''", ["--tac", "-f", ""], p_1m),
            (
                "combined: --ansi -d : --with-nth=3.. --nth=1 --tac",
                [
                    "--ansi",
                    "-d",
                    ":",
                    "--with-nth=3..",
                    "--nth=1",
                    "--tac",
                    "--print-query",
                    "-f",
                    "fnmain",
                ],
                p_fields,
            ),
        ]
        for label, args, corpus_path in transform_cases:
            fm = bench_devnull([fzf] + args, corpus_path, runs=5)
            rm = bench_devnull([fzp] + args, corpus_path, runs=5)
            ok, msg = check_parity(fzp, fzf, args, corpus_path, exact_order=True)
            all_ok &= ok
            print(f"{label:48s} | fzf={fm:6.1f}ms | fzp={rm:6.1f}ms | {fm/rm:6.2f}x | {msg}")

        print(f"\n=== 3. STDIN POSIX PIPE (non-mmap, {n_1m:,} lines) ===")
        for label, args in [
            ("pipe 1M: Cargo.toml", ["-f", "Cargo.toml"]),
            ("pipe 1M: srcmainrs", ["-f", "srcmainrs"]),
            ("pipe 1M: a", ["-f", "a"]),
            ("pipe 1M: src .rs !test", ["-f", "src .rs !test"]),
            ("pipe 1M: zzzznonexistent", ["-f", "zzzznonexistent"]),
        ]:
            fm = bench_pipe([fzf] + args, p_1m, runs=3)
            rm = bench_pipe([fzp] + args, p_1m, runs=3)
            print(f"{label:48s} | fzf={fm:6.1f}ms | fzp={rm:6.1f}ms | {fm/rm:6.2f}x")

        time_flag = "-l" if platform.system() == "Darwin" else "-v"
        print(f"\n=== 4. MEMORY FOOTPRINT & KERNEL METRICS (/usr/bin/time {time_flag}) ===")
        for label, args, spath in [
            ("walk zzzznonexistent", ["--walker-root", root, "--filter", "zzzznonexistent"], None),
            ("stdin 1M srcmainrs", ["-f", "srcmainrs"], p_1m),
            ("stdin 1M a", ["-f", "a"], p_1m),
            ("stdin 1M a --scheme=path", ["-f", "a", "--scheme=path"], p_1m),
            ("stdin 1M empty", ["-f", ""], p_1m),
        ]:
            for tool_name, bin_path in [("fzf", fzf), ("fzp", fzp)]:
                t0 = time.perf_counter()
                if spath:
                    with open(spath, "rb") as fin:
                        p = subprocess.run(
                            ["/usr/bin/time", time_flag, bin_path] + args,
                            stdin=fin,
                            stdout=subprocess.DEVNULL,
                            stderr=subprocess.PIPE,
                        )
                else:
                    p = subprocess.run(
                        ["/usr/bin/time", time_flag, bin_path] + args,
                        stdout=subprocess.DEVNULL,
                        stderr=subprocess.PIPE,
                    )
                elapsed_ms = (time.perf_counter() - t0) * 1000.0
                check_filter_exit([bin_path] + args, p.returncode)
                ru = parse_rusage(p.stderr.decode(errors="replace"))
                real_ms = ru["real_s"] * 1000.0 if ru["real_s"] > 0 else elapsed_ms
                print(
                    f"{label:22s} [{tool_name}] | real={real_ms:5.0f}ms "
                    f"usr={ru['user_s']:4.2f}s sys={ru['sys_s']:4.2f}s | "
                    f"peak={ru['peak_mb']:5.1f} MB | ivcsw={ru['ivcsw']:6d}"
                )

        if not all_ok:
            print("\nPARITY CHECK FAILED!", file=sys.stderr)
            sys.exit(1)
        print("\nALL PARITY CHECKS PASSED (100% EXACT).")


if __name__ == "__main__":
    main()
