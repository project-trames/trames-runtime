#!/usr/bin/env python3
# SPDX-License-Identifier: GPL-3.0-or-later
"""Join an opt-in WHPX PC trace with Firefox scroll windows in wall-clock ms."""
import argparse
import csv
import hashlib
import json
from collections import Counter
from pathlib import Path
from session_firefox_report import text_lookup


def read_samples(path, lookup, cpus):
    last = {}
    samples = []
    with path.open(newline='') as stream:
        for stamp, cpu, pc, activity, entries in csv.reader(stream):
            stamp, cpu, entries = int(stamp), int(cpu), int(entries)
            if cpu not in range(cpus):
                raise ValueError(f'unexpected cpu {cpu}')
            previous, count = last.get(cpu, (0, 0))
            if stamp < previous or entries <= count:
                raise ValueError('inconsistent sample order')
            last[cpu] = stamp, entries
            symbol = lookup(int(pc, 16))
            idle = int(activity) & 1 or symbol == 'main::time::sleep'
            kind = 'I' if idle else 'K' if int(pc, 16) else 'U'
            samples.append((stamp / 1000, cpu, kind, symbol, pc))
    if set(last) != set(range(cpus)):
        raise ValueError('incomplete CPU set')
    return sorted(samples)


def attribution(kernel):
    # Exclusive PC buckets only. Do not charge the generic interval tree
    # to mapping preparation without a stack or an independent counter.
    def count(prefix):
        return sum(n for name, n in kernel.items() if name.startswith(prefix))

    file_prefix = '<trames_vfs::mapped::FileMapping as trames_memory::backing::PageBacking>::parallel_'
    domains = sum(count(file_prefix + method) for method in
                  ('change_domain', 'metadata_domain', 'changes_since'))
    return dict(
        file_mapping=count('<trames_memory::providers::Providers>::changes') + domains,
        interval=count('<trames_shared::intervals::index::Ordered<u64, usize>>::get'),
        arena=sum(n for name, n in kernel.items() if 'main::session::arena::' in name),
        interrupt=count('<main::session::Events as trames_shared::embedding::resident::CpuEvents>::interrupt'),
        gpu=count('<trames_vulkan::transport::Packet>::transfer_dma'),
        disk=count('<main::session::disk::Board as trames_vfs::storage::provider::device::Channel>::exchange'),
    )


def summarize(rows, cpus):
    kinds = Counter(r[2] for r in rows)
    kernel = Counter(r[3] for r in rows if r[2] == 'K')
    places = Counter((r[3], r[4]) for r in rows if r[2] == 'K')
    active = kinds['U'] + kinds['K']
    return dict(counts=dict(kinds), by_cpu=[sum(r[1] == c for r in rows) for c in range(cpus)],
                kernel_active_pct=round(kinds['K'] * 100 / active, 2) if active else None,
                areas=attribution(kernel), kernel_symbols=dict(kernel.most_common()),
                kernel_pcs=places.most_common(30))


def report(data, samples, cpus, pre_ms=0):
    if not data['valid'] or data['hidden'] or len(data['passes']) != 2:
        raise ValueError('incomplete or hidden workload')
    origin = data['origin']
    phases = {}
    def window(key, start, end, frames=None):
        if not start < end or origin + start < samples[0][0] or origin + end > samples[-1][0]:
            raise ValueError(f'{key} outside trace')
        rows = [r for r in samples if start <= r[0] - origin < end]
        result = summarize(rows, cpus)
        if not all(result['by_cpu']):
            raise ValueError(f'{key} missing CPU samples')
        result.update(start_ms=start, end_ms=end, per_second=round(len(rows)*1000/(end-start), 2))
        if frames:
            # Each interval ends at that callback. A long gap includes the
            # work leading to it, not the following frame.
            slow = [(start+a, start+b) for a, b in zip([0]+frames, frames) if b-a > 300]
            result['long_gaps'] = slow
            result['in_long_gaps'] = summarize(
                [r for r in rows if any(a <= r[0] - origin < b for a,b in slow)], cpus)
        phases[key] = result
    if pre_ms:
        window('pre_origin', -pre_ms, 0)
    if data.get('decoded'):
        window('first_decode', 0, min(t for _, t in data['decoded']))
    window('before_scroll', 0, data['passes'][0]['start'])
    for i, p in enumerate(data['passes'], 1):
        window('scroll'+str(i), p['start'], p['start'] + p['frames'][-1], p['frames'])
    return phases


if __name__ == '__main__':
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument('kernel', type=Path)
    parser.add_argument('trace', type=Path)
    parser.add_argument('pages', type=Path, nargs='+')
    parser.add_argument('--nm', default='llvm-nm')
    parser.add_argument('--cpus', type=int, default=4)
    parser.add_argument('--pre-ms', type=int, default=0,
                        help='additional interval before page timeOrigin, in ms')
    args = parser.parse_args()
    if args.pre_ms < 0 or args.cpus < 1:
        parser.error('expected nonnegative pre-ms and at least one CPU')
    samples = read_samples(args.trace, text_lookup(args.kernel, args.nm), args.cpus)
    digests = {p.name: hashlib.sha256(p.read_bytes()).hexdigest()
               for p in [args.kernel, args.trace, *args.pages]}
    print(json.dumps(dict(sha256=digests, pages={
        p.stem: report(json.loads(p.read_text()), samples, args.cpus, args.pre_ms) for p in args.pages
    }), indent=2))
