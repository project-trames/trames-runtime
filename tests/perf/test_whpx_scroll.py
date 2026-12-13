# SPDX-License-Identifier: GPL-3.0-or-later
"""Regression tests for matching page callbacks to cumulative WHPX samples."""
from pathlib import Path
import runpy
import unittest

tools = runpy.run_path(str(Path(__file__).with_name("whpx-scroll.py")))
summarize = tools["summarize"]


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

    def test_window_subset_and_second_lock_remain_separate(self):
        for i, sample in enumerate(self.samples):
            for name, rate in (("pf_table_wait", 12), ("pf_install_wait", 7),
                               ("map_storage_imported", 5), ("map_import_window", 3),
                               ("import_window_reuse", 29)):
                sample["calls"][name] = {"count": rate * i, "ns": rate * i * 100}
        calls = self.result()["passes"][0]["calls"]
        self.assertEqual(calls["pf_table_wait"]["ns"], 2400)
        self.assertEqual(calls["pf_install_wait"]["ns"], 1400)
        self.assertEqual(calls["map_storage_imported"]["count"], 10)
        self.assertEqual(calls["map_import_window"]["count"], 6)
        self.assertEqual(calls["import_window_reuse"]["count"], 58)
        self.assertNotIn("import_window_fallback", calls)

    def test_images_match_by_name_across_passes(self):
        self.report.update(requested=2, requests=[["0.png", 400], ["1.png", 500]],
                           decoded=[[1, 530], [0, 4300]])
        self.report["passes"][0].update(before=0, after=1)
        images = self.result()["images"]
        self.assertEqual(images["first_decoded"], 1)
        self.assertAlmostEqual(images["first_per_second"], 1000 / 3400)
        self.assertEqual(images["response_to_decode_median_ms"], 1965)
        self.assertEqual(images["response_to_decode_p95_ms"], 3900)
        self.report["decoded"].pop()
        self.assertNotIn("images", self.result())
        self.report["decoded"].append([1, 4500])
        with self.assertRaises(ValueError):
            self.result()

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

    def timed_frames(self):
        for sample in self.samples:
            sample.update(origin_unix_ns=10_000_000_000, pauses_ns=[], pause_lost=0)
        return [{"kind": "frame", "window": 8, "sequence": i,
                 "queued_us": t - 4000, "delivered_us": t + 1000,
                 "timing": {"apply_us": t - 3000, "ack_us": t, "software": False},
                 "presented": True}
                for i, t in enumerate((11_151_000, 11_152_000, 13_450_000, 15_000_000))]

    def test_clipped_concurrent_pauses_and_frame_intervals(self):
        events = self.timed_frames()
        self.samples[3]["pauses_ns"] = [[1_100_000_000, 100_000_000],
                                        [1_180_000_000, 50_000_000]]
        # An arbitrary copy timestamp must not move the page on the timeline.
        result = summarize(self.report, self.samples, 0, events)
        first = result["passes"][0]
        self.assertEqual(first["pause_union_ns"], 130_000_000)
        self.assertEqual(first["pause_in_longest_gap_ns"], 80_000_000)
        p = first["presentation"]
        self.assertEqual(p["acks"], 3)
        self.assertEqual(p["in_flight_ns"], 11_000_000)
        self.assertEqual(p["in_longest_gap"]["acks"], 2)
        self.assertEqual(p["in_longest_gap"]["applying_ns"], 5_000_000)
        # Two early frames overlap the pause. Only the late frame adds 4 ms.
        self.assertEqual(p["gaps_over_500ms"][-1]["outside_both_ns"], 2_216_000_000)
        self.assertEqual(p["queue_to_apply_p95_ns"], 1_000_000)
        self.assertEqual(p["apply_to_ack_p95_ns"], 3_000_000)

    def test_reject_mixed_windows_and_bad_clocks(self):
        events = self.timed_frames()
        events[1]["window"] = 9
        with self.assertRaises(ValueError):
            summarize(self.report, self.samples, 0, events)
        aligned = summarize(self.report, self.samples, 0, events, 8)
        self.assertEqual(aligned["passes"][0]["presentation"]["acks"], 2)
        events[0]["delivered_us"] = events[0]["queued_us"]
        with self.assertRaises(ValueError):
            summarize(self.report, self.samples, 0, events, 8)

    def test_wheel_excludes_pending_frames_and_later_actions(self):
        events = self.timed_frames()
        report = {"origin": 11000, "valid": True, "wheels": [[100, 149], [2000, 2010]],
                  "actions_us": [[11_080_000, 11_110_000], [12_950_000, 13_010_000]]}
        first, second = tools["wheel_timings"](report, events)
        self.assertEqual(first, {"dom_us": 20000, "raf_us": 69000, "next_ack_us": None})
        self.assertEqual(second["next_ack_us"], 500000)
        report["wheels"].pop()
        with self.assertRaises(ValueError):
            tools["wheel_timings"](report, events)


if __name__ == "__main__":
    unittest.main()
