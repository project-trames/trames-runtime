#!/usr/bin/env python3
# SPDX-License-Identifier: GPL-3.0-or-later
"""Interleave two or three uninstrumented builds of the same Ethernet fixture."""
import argparse
import csv
import math
from pathlib import Path
import subprocess
import sys

# Each build occupies each position twice. Reverse adjacent trials as well.
ORDERS = ('012', '210', '120', '021', '201', '102')
PATHS = ('internal_ethernet', 'internal_unix_link', 'cross_process_wire')
CASES = ('udp:bulk:1:64', 'udp:rtt:1:64', 'tcp:rtt:1:64', 'tcp:bulk:1', 'tcp:bulk:4')


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument('programs', type=Path, nargs='+', metavar='binary')
    parser.add_argument('--labels', nargs='+', help='one distinct label per binary')
    parser.add_argument('--rounds', type=int, default=6)
    parser.add_argument('--seconds', type=float, default=0.6)
    parser.add_argument('--iterations', type=int, default=5000)
    parser.add_argument('--rtt-only', action='store_true', help='repeat both 64 B latency tests only')
    parser.add_argument('--paths', choices=PATHS, nargs='+', default=PATHS)
    args = parser.parse_args()
    if min(args.rounds, args.iterations) < 1 or not (math.isfinite(args.seconds) and args.seconds > 0):
        parser.error('positive durations and counts required')
    count = len(args.programs)
    if count not in (2, 3):
        parser.error('expected two or three binaries')
    if not args.labels:
        args.labels = ['smoltcp', 'base', 'candidate'][-count:]
    if len(args.labels) != count or len(set(args.labels)) != count:
        parser.error('one distinct label per binary required')
    orders = ORDERS if count == 3 else ('01', '10', '10', '01')
    out = csv.writer(sys.stdout, lineterminator='\n')
    header = None
    failed = False
    for i in range(args.rounds):
        for path in args.paths:
            print(f'round {i} {path}', file=sys.stderr, flush=True)
            for case in CASES + (('tcp:bulk:8',) if path == PATHS[0] else ()):
                if args.rtt_only and ':rtt:' not in case:
                    continue
                key = f'{path}:{case}'
                for j in orders[i % len(orders)]:
                    name = args.labels[int(j)]
                    cmd = [args.programs[int(j)].resolve(), '1', str(args.seconds), str(args.iterations), key]
                    p = subprocess.run(cmd, capture_output=True, text=True, timeout=120)
                    if p.returncode:
                        print(name, key, p.stderr[-1200:], file=sys.stderr)
                        failed = True
                    rows = list(csv.reader(p.stdout.splitlines()))
                    if len(rows) != 2:
                        raise RuntimeError((name, key, p.stdout[-500:], p.stderr[-500:]))
                    fields, row = rows
                    if header is None:
                        header = fields
                        out.writerow(['round', 'build', *fields])
                    actual = ':'.join([*row[:3], row[4]])
                    if fields != header or key not in (actual, actual + ':' + row[3]):
                        raise RuntimeError((name, key, row))
                    out.writerow([i, name, *row])
                    sys.stdout.flush()
                    failed |= row[-1] != 'ok'
    return int(failed)


if __name__ == '__main__':
    sys.exit(main())
