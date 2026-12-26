#!/usr/bin/env python3
# SPDX-License-Identifier: GPL-3.0-or-later
"""Check the archived measurements against the report without running workloads."""
import json
import math
from pathlib import Path
import re
from statistics import median

if not __debug__:
    raise SystemExit("Run without -O to enable the checks.")

root = Path(__file__).resolve().parent
report = root.with_suffix(".md").read_text(encoding="utf-8")
runs = json.loads((root / "measurements.json").read_text(encoding="utf-8"))
urls = set()
outputs = {
    "919304": "cd0171216d1797c63d08de4b2890b9a8a26ed8f57175c8ecf31d74cab22dfca1",
    "3677216": "c75e9c8d27eff840f5a063e8b3b08af917c3053e0242e2317c9377c8afd3e004",
}
archive = "2db445a489ecbd4c5661b43d10f3ceb385af9147ae8bdeb8fa46d77cdd26b418"
groups = 0

for phase, run in runs.items():
    for platform in ("linux", "android"):
        gb = run.get(platform + "_gb")
        if gb:
            assert gb["complete"] and gb["stages"] == 32 and gb["rc"] == 0, phase
            assert gb["archive"] == archive, phase
            scores = gb["scores"]
            names = set(scores) - {"Overall"}
            assert len(names) == 16, phase
            assert set(gb["stage_starts_s"]) == {"upload"} | {
                f"{mode} {name}" for name in names for mode in ("single", "multi")
            }, phase
            assert all(len(pair) == 2 and min(pair) > 0 for pair in scores.values()), phase
            url = gb["url"]
            assert re.fullmatch(r"https://browser\.geekbench\.com/v6/cpu/\d+", url), phase
            assert url not in urls, phase
            urls.add(url)
            single, multi = scores["Overall"]
            assert f"[{single} / {multi}]({url})" in report, phase
            if platform == "android":
                assert gb["sha256"] == run["android_gzip_binary_sha256"], phase
                assert max(row[1] for row in gb["vma_samples"]) == gb["vma_peak_sample"], phase
                if "vma_max_by_stage" in gb:
                    peaks = gb["vma_max_by_stage"].values()
                    assert max(row[0] for row in peaks) == gb["vma_peak_sample"], phase
                    samples = [row[1:] for row in gb["vma_samples"]]
                    assert all(row in samples for row in peaks), phase
                    for row in samples:
                        assert len(row) in (12, 14), phase
                        assert sum(row[1:4]) + sum(row[6:10]) == row[0], phase

        gzip = run.get(platform + "_gzip")
        if not gzip:
            continue
        assert set(gzip) == set(outputs), phase
        for size, samples in gzip.items():
            groups += 1
            assert samples["sha256"] == outputs[size], phase
            for key in ("jit", "native_before", "native_after"):
                assert len(samples[key]) == 8 and min(samples[key]) > 0, phase
            jit = median(samples["jit"][1:]) / 1e6
            native = median(samples["native_before"][1:] + samples["native_after"][1:]) / 1e6
            assert jit == samples["jit_ms"] and native == samples["native_ms"], phase
            assert math.isclose(jit / native, samples["ratio"], rel_tol=1e-12), phase

assert set(re.findall(r"https://browser\.geekbench\.com/v6/cpu/\d+", report)) == urls
for name in ("gzip-checked", "gzip-quiet"):
    data = json.loads((root / (name + ".json")).read_text(encoding="utf-8"))
    assert len(data["order"]) == len(data["ms"]) == 8
    for entry in data["order"]:
        version, phase = entry.split("+")
        row = data["ms"][phase]
        assert row["v"] == version
        original = runs[phase]["linux_gzip"]["3677216"]
        for key in ("jit_ms", "native_ms", "ratio"):
            assert math.isclose(row[key], original[key], rel_tol=1e-12), phase

micro = json.loads((root / "micro.json").read_text(encoding="utf-8"))["samples"]
assert set(micro) == {name for name, record in runs.items() if "m2" in record}
processes = 0
for phase, cases in micro.items():
    assert set(cases) == set(runs[phase]["m2"]) | set(runs[phase]["m3"])
    for case, samples in cases.items():
        native, jit = samples["native_ns"], samples["jit_ns"]
        assert all(len(row) == 32 and min(row) > 0 for row in samples.values()), phase
        processes += len(native)
        if case in runs[phase]["m2"]:
            ratio = median(jit) / median(native)
            assert round(ratio, 6) == runs[phase]["m2"][case], (phase, case)
        else:
            ratio = median(j / n for j, n in zip(jit, native))
            assert round(ratio, 6) == runs[phase]["m3"][case], (phase, case)

print(f"Verified {len(urls)} Geekbench results, {groups} gzip groups, "
      f"16 interleaved runs and {processes} microbenchmark processes.")
