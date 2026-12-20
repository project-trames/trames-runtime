#!/usr/bin/env python3
# SPDX-License-Identifier: GPL-3.0-or-later
"""Check every paired Session handoff row and report within-block changes."""
import argparse
import csv
import struct
from collections import defaultdict
from pathlib import Path
from statistics import median

from session_handoff import timings


def measurements(path):
    runs = defaultdict(lambda: defaultdict(dict))
    with path.open(newline='') as f:
        for row in csv.DictReader(f):
            key = row['run'], row['backend'], row['case'], row['group']
            index = int(row['pair']), int(row['place'])
            n = tuple(int(row[field]) for field in
                      ('turns', 'elapsed_ns', 'cpu_a_ns', 'cpu_b_ns', 'waits_a', 'waits_b',
                       'wakes_a', 'wakes_b'))
            if n[0] < 2 or n[0] % 2:
                raise ValueError(('bad work count', key, index))
            data = timings(struct.pack('<8Q', *n), n[0] // 2)
            block = runs[key][index[0]]
            if index[1] in block:
                raise ValueError(('duplicate position', key, index))
            block[index[1]] = row['ver'], data
    if not runs:
        raise ValueError('no measurements')
    return runs


def compare(blocks, control, before, after):
    samples = []
    if set(blocks) != set(range(1, len(blocks) + 1)):
        raise ValueError('missing pairs')
    for block in blocks.values():
        if set(block) != set(range(1, len(block) + 1)):
            raise ValueError('missing positions')
        if control:
            if len(block) != 2 or block[1][0] != block[2][0]:
                raise ValueError('invalid same-version control')
            a, b = block[1][1], block[2][1]
        else:
            versions = dict(block.values())
            if len(versions) != len(block):
                raise ValueError('duplicate kernel')
            a, b = versions[before], versions[after]
        if a['turns'] != b['turns']:
            raise ValueError('different completed work')
        samples.append((a, b))
    pct = [100 * (b['elapsed_ns'] / a['elapsed_ns'] - 1) for a, b in samples]
    output = []
    for group in zip(*samples):
        output.extend((median(s['ns_per_turn'] for s in group),
                       median(sum(s['waits']) for s in group),
                       median(sum(s['thread_ns']) / s['turns'] for s in group)))
    return [len(samples), *output, median(pct), sum(p > 0 for p in pct)]


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument('csv', type=Path)
    parser.add_argument('--run', required=True, help='experiment identifier in the input file')
    parser.add_argument('--before', default='r1f')
    parser.add_argument('--after', required=True)
    args = parser.parse_args()
    groups = measurements(args.csv)
    jobs = sorted(key for key in groups if key[0] == args.run and key[-1] == 'kernel')
    if not jobs:
        parser.error('missing experiment')
    print('backend case group pairs before_ns waits thread_ns after_ns waits thread_ns delta% slower')
    for run, backend, case, _ in jobs:
        for kind in ('control', 'kernel'):
            blocks = groups[run, backend, case, kind]
            if not blocks:
                raise ValueError(('missing group', run, backend, case, kind))
            stats = compare(blocks, kind == 'control', args.before, args.after)
            print(backend, case, kind, *(round(value, 2) for value in stats))


if __name__ == '__main__':
    main()
