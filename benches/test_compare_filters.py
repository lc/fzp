"""Integration checks for the input transport used by the filter benchmarks."""

import os
from pathlib import Path
import sys
import tempfile
import unittest

from compare_fzf import check_parity, run_pipe


@unittest.skipUnless(os.name == "posix", "requires a POSIX pipe and cat")
class FilterBenchmarkTests(unittest.TestCase):
    def test_walk_parity_supplies_terminal_stdin_even_when_run_from_ci(self):
        probe = ["-c", "import os, sys; sys.exit(0 if os.isatty(0) else 2)"]
        ok, message = check_parity(sys.executable, sys.executable, probe, exact_order=False)
        self.assertTrue(ok, message)

    def test_pipe_parity_exercises_streaming_stdin(self):
        # A regular file would exercise mmap and miss regressions in pipe workers.
        probe = [
            "-c",
            "import os, stat, sys\n"
            "if not stat.S_ISFIFO(os.fstat(0).st_mode): sys.exit(2)\n"
            "sys.stdout.buffer.write(sys.stdin.buffer.read())",
        ]
        with tempfile.TemporaryDirectory() as tmp:
            source = Path(tmp) / "records"
            source.write_bytes(b"first\nsecond\n")
            ok, message = check_parity(
                sys.executable, sys.executable, probe, source, use_pipe=True
            )
        self.assertTrue(ok, message)

    def test_pipe_preserves_binary_output_and_no_match_status(self):
        with tempfile.TemporaryDirectory() as tmp:
            source = Path(tmp) / "records"
            source.write_bytes(b"\xff\x00hi\n")
            cmd = [
                sys.executable, "-c",
                "import sys; sys.stdout.buffer.write(sys.stdin.buffer.read()); sys.exit(1)",
            ]
            result = run_pipe(cmd, source, capture=True)
        self.assertEqual(result.returncode, 1)
        self.assertEqual(result.stdout, b"\xff\x00hi\n")
