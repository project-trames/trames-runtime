#!/usr/bin/env python3
# SPDX-License-Identifier: GPL-3.0-or-later
"""Summarize the checked-in samples or the CSV output of a new test."""
import argparse
from collections import defaultdict
import csv
from pathlib import Path
from statistics import median
import sys


def metrics(row):
    if 'peak_footprint_bytes' in row:
        units = float(row['units'])
        unit = 'echo' if ':rtt:' in row['case'] else 'MiB'
        yield 'cpu_us/' + unit, 1e6 * float(row['cpu_s']) / units
        yield 'instructions/' + unit, int(row['instructions']) / units
        yield 'cycles/' + unit, int(row['cycles']) / units
        yield 'max_rss_MiB', int(row['max_rss_bytes']) / (1 << 20)
        yield 'peak_footprint_MiB', int(row['peak_footprint_bytes']) / (1 << 20)
        if unit == 'echo':
            yield 'P50_us', float(row['rtt_p50_us'])
            yield 'P99_us', float(row['rtt_p99_us'])
    elif 'allocations' in row:
        yield 'allocations', int(row['allocations'])
        yield 'requested_bytes', int(row['requested_bytes'])
    elif 'gbps' in row:
        yield 'Gbps', 8 * int(row['bytes']) / float(row['seconds']) / 1e9
        if 'rx' in row:
            yield 'rx_frames', int(row['rx'])
            yield 'tx_frames', int(row['tx'])
    elif row['test'] == 'rtt':
        yield 'P50_us', float(row['p50_us'])
        yield 'P99_us', float(row['p99_us'])
    else:
        received = int(row['received_bytes'])
        yield 'MB/s', received / float(row['seconds']) / 1e6
        if row['protocol'] == 'udp':
            yield 'delivery_pct', 100 * received / int(row['sent_bytes'])


def paired(path, rows, out):
    """Compare the same case and round, giving both positions equal weight."""
    groups = defaultdict(lambda: defaultdict(dict))
    for r in rows:
        if r.get('status', 'ok') != 'ok' or r['build'] not in ('system', 'bomalloc'):
            raise ValueError(f'{path}: expected successful system and bomalloc trials')
        case = r.get('case') or '/'.join(r[k] for k in ('path', 'protocol', 'test', 'payload_bytes', 'flows'))
        for metric, value in metrics(r):
            by_build = groups[case, metric][r['round']]
            if r['build'] in by_build:
                raise ValueError(f'{path}: duplicate observation for {case}, {r["round"]}')
            by_build[r['build']] = value
    for (case, metric), rounds in groups.items():
        if any(len(pair) != 2 or pair['system'] <= 0 for pair in rounds.values()):
            raise ValueError(f'{path}: incomplete pair or invalid denominator for {case}')
        delta = [(p['bomalloc'] / p['system'] - 1) * 100 for p in rounds.values()]
        wins = sum(x > 0 if metric in ('MB/s', 'delivery_pct') else x < 0 for x in delta)
        out.writerow([path.name, case, metric, len(delta), f'{median(delta):+.3f}', wins])


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument('csv', nargs='*', type=Path)
    parser.add_argument('--paired', action='store_true', help='compare allocator trials within each round')
    args = parser.parse_args()
    out = csv.writer(sys.stdout, lineterminator='\n')
    if args.paired:
        out.writerow(['file', 'case', 'metric', 'pairs', 'median_change_pct', 'bomalloc_wins'])
        for path in args.csv or sorted(Path(__file__).parent.glob('allocator-*.csv')):
            with path.open(newline='') as f:
                paired(path, csv.DictReader(f), out)
        return 0
    out.writerow(['file', 'case', 'build', 'metric', 'samples', 'min', 'median', 'max'])
    failures = 0
    for path in args.csv or sorted(Path(__file__).parent.glob('*.csv')):
        values = defaultdict(list)
        with path.open(newline='') as f:
            for row in csv.DictReader(f):
                if row.get('status', 'ok') != 'ok':
                    print(path, row, file=sys.stderr)
                    failures += 1
                    continue
                labels = ('hypervisor', 'arch', 'cpus', 'memory_mib', 'case', 'streams',
                          'path', 'protocol', 'test', 'payload_bytes', 'flows')
                case = '/'.join(row[k] for k in labels if k in row) or 'udp/64'
                build = row.get('build', row.get('batch_kib', 'run'))
                for metric, value in metrics(row):
                    values[case, build, metric].append(value)
        for key, samples in values.items():
            out.writerow([path.name, *key, len(samples),
                          *(f'{fn(samples):.6f}' for fn in (min, median, max))])
    return int(failures != 0)


if __name__ == '__main__':
    sys.exit(main())
