#!/usr/bin/env python3
# SPDX-License-Identifier: GPL-3.0-or-later
"""Run each M2 same-source case in 32 fresh, sequential Linux processes."""
import argparse
import hashlib
import json
import os
from pathlib import Path
import platform
import statistics
import subprocess

parser = argparse.ArgumentParser(description=__doc__)
parser.add_argument('binary', type=Path)
parser.add_argument('output', type=Path)
parser.add_argument('--samples', type=int, default=32)
parser.add_argument('--iterations', type=int, default=2_000_000)
args = parser.parse_args()
args.output.mkdir(parents=True, exist_ok=True)
cpu = min(os.sched_getaffinity(0))
records = []
with (args.output / 'samples.jsonl').open('w') as output:
    for sample in range(args.samples):
        # Rotate case order across fresh processes; each binary alternates
        # native/JIT order and excludes its own first cold iteration.
        cases = ['scalar', 'memory', 'cold', 'pointer']
        cases = cases[sample % 4:] + cases[:sample % 4]
        for case in cases:
            result = subprocess.run(
                [str(args.binary.resolve()), case, str(args.iterations)],
                text=True, capture_output=True, check=True,
                preexec_fn=lambda: os.sched_setaffinity(0, {cpu}), timeout=120,
            )
            row = json.loads(result.stdout)
            row['sample'] = sample
            records.append(row)
            output.write(json.dumps(row) + '\n')
            output.flush()
summary = {}
for case in ['scalar', 'memory', 'cold', 'pointer']:
    rows = [row for row in records if row['case'] == case]
    native = statistics.median(row['native_ns'] for row in rows)
    jit = statistics.median(row['jit_ns'] for row in rows)
    summary[case] = {'native_ns_median': native, 'jit_ns_median': jit,
                     'ratio_of_medians': jit / native,
                     'process_ratio_median': statistics.median(row['ratio'] for row in rows),
                     'process_ratio_min': min(row['ratio'] for row in rows),
                     'process_ratio_max': max(row['ratio'] for row in rows)}
metadata = {'host': platform.uname()._asdict(), 'host_page_size': os.sysconf('SC_PAGESIZE'),
            'virtual_cpu_affinity': cpu, 'processes_per_case': args.samples,
            'iterations': args.iterations,
            'binary_sha256': hashlib.sha256(args.binary.read_bytes()).hexdigest(),
            'runner_sha256': hashlib.sha256(Path(__file__).read_bytes()).hexdigest(),
            'summary': summary}
(args.output / 'summary.json').write_text(json.dumps(metadata, indent=2) + '\n')
print(json.dumps(summary, indent=2))
