#!/usr/bin/env python3
# SPDX-License-Identifier: GPL-3.0-or-later
"""Rotate the private Guest queue width on a fixed 8-vCPU product VM."""
import argparse
import csv
import json
import math
import os
from pathlib import Path
import statistics
import subprocess
import sys

BENCH = Path(__file__).resolve().parents[3] / 'tests/abi/guest/session_net_bench.py'
WIDTHS = (0, 1, 2, 4, 8)  # 0 denotes the earlier, single-pair binary
STREAMS = (1, 2, 4, 8)
CASES = ('host-reverse', 'host')
FIELDS = ('round', 'version', 'pairs', 'case', 'streams', 'bytes', 'seconds', 'gbps',
          'cpu_s', 'cpu_s_per_gb', 'echo_n', 'p50_us', 'p95_us', 'p99_us', 'max_us',
          'rx', 'tx', 'inline_tx', 'rx_full', 'rx_gso', 'tx_gso', 'bulk_pairs',
          'gso_bytes_per_pair', 'received_bytes_per_stream')


def measure(args, sample, width):
    directory = args.work / f'{sample}-{width}'
    if args.collect:
        return collect(directory, sample, width, args.seconds)
    directory.mkdir(parents=True)
    env = os.environ.copy()
    env.pop('TRAMES_TEST_NET_PAIRS', None)
    if width:
        env['TRAMES_TEST_NET_PAIRS'] = str(width)
    cmd = [sys.executable, '-B', str(BENCH), str(args.current if width else args.previous),
           '--environment', args.environment, '--host-iperf', str(args.host_iperf),
           '--cpus', '8', '--memory-mib', '1024', '--samples', '1', '--seconds', str(args.seconds),
           '--cases', *CASES, '--streams', *map(str, STREAMS), '--probe', '--raw', str(directory)]
    print('round', sample, 'width', width or 'baseline', file=sys.stderr, flush=True)
    with (directory / 'monitor.log').open('w') as log:
        result = subprocess.run(cmd, env=env, stdout=subprocess.PIPE, stderr=log, text=True)
    (directory / 'throughput.csv').write_text(result.stdout)
    result.check_returncode()
    return collect(directory, sample, width, args.seconds)


def collect(directory, sample, width, seconds):
    with (directory / 'throughput.csv').open() as f:
        rows = list(csv.DictReader(f))
    if [(r['case'], int(r['streams'])) for r in rows] != [(c, s) for c in CASES for s in STREAMS]:
        raise RuntimeError(f'incomplete run in {directory}')
    for row in rows:
        case, streams = row['case'], row['streams']
        path = directory / f'{case}-{streams}-0.json'
        raw = json.loads(path.read_text())
        received = int(row['bytes'])
        flow_bytes = [s['receiver']['bytes'] for s in raw['end']['streams']]
        if (row['status'] != 'ok' or abs(float(row['seconds']) - seconds) > 1
                or len(flow_bytes) != int(streams) or sum(flow_bytes) != received
                or min(flow_bytes) <= 0):
            raise RuntimeError(f'check duration, per-stream delivery and status in {path}')
        cpu = raw['cli_cpu_seconds']
        echo = sorted(raw['echo_us'])
        percentiles = [round(echo[math.ceil(p * len(echo)) - 1], 1) for p in (.5, .95, .99, 1)]
        counters = [''] * 8
        if width:
            queues = raw['ethernet_queues']
            if [(q['pair'], q['pairs'], q['gso']) for q in queues] != [(i, width, 1) for i in range(width)]:
                raise RuntimeError(f'wrong grant or GSO negotiation in {path}')
            if any(q['refill'] != 1 for q in queues):
                raise RuntimeError(f'RX refill notifications disabled in {path}')
            key = 'rx_bytes' if case == 'host-reverse' else 'tx_bytes'
            payloads = [q[key] for q in queues]
            counters = [sum(q[k] for q in queues) for k in
                        ('rx', 'tx', 'direct', 'no_buffer', 'rx_batches', 'tx_batches')]
            counters += [sum(n >= 1 << 20 for n in payloads), ' '.join(map(str, payloads))]
        yield [sample, '0.15' if width else '0.14', width or 1, case, streams,
               received, row['seconds'], row['gbps'], round(cpu, 6), round(cpu * 1e9 / received, 6),
               len(echo), *percentiles, *counters, ' '.join(map(str, flow_bytes))]


def summarize(path):
    with path.open() as f:
        data = list(csv.DictReader(f))
    writer = csv.writer(sys.stdout, lineterminator='\n')
    columns = ['gbps', 'cpu_s_per_gb', 'p50_us', 'p99_us']
    writer.writerow(['case', 'streams', 'version', 'pairs', 'n', *columns])
    for case in CASES:
        for streams in STREAMS:
            for width in WIDTHS:
                version = '0.15' if width else '0.14'
                group = [r for r in data if r['version'] == version and int(r['pairs']) == (width or 1)
                         and r['case'] == case and int(r['streams']) == streams]
                writer.writerow([case, streams, version, width or 1, len(group),
                                 *(round(statistics.median(float(r[k]) for r in group), 3) for k in columns)])


def write_samples(args, f):
    writer = csv.writer(f, lineterminator='\n')
    writer.writerow(FIELDS)
    for sample in range(args.samples):
        start = (3 * sample) % len(WIDTHS)
        for width in WIDTHS[start:] + WIDTHS[:start]:
            writer.writerows(measure(args, sample, width))
            f.flush()


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument('--summary', type=Path, help='compute medians from a saved CSV')
    parser.add_argument('--collect', action='store_true', help='rebuild sample CSV on stdout from an existing --work')
    parser.add_argument('--previous', type=Path, help='0.14 product runner')
    parser.add_argument('--current', type=Path, help='0.15 runner with SESSION_NET_STATS')
    parser.add_argument('--environment', default='bench', help='stopped Alpine environment with iperf3 and BusyBox')
    parser.add_argument('--host-iperf', type=Path)
    parser.add_argument('--work', type=Path, help='new directory for raw measurements')
    parser.add_argument('--samples', type=int, default=5)
    parser.add_argument('--seconds', type=int, default=3)
    args = parser.parse_args()
    if args.summary:
        return summarize(args.summary)
    if min(args.seconds, args.samples) < 1:
        parser.error('positive duration and sample count required')
    if not args.work:
        parser.error('provide a --work directory')
    if args.collect:
        return write_samples(args, sys.stdout)
    if not all((args.previous, args.current, args.host_iperf)):
        parser.error('provide --previous, --current and --host-iperf for a new run')
    args.work.mkdir(parents=True)
    path = args.work / 'samples.csv'
    with path.open('w', newline='') as f:
        write_samples(args, f)
    summarize(path)


if __name__ == '__main__':
    main()
