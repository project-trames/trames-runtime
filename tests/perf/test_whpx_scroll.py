# SPDX-License-Identifier: GPL-3.0-or-later
"""Regression tests for matching page callbacks to cumulative WHPX samples."""
from pathlib import Path
import runpy
import unittest

summarize = runpy.run_path(str(Path(__file__).with_name("whpx-scroll.py")))["summarize"]


class ScrollTest(unittest.TestCase):
    def setUp(self):
        self.samples = [
            {"pid": 1, "elapsed_ns": i * 1_000_000_000,
             "calls": {"run": {"count": i * 5, "ns": i * 2_000_000_000}}}
            for i in range(10)
        ]
        self.last_write_ns = 19_000_000_000
        self.report = {
            "valid": True,
            "origin": 10_000,
            "passes": [{"start": start, "frames": [100, 900, 3200, 3400]}
                       for start in (250, 4250)],
        }

    def result(self):
        return summarize(self.report, self.samples, self.last_write_ns)

    def test_whole_intervals_and_longest_gap_have_different_boundaries(self):
        first, second = self.result()["passes"]
        self.assertEqual(first["samples"], [1, 3])
        self.assertEqual(second["samples"], [5, 7])
        self.assertEqual(first["covered_ns"], 2_000_000_000)
        self.assertEqual(first["calls"]["run"], {"count": 10, "ns": 4_000_000_000})
        self.assertNotIn("import_wait", first["calls"])
        self.assertEqual(first["longest_gap_ns"], [1_150_000_000, 3_450_000_000])
        self.assertEqual(first["enclosing_samples"]["samples"], [1, 4])
        self.assertEqual(first["enclosing_samples"]["calls"]["run"]["count"], 15)

    def test_reject_incomplete_coverage_or_mixed_boots(self):
        self.samples[-1]["pid"] = 2
        with self.assertRaises(ValueError):
            self.result()
        self.samples[-1]["pid"] = 1
        self.last_write_ns += 3_000_000_000
        with self.assertRaises(ValueError):
            self.result()

    def test_reject_reset_and_unordered_samples(self):
        self.samples[3]["calls"]["run"]["count"] = 0
        with self.assertRaises(ValueError):
            self.result()
        self.samples.reverse()
        with self.assertRaises(ValueError):
            self.result()


if __name__ == "__main__":
    unittest.main()
