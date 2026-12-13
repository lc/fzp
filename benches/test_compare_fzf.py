"""Deterministic PTY traces for the interactive typing benchmark."""

import unittest
from unittest.mock import patch

import compare_fzf as bench


class ScriptedPty:
    """Replay reads at known times and record the actual writes."""

    def __init__(self, *reads):
        self.reads = list(reads)
        self.writes = []
        self.now = 0.0

    def perf_counter(self):
        return self.now

    def select(self, readers, _writers, _errors, timeout):
        if self.reads and self.reads[0][0] <= self.now + timeout:
            return readers, [], []
        # Model late scheduling. Subtracting the requested delay would include
        # this overshoot in the time reported for the last keystroke.
        self.now += timeout + 0.002
        return [], [], []

    def read(self, _fd, _size):
        self.now, chunk = self.reads.pop(0)
        return chunk

    def write(self, _fd, data):
        self.writes.append((self.now, data))
        return len(data)

    def latency(self, delay, count):
        with patch.object(bench, "time", self), patch.object(bench, "os", self), \
                patch("select.select", self.select):
            return bench.typing_latency_ms(1, [b"l", b"i"], delay, b"li", count, 1000, 1.0)


class TypingLatencyTest(unittest.TestCase):
    def test_measures_from_final_write_and_ignores_stale_echo(self):
        tty = ScriptedPty(
            (0.001, b">       1000/1000  \x1b[?25h"),
            (0.003, b"> l     50/1000   \x1b[?25h"),
            (0.009, b"> li    50/1000   \x1b[?25h"),  # echo with old results
            (0.011, b"> li    50/1000   \x1b[?25h"),
        )
        self.assertAlmostEqual(tty.latency(0.005, 50), 3.0)
        self.assertEqual(tty.writes, [(0.001, b"l"), (0.008, b"i")])

    def test_paste_requires_final_prompt_and_complete_draw(self):
        tty = ScriptedPty(
            (0.001, b"\r  1,000/1,000  \x1b[?25h"),
            (0.002, b"\r> l\r  3/1,000  \x1b[?25h"),  # queued prefix
            (0.003, b"\r  4/1,000  \r> li\r\x1b[?25h\r  14/1,000  \x1b[?25h"),
            (0.004, b"\r  \x1b[1"),
            (0.005, b"m4/1,000  \x1b[?2"),
            (0.006, b"5h"),
        )
        self.assertAlmostEqual(tty.latency(0.0, 4), 5.0)
        self.assertEqual(tty.writes, [(0.001, b"li")])

    def test_same_count_without_result_draw_fails_closed(self):
        tty = ScriptedPty(
            (0.001, b">       1000/1000  \x1b[?25h"),
            (0.002, b"> li    1000/1000  \x1b[?25h"),
        )
        with self.assertRaises(TimeoutError):
            tty.latency(0.0, 1000)


if __name__ == "__main__":
    unittest.main()
