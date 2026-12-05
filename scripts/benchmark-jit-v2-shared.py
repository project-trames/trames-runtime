#!/usr/bin/env python3
# SPDX-License-Identifier: GPL-3.0-or-later
"""Fresh-process, four-worker native/JIT comparison; benchmark pins each worker."""
import argparse
import json
import statistics
import subprocess
from pathlib import Path

parser = argparse.ArgumentParser(description=__doc__)
parser.add_argument('binary', type=Path)
parser.add_argument('output', type=Path)
parser.add_argument('--samples', type=int, default=32)
args = parser.parse_args()
if args.samples < 1:
    parser.error('--samples must be positive')
samples = {kind: [] for kind in ('guarded', 'readonly')}
for index in range(args.samples):
    order = list(samples) if index % 2 == 0 else list(samples)[::-1]
    for kind in order:
        output = subprocess.check_output([str(args.binary.resolve()), kind], text=True, timeout=30)
        samples[kind].append(json.loads(output))
result = {
    'method': f'{args.samples} fresh processes per case; 4 pinned workers; first of 7 samples discarded; alternate native/JIT order',
    'samples': samples,
    'median_ratios': {kind: statistics.median(s['ratio'] for s in values) for kind, values in samples.items()},
}
args.output.write_text(json.dumps(result, indent=2) + '\n')
print(json.dumps(result['median_ratios']))
