#!/usr/bin/env python3
# SPDX-License-Identifier: GPL-3.0-or-later
"""Summarize interleaved KVM or WHPX launcher output. Percentiles are over batches."""
import argparse
from pathlib import Path
import re
from math import ceil
from statistics import median


def runs(text):
    records = re.findall(r'(?m)^(negative|bad|guest|simd)(?:\.ram)?\n(?:INTERRUPTED [^\n]*\n)?SPAN (\d+) (\d+) (\d+)\n((?:ROW [0-9 ]+\n)+)'
                         r'(?:WHvRunVirtualProcessor=1 reason=2 rip=0x[0-9a-f]+\n)?'
                         r'(?:port=0xf4|KVM_RUN=1 exit=OUT) result=(0x[0-9a-f]+)', text)
    order = '-ABBAABBAAB'
    if len(records) != len(order):
        raise ValueError('expected one negative control and ten interleaved runs')
    for name, (label, ns, host, guest, rows, status) in zip(order, records):
        if {'negative': '-', 'bad': '-', 'guest': 'A', 'simd': 'B'}[label] != name:
            raise ValueError(f'wrong run order at {label}')
        if status != ('0xbad1' if name == '-' else '0x4d340001'):
            raise ValueError(f'unexpected result for {name}: {status}')
        if name == '-':
            continue
        ratio = int(guest) / int(host)
        if not 0.9 < ratio <= 1.01:
            raise ValueError(f'check guest/host TSC ratio {ratio}')
        samples = [list(map(int, line.split()[1:])) for line in rows.splitlines()]
        if len(samples) != 101 or any(len(row) != 3 for row in samples):
            raise ValueError('incomplete timing record')
        scale = int(ns) / int(host) / 4096
        yield name, ratio, [[(x - row[0]) * scale for x in row[1:]] for row in samples[1:]]


def summary(values):
    ordered = sorted(values)
    return ' '.join(f'{x:.2f}' for x in (
        median(ordered), ordered[ceil(len(ordered)*0.95)-1],
        ordered[ceil(len(ordered)*0.99)-1], max(ordered)))


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument('log', type=Path, nargs='+')
    for path in parser.parse_args().log:
        print(path, 'guest/host TSC, null (median p95 p99 max), gettid (same), ns')
        grouped = {'A': [], 'B': []}
        for name, ratio, rows in runs(path.read_text()):
            grouped[name].append(rows)
            print(name, f'{ratio:.4f}', *(summary(col) for col in zip(*rows)))
        for name, batches in grouped.items():
            print(name, 'run medians', *(summary([median(row[i] for row in batch)
                                                  for batch in batches]) for i in (0, 1)))
            print(name, 'pooled', *(summary(col) for col in zip(*sum(batches, []))))


if __name__ == '__main__':
    main()
