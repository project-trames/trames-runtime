#!/usr/bin/env python3
# SPDX-License-Identifier: GPL-3.0-or-later
"""Check the archived samples and print the medians in the validation report."""

import csv
import json
from collections import defaultdict
from pathlib import Path
from statistics import median

ROOT = Path(__file__).resolve().parent


def read(name):
    with (ROOT / (name + ".csv")).open(newline="") as f:
        yield from csv.DictReader(f)


def phone_summary():
    archive = json.loads((ROOT / "phone.json").read_text())
    runs = archive["runs"]
    samples = defaultdict(list)
    for row in read("host"):
        samples[row["run"]].append(row)
    assert samples.keys() == runs.keys()
    assert runs["reference"]["apk_sha256"] != runs["ship"]["apk_sha256"]
    for name, run in runs.items():
        assert not any(run["guest_markers"].values())
        if name.endswith("_home"):
            assert not run["click_ms"]
            assert run["apk_sha256"] == runs[name.removesuffix("_home")]["apk_sha256"]
        rows = samples[name]
        clocks = [float(row["sample_start_s"]) for row in rows]
        assert clocks == sorted(set(clocks))
        times = run["first_sample_s"]
        assert set(times.values()).issubset(clocks)
        groups = {"host_complete": rows}
        if "launcher" in times:
            groups["host_to_launcher"] = rows[: clocks.index(times["launcher"]) + 1]
        for key, group in groups.items():
            assert run[key] == {
                "samples": len(group),
                "max_vma": max(int(r["vma"]) for r in group),
                "max_hwm_kib": max(int(r["hwm_kib"]) for r in group),
                "min_available_kib": min(int(r["available_kib"]) for r in group),
            }
        point = next(r for r in rows if int(r["watch_s"]) >= 120)
        for k, v in run["host_at_120s"].items():
            assert v == float(point[k])
        kernel = run["host_at_120s"]["system_ticks"] / archive["clk_tck"]
        if "stopped" in run:
            stop = run["stopped"]
            assert stop["last_screen_sample_s"] in clocks and stop["reason"] == "battery_floor"
            assert "launcher" not in times and "host_to_launcher" not in run
            assert not run["screens"] and not run["foreground_s"]
            assert run["native_fatal_signals"] == [["6 (SIGABRT)", "traced_probes"]]
            print(f"{name} launcher=unobserved kernel_cpu_at_120s={kernel:.2f}s (traced_probes aborted)")
            continue
        assert not run["native_fatal_signals"]
        screen = run["screens"]["launcher"]
        focus = run["foreground_s"]["launcher"]
        assert times["launcher"] == screen["sample_start_s"] <= focus
        elapsed = screen["watch_s"] - run["launcher_watch_s"]["resumed"]
        print(
            f'{name} launcher={screen["sample_start_s"]:.3f}s focus={focus:.3f}s',
            f"from_resumed~{elapsed}s kernel_cpu_at_120s={kernel:.2f}s",
            f'after_completed={times["launcher"] - times["completed"]:.3f}s',
        )
    old, new = [runs[name]["first_sample_s"]["launcher"] for name in ("reference", "ship")]
    print(f"{old:.3f}s -> {new:.3f}s saved={old - new:.3f}s ({1 - new / old:.1%})")


def summarize():
    binaries = json.loads((ROOT / "binaries.json").read_text())
    metrics = defaultdict(lambda: defaultdict(list))
    for name in ("address", "rotation", "copy", "copy-repeat", "copy-profile"):
        for row in read(name):
            host = row.get("host", "x40")
            phase = row.get("round", name.removeprefix("copy-"))
            build = row["build"]
            key = f"{host}-{build}"
            if build != "reference":
                probe = "anon-copy" if name in ("copy", "copy-repeat") else name
                assert binaries[key][probe] != binaries[f"{host}-reference"][probe]
            if name == "address":
                value = int(row["ns"]) / int(row["loads"])
                metrics[host, phase, row["kind"], "ns/load"][build].append(value)
            elif name == "rotation":
                mms, passes = int(row["mms"]), int(row["passes"])
                ns = int(row["ns"])
                faults = int(row["faults"])
                assert int(row["entries"]) > 0 and int(row["failed"]) == 0
                assert ns // (mms * passes) == int(row["ns_per_lease"])
                assert faults == int(row["new"])
                label = f'{row["as_limit"]} {mms:02} mm'
                elapsed = ns / (mms * passes) / 1000
                metrics[host, phase, label, "us/assignment"][build].append(elapsed)
                metrics[host, phase, label, "faults"][build].append(faults)
            else:
                assert int(row["trial"]) > 0
                assert int(row["failures"]) == int(row["fallback"]) == 0
                assert int(row["charged_pages"]) == 24577
                threads = int(row.get("threads", 6))
                expected = {1: 34, 6: 84}[threads]
                assert int(row["faults"]) == int(row["projections"]) == expected
                group = f"{threads}T"
                fields = ("fill_ns", "write_ns", "read_ns", "cleanup_ns")
                if name == "copy-profile":
                    group += f' mask={row["mask"]} pinned={row["pinned"]}'
                    if row["pinned"] == "true":
                        assert row["first"] == row["last"] and row["migrations"] == "0"
                    row["gap_ns"] = int(row["write_ns"]) - int(row["slow_cpu_ns"])
                    fields = ("write_ns", "slow_cpu_ns", "total_cpu_ns", "gap_ns")
                for metric in fields:
                    label = f'{group} {metric.removesuffix("_ns")}'
                    metrics[host, phase, label, "ms"][build].append(int(row[metric]) / 1e6)
    for (host, phase, label, unit), builds in sorted(metrics.items()):
        assert set(builds) == {"reference", "prod" if phase == "first" else "ship"}
        assert len(set(map(len, builds.values()))) == 1
        samples = len(builds["reference"])
        results = [f"{build}={median(values):.3f}" for build, values in builds.items()]
        print(host, phase, label, unit, f"n={samples}", *results)


if __name__ == "__main__":
    phone_summary()
    summarize()
