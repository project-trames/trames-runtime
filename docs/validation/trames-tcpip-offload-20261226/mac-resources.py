#!/usr/bin/env python3
# SPDX-License-Identifier: GPL-3.0-or-later
"""Measure the whole macOS benchmark process with /usr/bin/time -l."""
import argparse
import csv
import os
from pathlib import Path
import re
import subprocess
import sys

CASES = ('udp:rtt:1:64', 'tcp:rtt:1:64', 'tcp:bulk:1', 'tcp:bulk:8')
COUNTERS = ('instructions retired', 'cycles elapsed', 'maximum resident set size', 'peak memory footprint')


def measure(program, case):
    cmd = ['/usr/bin/time', '-l', program.resolve(), '1', '1.0', '100000', 'internal_ethernet:' + case]
    result = subprocess.run(cmd, env=dict(os.environ, LC_ALL='C'), text=True, capture_output=True,
                            timeout=90, check=True)
    row, = csv.DictReader(result.stdout.splitlines())
    if row['status'] != 'ok' or row['received_bytes'] != row['sent_bytes']:
        raise ValueError(f'incomplete transfer in {case}')
    if row['test'] == 'bulk':
        units = int(row['received_bytes']) / (1 << 20)
    else:
        units = int(row['received_units']) // 2
    counts = dict((key, int(n)) for n, key in re.findall(r'^ *([0-9]+) +([a-z ]+)$', result.stderr, re.M))
    cpu = re.search(r'([0-9.]+) user\s+([0-9.]+) sys', result.stderr)
    if not cpu or not all(counts.get(k) for k in COUNTERS):
        raise ValueError(f'incomplete process statistics from /usr/bin/time -l\n{result.stderr}')
    return [units, round(sum(map(float, cpu.groups())), 3), *(counts[k] for k in COUNTERS),
            row['p50_us'], row['p99_us'], row['seconds']]


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument('system', type=Path)
    parser.add_argument('bomalloc', type=Path)
    parser.add_argument('--rounds', type=int, default=8)
    args = parser.parse_args()
    if sys.platform != 'darwin' or args.rounds <= 0:
        parser.error('requires macOS and a positive number of rounds')
    out = csv.writer(sys.stdout, lineterminator='\n')
    out.writerow(['round', 'build', 'case', 'units', 'cpu_s', 'instructions', 'cycles',
                  'max_rss_bytes', 'peak_footprint_bytes', 'rtt_p50_us', 'rtt_p99_us', 'seconds'])
    pair = [('system', args.system), ('bomalloc', args.bomalloc)]
    for i in range(args.rounds):
        print('round', i, file=sys.stderr)
        for case in CASES:
            for name, binary in pair if i % 4 in (0, 3) else reversed(pair):
                out.writerow([i, name, case, *measure(binary, case)])
                sys.stdout.flush()


if __name__ == '__main__':
    main()
