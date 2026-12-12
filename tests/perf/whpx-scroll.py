#!/usr/bin/env python3
# SPDX-License-Identifier: GPL-3.0-or-later
"""Align a Firefox scroll report with a single, closed WHPX profile.

Use the original Windows file's last write time. The final counter sample is
written on shutdown. Page and host wall clocks must agree during the capture.
Pass totals use whole intervals inside the pass. For the longest callback gap
we also report the enclosing samples, which can include time outside the gap.
Concurrent timers overlap.
"""
import argparse
import json
from pathlib import Path

OPERATIONS = (
    "run", "full_handoff", "get_xsave", "admission", "pf_table_wait",
    "pf_race_hit", "pf_slow", "pf_fast", "pf_export", "import_wait",
    "map", "map_storage_imported", "unmap", "mm_pause", "shared_pages_examined",
    "sync_write_refresh", "sync_write_time",
)


def summarize(report, samples, last_write_ns):
    if not report["valid"] or len(report["passes"]) != 2:
        raise ValueError("expected a valid two-pass scroll report")
    if len(samples) < 2 or len({s["pid"] for s in samples}) != 1:
        raise ValueError("use a fresh profile for a single Dev boot")
    elapsed = [s["elapsed_ns"] for s in samples]
    if any(a >= b for a, b in zip(elapsed, elapsed[1:])):
        raise ValueError("unordered samples or multiple boots")
    # Approximate to sample granularity. Formatting and final file I/O
    # happen after the profiler reads the host's monotonic clock.
    origin = last_write_ns - elapsed[-1]
    page = round(report["origin"] * 1_000_000) - origin
    keys = [key for key in OPERATIONS if key in samples[0]["calls"]]

    def window(first, last):
        a, b = samples[first]["calls"], samples[last]["calls"]
        delta = {key: {unit: b[key][unit] - a[key][unit] for unit in ("count", "ns")}
                 for key in keys}
        if any(n < 0 for counter in delta.values() for n in counter.values()):
            raise ValueError("counters reset within the capture")
        return {
            "samples": [first, last],
            "covered_ns": elapsed[last] - elapsed[first],
            "calls": delta,
        }

    results = []
    for phase in report["passes"]:
        start = page + round(phase["start"] * 1_000_000)
        end = start + round(phase["frames"][-1] * 1_000_000)
        indices = [i for i, t in enumerate(elapsed) if start <= t <= end]
        if len(indices) < 2 or start < elapsed[0] or end > elapsed[-1]:
            raise ValueError("incomplete pass coverage, check clocks and last write time")
        first, last = indices[0], indices[-1]
        frames = phase["frames"]
        _, left, right = max((b - a, a, b) for a, b in zip([0] + frames, frames))
        gap_start = start + round(left * 1_000_000)
        gap_end = start + round(right * 1_000_000)
        before = max(i for i, t in enumerate(elapsed) if t <= gap_start)
        after = min(i for i, t in enumerate(elapsed) if t >= gap_end)
        results.append({
            "pass_ns": [start, end],
            **window(first, last),
            "longest_gap_ns": [gap_start, gap_end],
            "enclosing_samples": window(before, after),
        })
    return {"profile_origin_unix_ns": origin, "passes": results}


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("scroll", type=Path)
    parser.add_argument("profile", type=Path)
    parser.add_argument("--last-write-ns", type=int, help="original profile mtime if copied")
    args = parser.parse_args()
    report = json.loads(args.scroll.read_text())
    samples = [json.loads(line) for line in args.profile.read_text().splitlines()]
    print(json.dumps(summarize(report, samples, args.last_write_ns or args.profile.stat().st_mtime_ns),
                     indent=2))
