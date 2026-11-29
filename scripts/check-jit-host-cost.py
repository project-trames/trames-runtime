#!/usr/bin/env python3
# SPDX-License-Identifier: GPL-3.0-or-later
"""Offline acceptance of matched native/JIT host-cost records; never product code."""
import argparse
import json
import statistics
import sys
from pathlib import Path

parser = argparse.ArgumentParser(description=__doc__)
parser.add_argument("records", type=Path)
parser.add_argument("--budget", type=float, default=1.30)
parser.add_argument("--mode", action="append", choices=["serial", "private", "guarded", "readonly"])
args = parser.parse_args()
if args.budget <= 0:
    parser.error("budget must be positive")
data = json.loads(args.records.read_text())
modes = args.mode or ["serial", "private", "guarded", "readonly"]
native = {}
jit = {}
for record in data["records"]:
    backend = record["backend"]
    for row in record["rows"]:
        if not row["workload"].startswith("memory-"):
            continue
        if row["median_ns"] != statistics.median(row["samples_ns"]):
            raise ValueError("stored median differs from raw samples")
        key = row["workload"]
        if backend == "native":
            native.setdefault(key, []).append(row["median_ns"])
        elif backend == "jit" and row["mode"] in modes:
            jit.setdefault((key, row["mode"]), []).append(row["median_ns"])
if not native or len(jit) != len(native) * len(modes):
    raise ValueError("missing native or selected JIT memory cells")
passed = True
for (work, mode), samples in sorted(jit.items()):
    if len(samples) != len(native[work]):
        raise ValueError("native/JIT process counts differ")
    ratio = statistics.median(samples) / statistics.median(native[work])
    within = ratio <= args.budget
    passed &= within
    print(f"{'PASS' if within else 'FAIL'} {work:24s} {mode:8s} {ratio:.3f}x / {args.budget:.2f}x")
print("Memory budget accepted" if passed else "Memory budget NOT met")
sys.exit(0 if passed else 1)
