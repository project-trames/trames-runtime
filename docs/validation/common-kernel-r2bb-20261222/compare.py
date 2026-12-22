#!/usr/bin/env python3
# SPDX-License-Identifier: GPL-3.0-or-later
"""Check ordered input pairs and recompute per-operation medians."""
import argparse
import csv
import statistics
from collections import defaultdict
from pathlib import Path

HERE = Path(__file__).resolve().parent


def read(name):
    with (HERE / name).open(encoding='utf-8', newline='') as stream:
        yield from csv.DictReader(stream)


def require(ok, key):
    if not ok:
        raise ValueError(key)


def median(values):
    return statistics.median(values)


def compare(args):
    manifest = {r['input']: r['sha256'] for r in read('inputs.csv')}
    runs = defaultdict(dict)
    repetition = defaultdict(set)
    for r in read('timings.csv'):
        if args.series and r['series'] not in args.series:
            continue
        if args.backend and r['backend'] not in args.backend:
            continue
        if r['profile'] != args.profile:
            continue
        k = (r['series'], r['backend'], r['input'], int(r['cpus']))
        i = int(r['rep'])
        slot = int(r['slot'])
        require((i, slot) not in runs[k] and k[2] in manifest, (k, i, slot))
        if k[2].startswith('case-'):
            _, op, n, fds, maps = k[2].split('-')
            require(int(op) in range(6) and (fds, maps) == (r['fds'], r['maps']), k)
            if r['status'] == 'ok':
                require(n == r['rounds'], k)
        elif r['status'] == 'ok':
            require(int(r['rounds']) == 8192, k)
            for prefix in ('wait', 'wake'):
                require(sum(int(r[prefix+'_'+s]) for s in 'ab') <= 8193, k)
        runs[k][i, slot] = r
        repetition[k[:2]].add(i)

    require(runs, 'no matching rows')
    if args.profile == 'alloc':
        allocations(runs)
        return
    print('series backend input cpus pairs failures old_ns new_ns median_pair_pct '
          'slower old_wait new_wait')
    for k, results in runs.items():
        native = k[1] == 'native'
        noise = args.profile == 'noise'
        series = repetition[k[:2]]
        slots = [0] if native and not noise else [0, 1]
        require(series == set(range(len(series))), k)
        require(set(results) == {(i, j) for i in series for j in slots}, k)
        old, new, changes, waits0, waits1 = [], [], [], [], []
        failed = 0
        for i in sorted(series):
            pair = [results[i, j] for j in slots]
            sides = ['native'] * len(pair) if native else (
                ['new', 'new'] if noise else ['base', 'new'][::1 if i % 2 == 0 else -1])
            require([item['side'] for item in pair] == sides, (k, i))
            if any(item['status'] != 'ok' for item in pair):
                failed += 1
                continue
            if not native and not noise and i % 2:
                pair.reverse()
            a, b = pair[0], pair[-1]
            require(a['rounds'] == b['rounds'], (k, i))
            x, y = [int(row[args.metric]) / int(row['rounds']) for row in (a, b)]
            old.append(x)
            new.append(y)
            if x:
                changes.append(100*(y/x-1))
            if a['wait_a']:
                for target, row in ((waits0, a), (waits1, b)):
                    target.append(int(row['wait_a']) + int(row['wait_b']))
        def mid(values):
            return f'{median(values):.2f}' if values else '-'
        print(*k, len(new), failed, mid(old) if len(slots) == 2 else '-', mid(new),
              mid(changes) if len(slots) == 2 else '-',
              sum(y > x for x, y in zip(old, new)) if len(slots) == 2 else '-',
              mid(waits0) if len(slots) == 2 else '-', mid(waits1))


def allocations(runs):
    print('series backend case side repetitions n median_alloc_per_call median_bytes_per_call')
    grouped = defaultdict(dict)
    for key, items in runs.items():
        for (i, slot), r in items.items():
            side = r['side']
            require(side == ('base' if (slot+i) % 2 == 0 else 'new'), (key, i))
            require(r['status'] == 'ok', (key, i))
            k = (*key[:2], r['case'], side)
            pair = i, int(r['rounds'])
            require(pair not in grouped[k], (k, pair))
            grouped[k][pair] = r
    for k, rows in grouped.items():
        reps = sorted({i for i, n in rows})
        for n in (256, 1024):
            values = [median((int(rows[i, n][metric]) - int(rows[i, 0][metric]))/n
                             for i in reps) for metric in ('alloc', 'bytes')]
            print(*k, len(reps), n, *[f'{x:.4f}' for x in values])


def scheduler(args):
    by_case = defaultdict(lambda: defaultdict(list))
    for r in read('scheduler.csv'):
        if not args.series or r['series'] in args.series:
            by_case[r['series'], r['case']][int(r['rep'])].append(r)
    require(by_case, 'no matching diagnostic series')
    keys = 'ns waits control queue polls ipi control_ns poll_ns'.split()
    print('series case reps', *keys)
    for (v, name), runs in by_case.items():
        data = defaultdict(list)
        for i, cpus in runs.items():
            key = v, name, i
            require(sorted(int(r['cpu']) for r in cpus) == list(range(4)), key)
            def one(field):
                val, = {int(r[field]) for r in cpus}
                return val
            def total(field):
                return sum(int(r[field]) for r in cpus)
            data['ns'].append(one('wall_ns') / one('turns'))
            data['waits'].append(one('waits'))
            for field in ('control', 'queue', 'polls', 'ipi'):
                data[field].append(total(field))
            for field in ('control', 'poll'):
                data[field+'_ns'].append(total(field+'_ticks')*1e9 / one('hz') / one('turns'))
        print(v, name, len(runs), *(f'{median(data[k]):.2f}' for k in keys))


if __name__ == '__main__':
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument('profile', choices=['noise', 'cost', 'hand', 'scale', 'alloc', 'scheduler'])
    parser.add_argument('--series', nargs='+')
    parser.add_argument('--backend', nargs='+')
    parser.add_argument('--metric', choices=['wall_ns', 'cpu_ns'], default='wall_ns')
    options = parser.parse_args()
    (scheduler if options.profile == 'scheduler' else compare)(options)
