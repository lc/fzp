#!/usr/bin/env python3
"""Reproducible benchmark harness comparing `fzp` against `fzf`.

Methodology:
- Every benchmark drains stdout through a real pipe so output bytes are actually
  materialized (never `stdout=/dev/null`, which hides page-fault and copy costs).
- Piped stdin (`cat corpus | tool | drain`) is the primary non-interactive metric;
  seekable regular-file redirection (`< file`) is reported separately.
- Live filesystem walks run unpruned queries over the full target tree without
  cherry-picking a tiny subdirectory prefix.
- On Unix, interactive TUI ingestion is measured on a real controlling PTY via
  `--bind load:accept` for both piped stdin and live directory walks.
"""

from contextlib import contextmanager
import os
import platform
import re
import subprocess
import sys
import tempfile
import time

READ_CHUNK_BYTES = 262_144
ANSI_CSI_RE = re.compile(rb"\x1b\[[0-9;?]*[A-Za-z]")


def clean_env():
    env = dict(os.environ)
    for var in (
        "FZP_DEFAULT_OPTS",
        "FZF_DEFAULT_OPTS",
        "FZP_DEFAULT_COMMAND",
        "FZF_DEFAULT_COMMAND",
    ):
        env.pop(var, None)
    return env


BENCH_ENV = clean_env()


def parse_rusage(stderr_text: str):
    if platform.system() == "Darwin":
        m_real = re.search(
            r"([0-9.]+)\s+real\s+([0-9.]+)\s+user\s+([0-9.]+)\s+sys", stderr_text
        )
        m_rss = re.search(r"(\d+)\s+peak memory footprint", stderr_text)
        if not m_rss:
            m_rss = re.search(r"(\d+)\s+maximum resident set size", stderr_text)
        return {
            "real_s": float(m_real.group(1)) if m_real else 0.0,
            "user_s": float(m_real.group(2)) if m_real else 0.0,
            "sys_s": float(m_real.group(3)) if m_real else 0.0,
            "peak_mb": (int(m_rss.group(1)) / (1024 * 1024)) if m_rss else 0.0,
        }

    m_user = re.search(r"User time \(seconds\):\s*([0-9.]+)", stderr_text)
    m_sys = re.search(r"System time \(seconds\):\s*([0-9.]+)", stderr_text)
    m_rss = re.search(r"Maximum resident set size \(kbytes\):\s*(\d+)", stderr_text)
    return {
        "real_s": 0.0,
        "user_s": float(m_user.group(1)) if m_user else 0.0,
        "sys_s": float(m_sys.group(1)) if m_sys else 0.0,
        "peak_mb": (int(m_rss.group(1)) / 1024.0) if m_rss else 0.0,
    }


def check_filter_exit(cmd, rc: int):
    if rc not in (0, 1):
        raise RuntimeError(f"command {cmd!r} exited with unexpected status {rc}")


def drain_stream(stream) -> int:
    total = 0
    while True:
        chunk = stream.read(READ_CHUNK_BYTES)
        if not chunk:
            return total
        total += len(chunk)


def run_pipe(cmd, stdin_path, *, capture=False):
    """Exercises the same streaming input path for timing and output verification."""
    with subprocess.Popen(["cat", stdin_path], stdout=subprocess.PIPE) as producer:
        with subprocess.Popen(
            cmd,
            stdin=producer.stdout,
            stdout=subprocess.PIPE,
            stderr=None if capture else subprocess.DEVNULL,
            env=BENCH_ENV,
        ) as proc:
            producer.stdout.close()
            if capture:
                output = proc.stdout.read()
            else:
                drain_stream(proc.stdout)
                output = None
            rc = proc.wait()
        check_filter_exit(cmd, rc)
        if producer.wait() != 0:
            raise RuntimeError(f"failed to pipe {stdin_path!r} into {cmd!r}")
    return subprocess.CompletedProcess(cmd, rc, stdout=output)


def bench_pipe(cmd, stdin_path: str, runs: int = 3) -> float:
    times = []
    for _ in range(runs):
        t0 = time.perf_counter()
        run_pipe(cmd, stdin_path)
        times.append((time.perf_counter() - t0) * 1000.0)
    times.sort()
    return times[len(times) // 2]


@contextmanager
def filter_stdin(path):
    """Use a regular file for mmap tests and terminal stdin for live walks.

    fzf reads candidates from non-terminal stdin even with --walker-root.
    In a noninteractive benchmark that would silently benchmark an empty list.
    """
    if path is not None:
        with open(path, "rb") as source:
            yield source
        return

    master, slave = os.openpty()
    try:
        yield slave
    finally:
        os.close(slave)
        os.close(master)


def bench_redirect(cmd, stdin_path=None, runs: int = 3) -> float:
    times = []
    for _ in range(runs):
        with filter_stdin(stdin_path) as source:
            t0 = time.perf_counter()
            with subprocess.Popen(
                cmd,
                stdin=source,
                stdout=subprocess.PIPE,
                stderr=subprocess.DEVNULL,
                env=BENCH_ENV,
            ) as proc:
                drain_stream(proc.stdout)
                check_filter_exit(cmd, proc.wait())
            times.append((time.perf_counter() - t0) * 1000.0)
    times.sort()
    return times[len(times) // 2]


def check_parity(fzp, fzf, args, stdin_path=None, exact_order=True, *, use_pipe=False):
    if use_pipe:
        fo = run_pipe([fzf] + args, stdin_path, capture=True)
        ro = run_pipe([fzp] + args, stdin_path, capture=True)
    else:
        with filter_stdin(stdin_path) as source:
            fo = subprocess.run([fzf] + args, stdin=source, stdout=subprocess.PIPE, env=BENCH_ENV)
        with filter_stdin(stdin_path) as source:
            ro = subprocess.run([fzp] + args, stdin=source, stdout=subprocess.PIPE, env=BENCH_ENV)

    check_filter_exit([fzf] + args, fo.returncode)
    check_filter_exit([fzp] + args, ro.returncode)

    if exact_order:
        ok = fo.stdout == ro.stdout and fo.returncode == ro.returncode
        lines = fo.stdout.count(b"\n")
        return ok, f"EXACT ({lines} lines)" if ok else f"DIFF(rc={fo.returncode}/{ro.returncode})"
    fset = set(fo.stdout.splitlines())
    rset = set(ro.stdout.splitlines())
    ok = fset == rset and fo.returncode == ro.returncode
    return (
        ok,
        f"EXACT_SET ({len(fset)} files)"
        if ok
        else f"SET_DIFF(f={len(fset)},r={len(rset)})",
    )


def bench_interactive_pty(bin_path: str, args, stdin_path=None, runs: int = 3):
    import fcntl
    import pty
    import select
    import struct
    import termios

    times = []
    last_out = b""
    for _ in range(runs):
        master_fd, slave_fd = pty.openpty()
        fcntl.ioctl(slave_fd, termios.TIOCSWINSZ, struct.pack("HHHH", 24, 120, 0, 0))

        def attach_ctty():
            os.setsid()
            fcntl.ioctl(slave_fd, termios.TIOCSCTTY, 0)

        t0 = time.perf_counter()
        producer = None
        if stdin_path is not None:
            producer = subprocess.Popen(["cat", stdin_path], stdout=subprocess.PIPE)
            stdin_arg = producer.stdout
        else:
            stdin_arg = slave_fd

        proc = subprocess.Popen(
            [bin_path] + args,
            stdin=stdin_arg,
            stdout=subprocess.PIPE,
            stderr=slave_fd,
            preexec_fn=attach_ctty,
            env=BENCH_ENV,
        )
        if producer is not None:
            producer.stdout.close()
        os.close(slave_fd)

        tty_raw = b""
        dsr_count = 0
        try:
            while True:
                ready, _, _ = select.select([master_fd], [], [], 0.02)
                if ready:
                    try:
                        chunk = os.read(master_fd, 65_536)
                        if not chunk:
                            break
                        tty_raw += chunk
                        new_dsr = tty_raw.count(b"\x1b[6n")
                        while dsr_count < new_dsr:
                            os.write(master_fd, b"\x1b[1;1R")
                            dsr_count += 1
                    except OSError:
                        break
                if proc.poll() is not None:
                    break
            out = proc.stdout.read()
            rc = proc.wait()
            if producer is not None:
                producer.wait()
        finally:
            os.close(master_fd)

        check_filter_exit([bin_path] + args, rc)
        times.append((time.perf_counter() - t0) * 1000.0)
        last_out = out.strip()

    times.sort()
    return times[len(times) // 2], last_out


TYPING_RUNS = 21
# Both tools finish a draw by showing the cursor. Split before stripping CSI
# codes since a PTY read can cut through any escape, prompt, or numeric field.
DRAW_END = b"\x1b[?25h"
PROMPT = re.compile(rb"(?:^|\r)> ([^ \r]*)(?=[ \r])")
# fzp paints the prompt and padded info row together. fzf repaints the
# info row independently after a carriage return, with two leading spaces.
INFO = re.compile(rb"(?:^> [^ \r]* +|\r  )([\d,]+)/([\d,]+) (?!\[walking\.\.\.\])")


def typing_latency_ms(fd, key_seq, delay_s, final_query, final_count, total, deadline):
    """Measure the final input write through receipt of its complete result draw.

    The scripted ASCII edits reach final_query only on the last write. If an
    unchanged count is shown just once alongside the prompt, the PTY cannot
    distinguish an echo from a completed search. Fail instead of timing it.
    """
    import select

    keys = key_seq if delay_s else [b"".join(key_seq)]
    next_key = 0
    due = None
    sent = None
    echoed = False
    last_count = None
    pending = b""
    while True:
        now = time.perf_counter()
        if now >= deadline:
            raise TimeoutError(f"PTY timed out for {final_query!r}, last count {last_count}")
        if due is not None and now >= due:
            key = keys[next_key]
            written_at = time.perf_counter()
            if os.write(fd, key) != len(key):
                raise RuntimeError("short PTY write")
            next_key += 1
            if next_key == len(keys):
                sent = written_at
                due = None
            else:
                due = written_at + delay_s
            continue

        # Drain output between keystrokes so earlier draws cannot fill the PTY.
        wake = deadline if due is None else min(deadline, due)
        if not select.select([fd], [], [], wake - now)[0]:
            continue
        chunk = os.read(fd, 65_536)
        received = time.perf_counter()
        if not chunk:
            raise RuntimeError(f"PTY closed before final result for {final_query!r}")
        frames = (pending + chunk).split(DRAW_END)
        pending = frames.pop()
        for frame in frames:
            plain = ANSI_CSI_RE.sub(b"", frame)
            prompt = PROMPT.search(plain)
            was_echoed = echoed
            if sent is not None and prompt:
                echoed = prompt[1] == final_query
            counts = list(INFO.finditer(plain))
            if not counts:
                continue
            info = counts[-1]
            count, size = (int(n.replace(b",", b"")) for n in info.groups())
            if size != total:
                continue
            # A prompt echo may still show the previous results. If the count
            # didn't change, require another draw after the final prompt.
            fresh = was_echoed or (
                prompt is not None and info.start(1) >= prompt.end() and count != last_count
            )
            last_count = count
            if next_key == 0 and count == total:
                due = received
            elif echoed and fresh and count == final_count:
                return (received - sent) * 1000.0


def accept_selection(fd, proc, deadline):
    """Drain the final terminal writes and the selection pipe before waiting."""
    import errno
    import select

    os.write(fd, b"\r")
    output = bytearray()
    streams = [fd, proc.stdout.fileno()]
    while streams:
        remaining = deadline - time.perf_counter()
        if remaining <= 0:
            raise TimeoutError(f"PTY timed out accepting {proc.args!r}")
        for stream in select.select(streams, [], [], remaining)[0]:
            try:
                data = os.read(stream, 65_536)
            except OSError as exc:
                if stream != fd or exc.errno != errno.EIO:
                    raise
                data = b""  # Linux reports EIO when the PTY slave closes.
            if not data:
                streams.remove(stream)
            elif stream != fd:
                output.extend(data)
    check_filter_exit(proc.args, proc.wait(timeout=deadline - time.perf_counter()))
    return bytes(output).removesuffix(b"\n")


def bench_interactive_typing_pty(
    bin_path, extra_args, stdin_path, total_lines, key_seq, delay_s,
    final_query, final_count, runs=TYPING_RUNS,
):
    """Return median and nearest-rank p95 in ms, plus the selected record."""
    from contextlib import ExitStack
    import fcntl
    import math
    import pty
    import statistics
    import struct
    import termios

    times = []
    selected = None
    cmd = [bin_path] + extra_args
    for _ in range(runs):
        with ExitStack() as children:
            # Kill before Popen.__exit__ waits if either child gets stuck.
            producer = children.enter_context(
                subprocess.Popen(["cat", stdin_path], stdout=subprocess.PIPE)
            )
            children.callback(producer.kill)
            master_fd, slave_fd = pty.openpty()
            try:
                with os.fdopen(slave_fd, "wb") as slave:
                    fcntl.ioctl(slave_fd, termios.TIOCSWINSZ, struct.pack("HHHH", 24, 120, 0, 0))

                    def attach_ctty():
                        os.setsid()
                        fcntl.ioctl(slave_fd, termios.TIOCSCTTY, 0)

                    proc = children.enter_context(
                        subprocess.Popen(
                            cmd,
                            stdin=producer.stdout,
                            stdout=subprocess.PIPE,
                            stderr=slave,
                            preexec_fn=attach_ctty,
                            env=BENCH_ENV,
                        )
                    )
                    children.callback(proc.kill)
                    producer.stdout.close()

                deadline = time.perf_counter() + 15.0
                latency = typing_latency_ms(
                    master_fd, key_seq, delay_s, final_query.encode(), final_count,
                    total_lines, deadline,
                )
                times.append(latency)
                record = accept_selection(master_fd, proc, deadline)
                if producer.wait(timeout=deadline - time.perf_counter()):
                    raise RuntimeError(f"failed to pipe {stdin_path}")
                if (proc.returncode == 0) != (final_count > 0):
                    raise RuntimeError(f"unexpected match status for {cmd!r} and {final_query!r}")
                if selected is not None and selected != record:
                    raise RuntimeError(f"inconsistent selection for {cmd!r} and {final_query!r}")
                selected = record
            finally:
                os.close(master_fd)

    times.sort()
    return statistics.median(times), times[math.ceil(0.95 * runs) - 1], selected


def measure_rusage(bin_path: str, args, time_flag: str, stdin_path=None, use_pipe: bool = False):
    t0 = time.perf_counter()
    if use_pipe and stdin_path is not None:
        producer = subprocess.Popen(["cat", stdin_path], stdout=subprocess.PIPE)
        proc = subprocess.Popen(
            ["/usr/bin/time", time_flag, bin_path] + args,
            stdin=producer.stdout,
            stdout=subprocess.PIPE,
            stderr=subprocess.PIPE,
            env=BENCH_ENV,
        )
        producer.stdout.close()
        drain_stream(proc.stdout)
        stderr = proc.stderr.read()
        rc = proc.wait()
        producer.wait()
    else:
        with filter_stdin(stdin_path) as source:
            proc = subprocess.Popen(
                ["/usr/bin/time", time_flag, bin_path] + args,
                stdin=source,
                stdout=subprocess.PIPE,
                stderr=subprocess.PIPE,
                env=BENCH_ENV,
            )
            drain_stream(proc.stdout)
            stderr = proc.stderr.read()
            rc = proc.wait()

    elapsed_ms = (time.perf_counter() - t0) * 1000.0
    check_filter_exit([bin_path] + args, rc)
    ru = parse_rusage(stderr.decode(errors="replace"))
    real_ms = ru["real_s"] * 1000.0 if ru["real_s"] > 0 else elapsed_ms
    return real_ms, ru


def build_corpora(tmp: str, raw_lines):
    target_lines = 1_000_000
    p_1m = os.path.join(tmp, "paths_1m.txt")
    p_sgr = os.path.join(tmp, "paths_sgr.txt")
    p_fields = os.path.join(tmp, "paths_fields.txt")
    p_utf8 = os.path.join(tmp, "paths_utf8.txt")
    p_sgr_200k = os.path.join(tmp, "paths_sgr_200k.txt")
    p_long4k = os.path.join(tmp, "lines_20k_4kb.txt")

    with open(p_1m, "wb") as f_plain, open(p_sgr, "wb") as f_sgr, open(
        p_fields, "wb"
    ) as f_fld, open(p_utf8, "wb") as f_utf8, open(p_sgr_200k, "wb") as f_sgr200:
        written = 0
        rep = 0
        while written < target_lines:
            pref = f"cluster_{rep}/".encode() if rep > 0 else b""
            for line in raw_lines:
                full = pref + line
                body = full.rstrip(b"\n")
                f_plain.write(full)
                f_sgr.write(b"\x1b[32m" + body + b"\x1b[0m\n")
                fld_line = (
                    b"\x1b[35m"
                    + body
                    + b"\x1b[0m:"
                    + str(written + 1).encode()
                    + b":fn "
                    + body
                    + b"\n"
                )
                f_fld.write(fld_line)
                if written < 200_000:
                    f_sgr200.write(fld_line)
                f_utf8.write(b"caf\xc3\xa9/" + body + b"\n")
                written += 1
                if written >= target_lines:
                    break
            rep += 1

    chunk_a = b'{"id":12345,"path":"/usr/local/lib/python3.12/site-packages/' + b"a" * 1800
    chunk_b = b'","msg":"src_main_handler_result_' + b"b" * 1800 + b'","ok":true}\n'
    with open(p_long4k, "wb") as f_long:
        for i in range(20_000):
            tag = b"specia_z_" if i % 40 == 0 else (b"specia_y_" if i % 2 == 0 else b"other_")
            f_long.write(chunk_a + tag + f"_{i:05d}_".encode() + chunk_b)

    return p_1m, p_sgr, p_fields, p_utf8, p_sgr_200k, p_long4k, written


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
        with filter_stdin(None) as source:
            raw = subprocess.run(
                [fzp, "--walker-root", root, "--filter", ""],
                stdin=source,
                stdout=subprocess.PIPE,
                check=True,
                env=BENCH_ENV,
            ).stdout
        raw_lines = raw.splitlines(True)
        if not raw_lines:
            print(f"ERROR: no files found under {root}", file=sys.stderr)
            sys.exit(2)

        p_1m, p_sgr, p_fields, p_utf8, p_sgr_200k, p_long4k, n_1m = build_corpora(tmp, raw_lines)
        mb_1m = os.path.getsize(p_1m) / 1e6
        print(
            f"Walk root: {root} ({len(raw_lines):,} files, {len(raw) / 1e6:.1f} MB) | "
            f"Stdin corpus: {n_1m:,} lines, {mb_1m:.1f} MB\n"
        )

        all_ok = True

        print("=== 1. STDIN POSIX PIPE (cat corpus | tool | drain) ===")
        pipe_cases = [
            ("pipe 1M: '' (empty)", ["-f", ""], p_1m),
            ("pipe 1M: a (dense)", ["-f", "a"], p_1m),
            ("pipe 1M: srcmainrs", ["-f", "srcmainrs"], p_1m),
            ("pipe 1M: lib .h !test", ["-f", "lib .h !test"], p_1m),
            ("pipe 1M: zzzznonexistent (rare byte)", ["-f", "zzzznonexistent"], p_1m),
            ("pipe 1M: eioauyrtns (common letters)", ["-f", "eioauyrtns"], p_1m),
            ("pipe 1M: --tiebreak=end,begin,length", ["--tiebreak=end,begin,length", "-f", "libbin"], p_1m),
            ("pipe 1M: --ansi full SGR srcmainrs", ["--ansi", "-f", "srcmainrs"], p_sgr),
            ("pipe 1M: -d / --nth=-1 mainrs", ["-d", "/", "--nth=-1", "-f", "mainrs"], p_1m),
            ("pipe 1M: --tac ''", ["--tac", "-f", ""], p_1m),
            (
                "pipe 1M: --ansi -d : --with-nth=3.. --nth=1 --tac",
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
            ("pipe 1M UTF-8 lines: libbinpy", ["-f", "libbinpy"], p_utf8),
            ("pipe 1M UTF-8 query: cafélib", ["-f", "cafélib"], p_utf8),
        ]
        for label, args, corpus_path in pipe_cases:
            fm = bench_pipe([fzf] + args, corpus_path, runs=3)
            rm = bench_pipe([fzp] + args, corpus_path, runs=3)
            ok, msg = check_parity(fzp, fzf, args, corpus_path, use_pipe=True)
            all_ok &= ok
            print(f"{label:50s} | fzf={fm:6.1f}ms | fzp={rm:6.1f}ms | {fm/rm:5.2f}x | {msg}")

        print("\n=== 2. STDIN REGULAR-FILE REDIRECTION (< file | drain, mmap) ===")
        for label, args, corpus_path in [
            ("mmap 1M: '' (empty)", ["-f", ""], p_1m),
            ("mmap 1M: a (dense)", ["-f", "a"], p_1m),
            ("mmap 1M: srcmainrs", ["-f", "srcmainrs"], p_1m),
            ("mmap 1M: lib .h !test", ["-f", "lib .h !test"], p_1m),
            ("mmap 1M: eioauyrtns (common letters)", ["-f", "eioauyrtns"], p_1m),
        ]:
            fm = bench_redirect([fzf] + args, corpus_path, runs=3)
            rm = bench_redirect([fzp] + args, corpus_path, runs=3)
            ok, msg = check_parity(fzp, fzf, args, corpus_path, exact_order=True)
            all_ok &= ok
            print(f"{label:50s} | fzf={fm:6.1f}ms | fzp={rm:6.1f}ms | {fm/rm:5.2f}x | {msg}")

        print(f"\n=== 3. LIVE FILESYSTEM WALK ({len(raw_lines):,} files, full-tree queries) ===")
        for label, args in [
            ("walk: '' (empty)", ["--walker-root", root, "--filter", ""]),
            ("walk: zzzznonexistent", ["--walker-root", root, "--filter", "zzzznonexistent"]),
            ("walk: eioauyrtns", ["--walker-root", root, "--filter", "eioauyrtns"]),
            ("walk: srcmainrs", ["--walker-root", root, "--filter", "srcmainrs"]),
            ("walk: lib .h !test", ["--walker-root", root, "--filter", "lib .h !test"]),
        ]:
            fm = bench_redirect([fzf] + args, runs=3)
            rm = bench_redirect([fzp] + args, runs=3)
            ok, msg = check_parity(fzp, fzf, args, exact_order=False)
            all_ok &= ok
            print(f"{label:50s} | fzf={fm:6.1f}ms | fzp={rm:6.1f}ms | {fm/rm:5.2f}x | {msg}")

        if os.name == "posix":
            print("\n=== 4. INTERACTIVE TUI LOAD (real PTY, --bind load:accept) ===")
            for label, args, spath in [
                ("tui pipe 1M: q=''", ["-q", "", "--bind", "load:accept"], p_1m),
                ("tui pipe 1M: q='srcmainrs'", ["-q", "srcmainrs", "--bind", "load:accept"], p_1m),
                ("tui pipe 1M: q='a'", ["-q", "a", "--bind", "load:accept"], p_1m),
                ("tui pipe 1M: q='lib .h !test'", ["-q", "lib .h !test", "--bind", "load:accept"], p_1m),
                ("tui pipe 20k x 4KB: q='handlerresult'", ["-q", "handlerresult", "--bind", "load:accept"], p_long4k),
                (
                    "tui pipe 200k SGR --ansi --with-nth=3.. q='fn'",
                    ["--ansi", "-d", ":", "--with-nth=3..", "-q", "fn", "--bind", "load:accept"],
                    p_sgr_200k,
                ),
                ("tui walk: q=''", ["--walker-root", root, "-q", "", "--bind", "load:accept"], None),
                ("tui walk: q='srcmainrs'", ["--walker-root", root, "-q", "srcmainrs", "--bind", "load:accept"], None),
            ]:
                fm, fo = bench_interactive_pty(fzf, args, stdin_path=spath, runs=3)
                rm, ro = bench_interactive_pty(fzp, args, stdin_path=spath, runs=3)
                if spath is not None:
                    ok = fo == ro
                    all_ok &= ok
                    pmsg = "SAME_TOP" if ok else "TOP_DIFF"
                else:
                    pmsg = "WALK_OK"
                print(f"{label:50s} | fzf={fm:6.1f}ms | fzp={rm:6.1f}ms | {fm/rm:5.2f}x | {pmsg}")

            print(f"\n=== 4b. INTERACTIVE TUI TYPING (last write to result draw, {TYPING_RUNS} runs) ===")
            seq_alt = [b"a", b"\x7f", b"e", b"\x7f", b"i", b"\x7f", b"o", b"\x7f", b"s"]
            seq_bs = [b"s", b"r", b"c", b"m", b"a", b"i", b"n"] + [b"\x7f"] * 7 + [b"l", b"i", b"b"]
            seq_burst = [bytes([b]) for b in b"libbinpy"]
            seq_long = [bytes([b]) for b in b"handler"] + [b"\x7f"] * 7 + [bytes([b]) for b in b"speciaz"]
            for label, extra, spath, total, seq, delay, final_q in [
                ("1M alternating a,BS,e,BS,i,BS,o,BS,s (5ms)", [], p_1m, n_1m, seq_alt, 0.005, "s"),
                ("1M 'srcmain'+7xBS+'lib' (5ms)", [], p_1m, n_1m, seq_bs, 0.005, "lib"),
                ("1M burst paste 'libbinpy' (0ms)", [], p_1m, n_1m, seq_burst, 0.0, "libbinpy"),
                (
                    "200k SGR --ansi -d : --with-nth=3.. (5ms)",
                    ["--ansi", "-d", ":", "--with-nth=3.."],
                    p_sgr_200k,
                    200_000,
                    seq_bs,
                    0.005,
                    "lib",
                ),
                ("20k x 4KB 'handler'+7xBS+'speciaz' (5ms)", [], p_long4k, 20_000, seq_long, 0.005, "speciaz"),
            ]:
                with open(spath, "rb") as fin:
                    ref = subprocess.run(
                        [fzf] + extra + ["-f", final_q],
                        stdin=fin,
                        stdout=subprocess.PIPE,
                        env=BENCH_ENV,
                    )
                check_filter_exit(ref.args, ref.returncode)
                ref_lines = ref.stdout.splitlines()
                ref_top = ref_lines[0] if ref_lines else b""
                case = extra, spath, total, seq, delay, final_q, len(ref_lines)
                fm, fp95, fo = bench_interactive_typing_pty(fzf, *case)
                rm, rp95, ro = bench_interactive_typing_pty(fzp, *case)
                ok = ro == fo == ref_top
                all_ok &= ok
                pmsg = "SAME_TOP" if ok else "TOP_DIFF"
                print(
                    f"{label:50s} | fzf p50={fm:6.2f}ms p95={fp95:6.2f}ms "
                    f"| fzp p50={rm:6.2f}ms p95={rp95:6.2f}ms | {pmsg}"
                )

        time_flag = "-l" if platform.system() == "Darwin" else "-v"
        print(f"\n=== 5. PEAK MEMORY & CPU (/usr/bin/time {time_flag}, draining real stdout) ===")
        for label, args, spath, use_pipe in [
            ("walk zzzznonexistent", ["--walker-root", root, "--filter", "zzzznonexistent"], None, False),
            ("pipe 1M srcmainrs", ["-f", "srcmainrs"], p_1m, True),
            ("pipe 1M a", ["-f", "a"], p_1m, True),
            ("mmap 1M ''", ["-f", ""], p_1m, False),
        ]:
            for tool_name, bin_path in [("fzf", fzf), ("fzp", fzp)]:
                real_ms, ru = measure_rusage(
                    bin_path, args, time_flag, stdin_path=spath, use_pipe=use_pipe
                )
                print(
                    f"{label:22s} [{tool_name}] | real={real_ms:5.0f}ms "
                    f"usr={ru['user_s']:4.2f}s sys={ru['sys_s']:4.2f}s | peak={ru['peak_mb']:5.1f} MiB"
                )

        if not all_ok:
            print("\nPARITY CHECK FAILED", file=sys.stderr)
            sys.exit(1)
        print("\nALL PARITY CHECKS PASSED.")


if __name__ == "__main__":
    main()
