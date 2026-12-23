# SPDX-License-Identifier: GPL-3.0-or-later
"""Regression tests for matching page callbacks to cumulative WHPX samples."""
from contextlib import redirect_stderr, redirect_stdout
from io import StringIO
import json
from pathlib import Path
import runpy
import subprocess
import tempfile
import unittest
from unittest.mock import Mock, patch

tools = runpy.run_path(str(Path(__file__).with_name("whpx-scroll.py")))
summarize = tools["summarize"]
probe = runpy.run_path(str(Path(__file__).with_name("firefox-scroll.py")))


class ViewportTest(unittest.TestCase):
    def test_match_inner_size_with_window_decorations(self):
        client = Mock()
        client.command.side_effect = [{"value": [1332, 1024, 1280, 839, 2]}, {},
                                      {"value": [1332, 1073, 1280, 888, 2]}]
        with patch("time.sleep"):
            probe["match_viewport"](client, 1280, 888, 2)
        self.assertEqual(client.command.call_args_list[1].args, (
            "WebDriver:SetWindowRect", {"width": 1332, "height": 1073}))

    def test_reject_wrong_density_or_ignored_resize(self):
        for scale in (1, 2):
            client = Mock()
            client.command.return_value = {"value": [1332, 1024, 1280, 839, scale]}
            with patch("time.sleep"), self.assertRaisesRegex(RuntimeError, "requested viewport"):
                probe["match_viewport"](client, 1280, 888, 2)


class ExitTest(unittest.TestCase):
    def test_only_browser_threads_with_complete_stat_are_sampled(self):
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            for tid, contents in (("8", "8 (task ) one) R " + "0 " * 10 + "11 22 33"),
                                  ("9", "9 (exiting) S")):
                (root / tid).mkdir()
                (root / tid / "stat").write_text(contents)
            sample = probe["shutdown_sample"]
            constructor = Mock(return_value=root)
            with patch.dict(sample.__globals__, Path=constructor):
                self.assertEqual(sample(8), [[8, "task ) one", "R", 11, 22]])
                constructor.assert_called_once_with("/proc", "8", "task")
                (root / "8/io").write_text("rchar: 7\nsyscw: 1\nother: 2\n")
                self.assertEqual(sample(8)[0][-1], {"rchar": 7, "syscw": 1})

    def test_observation_never_converts_timeout_to_success(self):
        wait = probe["wait_for_exit"]
        timeout = subprocess.TimeoutExpired("firefox", 20)
        for observe, outcomes in ((False, [timeout]), (True, [timeout, 0]),
                                  (True, [timeout] * 4)):
            process = Mock(pid=7)
            process.wait.side_effect = outcomes
            out, err = StringIO(), StringIO()
            with patch.dict(wait.__globals__, shutdown_sample=lambda pid: []), \
                    redirect_stdout(out), redirect_stderr(err), \
                    self.assertRaises(subprocess.TimeoutExpired) as failed:
                wait(process, observe, {"passes": []}, {"scroll_report": 10})
            self.assertIs(failed.exception, timeout)
            self.assertEqual(process.wait.call_count, len(outcomes))
            self.assertEqual(process.wait.call_args_list[0].kwargs, {"timeout": 20})
            if observe:
                partial = json.loads(out.getvalue())
                self.assertFalse(partial["valid"])
                self.assertTrue(partial["partial"])
                self.assertEqual(partial["milestones_s"], {"scroll_report": 10})
                self.assertEqual("late_exit" in err.getvalue(), outcomes[-1] == 0)
            else:
                self.assertFalse(out.getvalue() or err.getvalue())
        process.wait.side_effect = [0]
        self.assertEqual(wait(process, True, {}, {}), 0)


class BatchTest(unittest.TestCase):
    def test_counts_full_batches_in_completion_order_and_rejects_partial_work(self):
        rates = probe["batch_rates"]
        direct = {"start": 5, "completed": [[1, 5], [0, 25]]}
        fetch = {"start": 31, "completed": [[0, 2], [1, 10]]}
        blob = {"start": 42, "completed": [[1, 1], [0, 8]]}
        data = dict(sizes=[19, 23], direct=direct, fetch_batch=fetch, blob_decode=blob)
        self.assertEqual(rates(data, [19, 23]), dict(direct=80, fetch_batch=200, blob_decode=250))
        for change in (dict(sizes=[23, 19]), dict(blob_decode=dict(blob, start=39)),
                       dict(fetch_batch=dict(fetch, completed=[[1, 5]])),
                       dict(direct=dict(direct, completed=[[1, 1], [1, 10]])),
                       dict(direct=dict(direct, completed=[[1, 8], [0, 3]]))):
            with self.assertRaises(ValueError):
                rates(dict(data, **change), [19, 23])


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
        self.assertEqual(images["first_decode_ms"], 530)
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

    def test_guest_frames_without_hosted_profile(self):
        events = self.timed_frames()
        result = summarize(self.report, None, None, events)
        self.assertEqual(result["page_origin_unix_ns"], 10_000_000_000)
        first = result["passes"][0]
        self.assertEqual(first["presentation"]["acks"], 3)
        self.assertNotIn("ack_gaps_at_least_100ms", first["presentation"])
        self.assertNotIn("calls", first)
        self.assertNotIn("pause_union_ns", first)
        self.assertNotIn("outside_both_ns", first["presentation"]["gaps_over_500ms"][0])
        with self.assertRaises(ValueError):
            summarize(self.report, None, None, events[:-1])
        with self.assertRaises(ValueError):
            summarize(self.report, [], None, events)

    def test_inter_ack_gap_accounts_for_overlapping_later_scene(self):
        events = self.timed_frames()
        for i, (event, submitted) in enumerate(zip(
                events, (11_100_000, 11_101_000, 13_400_000, 13_000_000))):
            event.update(revision=i, picked_us=event["queued_us"], scene=dict(
                revision=i, submitted_us=submitted, ready_us=submitted,
                published_us=submitted, gpu_submission=True))
        def stalls():
            first = summarize(self.report, None, None, events)["passes"][0]
            return first["presentation"]["ack_gaps_at_least_100ms"]
        self.assertEqual(stalls(), [dict(gap_ns=[1_152_000_000, 3_450_000_000],
                                        before_next_submit_ns=2_248_000_000,
                                        outside_scenes_ns=1_848_000_000)])
        events[2]["scene"]["submitted_us"] = 11_000_000
        self.assertEqual(stalls()[0]["before_next_submit_ns"], 0)
        self.assertEqual(stalls()[0]["outside_scenes_ns"], 0)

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
        self.assertEqual(p["ack_interval_p95_ns"], 2_298_000_000)
        self.assertEqual(p["ack_gaps_over_500ms"], 1)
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

    def test_scene_intervals_include_late_frames_without_counting_overlap_twice(self):
        events = self.timed_frames()
        events[2].update(revision=40, picked_us=13_445_000, scene={
            "revision": 40, "submitted_us": 11_100_000, "gpu_submission": True,
            "ready_us": 11_200_000, "published_us": 11_300_000})
        self.samples[2]["pauses_ns"] = [[1_120_000_000, 100_000_000]]
        first = summarize(self.report, self.samples, 0, events)["passes"][0]["presentation"]
        self.assertEqual(first["timed_scenes"], 1)
        self.assertEqual(first["gpu_submissions"], 1)
        self.assertEqual(first["submit_to_ready_p95_ns"], 100_000_000)
        self.assertEqual(first["pickup_to_queue_p95_ns"], 1_000_000)
        gap = first["gaps_over_500ms"][-1]
        self.assertEqual(gap["submissions"], 0)
        self.assertEqual(gap["before_queue_ns"], 2_296_000_000)
        self.assertEqual(gap["submit_to_ready_ns"], 50_000_000)
        self.assertEqual(gap["outside_all_ns"], 0)
        events[2]["revision"] += 1
        with self.assertRaisesRegex(ValueError, "revisions"):
            summarize(self.report, self.samples, 0, events)
        events[2]["revision"] -= 1
        events[2]["picked_us"] = 11_100_000
        with self.assertRaisesRegex(ValueError, "scene timestamps"):
            summarize(self.report, self.samples, 0, events)

    def test_submission_before_pass_end_acknowledged_after_pass(self):
        events = self.timed_frames()
        events.append(dict(events[3], sequence=4, revision=7, picked_us=18_000_000,
                           queued_us=18_001_000, delivered_us=18_004_000,
                           timing=dict(apply_us=18_002_000, ack_us=18_003_000, software=False),
                           scene=dict(revision=7, submitted_us=17_500_000, ready_us=17_600_000,
                                      published_us=17_601_000, gpu_submission=False)))
        second = summarize(self.report, self.samples, 0, events)["passes"][1]["presentation"]
        self.assertEqual(second["submissions"], 1)
        self.assertEqual(second["timed_scenes"], 0)
        self.assertEqual(second["before_queue_ns"], 150_000_000)
        self.assertEqual(second["acks"], 1)

    def test_image_delays_clip_and_overlap_the_frame_and_pause_only_once(self):
        events = self.timed_frames()
        self.samples[3]["pauses_ns"] = [[1_200_000_000, 200_000_000]]
        self.report.update(requested=2, requests=[["0.png", 1100], ["1.png", 1300]],
                           decoded=[[1, 1500], [0, 1350]])
        self.report["passes"][0].update(before=0, after=2)
        def gap():
            first = summarize(self.report, self.samples, 0, events)["passes"][0]
            return first["presentation"]["gaps_over_500ms"][-1]
        self.assertEqual(gap()["response_to_decode_ns"], 350_000_000)
        self.assertEqual(gap()["outside_including_images_ns"], 1_946_000_000)
        self.report["decoded"].pop()
        self.assertNotIn("response_to_decode_ns", gap())

    def test_live_covers_use_observed_time_and_net_change(self):
        self.report.update(live=True, baseline={"at_ms": 32000, "covers": 16,
                                                "first_response_ms": 1920},
                           first={"at_ms": 46000, "covers": 9})
        aligned = self.result()
        self.assertNotIn("images", aligned)
        self.assertEqual(aligned["homepage"], {
            "first_image_response_ms": 1920, "baseline_covers_per_second": .5,
            "scroll_net_covers_per_second": -.5})
        self.report["first"]["at_ms"] = 31000
        with self.assertRaises(ValueError):
            self.result()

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

    def test_marker_requires_control_and_fresh_matching_scene(self):
        events = self.timed_frames()
        for row, color in zip(events, [1, 1, 2, 1]):
            row["timing"]["marker"] = color
        report = {"origin": 11000, "valid": True, "wheels": [[151, 151], [3800, 3900]],
                  "actions_us": [[11_151_200, 12_900_000], [14_780_000, 14_890_000]]}
        events[2]["scene"] = {"submitted_us": 13_440_000}

        def measure():
            return tools["wheel_timings"](report, events)

        first, second = measure()
        self.assertEqual(first["marker_sequence"], 2)
        self.assertEqual(first["marker_submit_us"], 2_288_800)
        self.assertEqual(first["marker_ack_us"], 2_298_800)
        self.assertEqual(second["marker_ack_us"], 220_000)
        self.samples[4]["pauses_ns"] = [[4_770_000_000, 70_000_000],
                                        [4_790_000_000, 80_000_000]]
        timed = tools["wheel_timings"](report, events, samples=self.samples)[1]
        self.assertEqual(timed["pause_to_dom_ns"], 20_000_000)
        self.assertEqual(timed["pause_dom_to_marker_ns"], 70_000_000)
        self.samples[4]["pause_lost"] = 1
        with self.assertRaises(ValueError):
            tools["wheel_timings"](report, events, samples=self.samples)
        events[2]["scene"]["submitted_us"] = 11_080_000
        self.assertIsNone(measure()[0]["marker_ack_us"])
        events[2]["timing"]["marker"] = 0
        self.assertTrue(all(r["marker_ack_us"] is None for r in measure()))
        events[2]["timing"]["marker"] = 3
        with self.assertRaises(ValueError):
            measure()


if __name__ == "__main__":
    unittest.main()
