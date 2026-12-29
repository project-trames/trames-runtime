#!/usr/bin/env python3
# SPDX-License-Identifier: GPL-3.0-or-later
"""Run matched, rotating Guest UDP samples. Keep the monitor logs for review."""
import argparse
import csv
import os
from pathlib import Path
import statistics
import subprocess
import sys

SCRIPT = Path(__file__).with_name('run.py')
VERSIONS = ('previous', 'single', 'multi')
METRICS = ('pps', 'mbps', 'cpu_us', 'lost', 'reordered', 'tcp_p99_us', 'dns_p99_us', 'media_p99_us')


def fields(line):
    return dict(pair.split('=', 1) for pair in line.split() if '=' in pair)


def collect(output, version, width):
    rows = [fields(line) for line in output.splitlines()]
    base, = [row for row in rows if 'pps' in row]
    cli, = [row for row in rows if 'cli_cpu_s' in row]
    pairs = [row for row in rows if 'pair' in row]
    groups = [row for row in rows if 'uso' in row]
    if version != 'previous':
        assert len(pairs) == len(groups) == width
        assert all(int(q['pairs']) == width for q in pairs)
        assert all(int(q['uso']) == 1 for q in groups)
    assert int(base['min']) > 0
    assert int(base['sent']) == int(base['lost']) + int(base['received'])
    result = {**base, **cli}
    result['cpu_us'] = round(float(cli['cli_cpu_s']) * 1e6 / int(base['received']), 4)
    for name in ('dns', 'tcp', 'media'):
        samples = next((row for row in rows if row.get('probe') == name), {})
        for key in ('replies', 'lost', 'p50_us', 'p95_us', 'p99_us', 'max_us'):
            result[f'{name}_{key}'] = samples.get(key, '')
    for name in ('tx_batches', 'rx_batches', 'tx_datagrams', 'rx_datagrams'):
        result[name] = sum(int(q[name]) for q in groups) if groups else ''
    for name in ('rx', 'tx', 'direct', 'no_buffer'):
        result[name] = sum(int(q[name]) for q in pairs) if pairs else ''
    result['tx_by_pair'] = ' '.join(q['tx'] for q in pairs)
    result['rx_by_pair'] = ' '.join(q['rx'] for q in pairs)
    return result


def main():
    parser = argparse.ArgumentParser()
    parser.add_argument('previous', type=Path)
    parser.add_argument('current', type=Path)
    parser.add_argument('work', type=Path)
    parser.add_argument('--rounds', type=int, default=3)
    parser.add_argument('--ms', type=int, default=2200)
    parser.add_argument('--collect', action='store_true')
    parser.add_argument('--quick', action='store_true')
    args = parser.parse_args()
    args.work.mkdir(parents=True, exist_ok=True)
    cases = [(4, 1, 64, False), (4, 8, 64, True), (6, 8, 1200, True)]
    modes = ['plain', 'mmsg', 'gso']
    if args.quick:
        cases = cases[1:]
        modes = modes[1:]
    writer = None
    data = []
    for sample in range(args.rounds):
        for family, flows, size, mixed in cases:
            for mode in modes:
                for offset in range(len(VERSIONS)):
                    version = VERSIONS[(offset + sample) % len(VERSIONS)]
                    width = {'previous': 0, 'single': 1, 'multi': 8}[version]
                    name = f'{sample}-{family}-{flows}-{size}-{mode}-{version}'
                    logfile = args.work / f'{name}.log'
                    if not args.collect:
                        env = os.environ.copy()
                        env.pop('TRAMES_TEST_NET_LEGACY_UDP', None)
                        env.pop('TRAMES_TEST_NET_PAIRS', None)
                        if width:
                            env['TRAMES_TEST_NET_PAIRS'] = str(width)
                        cli = args.current if width else args.previous
                        cmd = [sys.executable, '-B', str(SCRIPT), str(cli), '--families',
                               str(family), '--udp', mode, '--flows', str(flows),
                               '--size', str(size), '--ms', str(args.ms)]
                        if mixed:
                            cmd.append('--mixed')
                        print(name, file=sys.stderr, flush=True)
                        with logfile.open('x') as log:
                            subprocess.run(cmd, env=env, stdout=log, stderr=subprocess.STDOUT, check=True)
                    row = collect(logfile.read_text(), version, width)
                    record = dict(round=sample, family=family, version=version, mixed=int(mixed), **row)
                    if writer is None:
                        writer = csv.DictWriter(sys.stdout, list(record), lineterminator='\n')
                        writer.writeheader()
                    writer.writerow(record)
                    sys.stdout.flush()
                    data.append(record)
    print('family flows size mode version', *METRICS, file=sys.stderr)
    for family, flows, size, _ in cases:
        for mode in modes:
            for version in VERSIONS:
                matches = [r for r in data if r['family'] == family and int(r['flows']) == flows
                           and int(r['size']) == size and r['mode'] == mode and r['version'] == version]
                summary = [round(statistics.median(float(m[k]) for m in matches), 2)
                           if matches[0][k] else '-' for k in METRICS]
                print(family, flows, size, mode, version, *summary, file=sys.stderr)


if __name__ == '__main__':
    main()
