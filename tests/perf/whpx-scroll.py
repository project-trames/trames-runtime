#!/usr/bin/env python3
# SPDX-License-Identifier: GPL-3.0-or-later
"""Align a Firefox scroll report with a single, closed WHPX profile.

Use the original Windows file's last write time. The final counter sample is
written on shutdown. Page and host wall clocks must agree during the capture.
Pass totals use whole intervals inside the pass. For the longest callback gap
we also report the enclosing samples, which can include time outside the gap.
Concurrent timers overlap. For fully loaded pages the image timings match
the resource response and decode completion by name across both passes.
"""
import argparse
import json
import math
from pathlib import Path
from statistics import median

OPERATIONS = (
    "run", "full_handoff", "get_xsave", "admission", "pf_table_wait",
    "pf_install_wait", "pf_install_race", "pf_race_hit", "pf_slow", "pf_fast",
    "pf_export", "import_wait", "import_window_wait", "import_window_reuse",
    "import_window_fallback", "map_import_window", "unmap_import_window",
    "map", "map_storage_imported", "unmap", "mm_pause", "shared_pages_examined",
    "sync_write_refresh", "sync_write_time",
)


def image_timings(report):
    """Match Resource Timing responseEnd to decode() completion by PNG number.

    This includes scheduling of the promise callback. The server and browser
    may process data before responseEnd. It does not measure decoder CPU time.
    """
    ends = {name: end for name, end in report["requests"]}
    decoded = {f"{index}.png": end for index, end in report["decoded"]}
    if (not report["valid"] or not ends or ends.keys() != decoded.keys()
            or len(ends) != len(report["requests"]) or len(decoded) != len(report["decoded"])
            or len(ends) != report["requested"]):
        raise ValueError("expected one response and decode per requested PNG")
    delays = sorted(decoded[name] - end for name, end in ends.items())
    first = report["passes"][0]
    return {
        "first_decoded": first["after"] - first["before"],
        "first_per_second": (first["after"] - first["before"]) * 1000 / first["frames"][-1],
        "response_to_decode_median_ms": median(delays),
        "response_to_decode_p95_ms": delays[math.ceil(.95 * len(delays)) - 1],
    }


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
    aligned = {"profile_origin_unix_ns": origin, "passes": results}
    # A valid slow run can still have outstanding requests. Keep the WHPX
    # timeline without biasing the latency summary toward completed images.
    if (report.get("requested") and len(report["requests"]) == report["requested"]
            and len(report["decoded"]) == report["requested"]):
        aligned["images"] = image_timings(report)
    return aligned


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
