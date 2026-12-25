#!/usr/bin/env python3
# SPDX-License-Identifier: GPL-3.0-or-later
"""Join an opt-in WHPX PC trace with Firefox scroll windows in wall-clock ms."""
import argparse
import csv
import hashlib
import json
import struct
from collections import Counter
from pathlib import Path
from session_firefox_report import text_lookup


# WHV_INTERNAL_ACTIVITY_REGISTER in WinHvPlatformDefs.h. A halted vCPU
# can retain a kernel RIP just past HLT even in an unsymbolized idle stub.
WHPX_SUSPENDED = 0b111  # StartupSuspend, HaltSuspend, IdleSuspend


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
            idle = int(activity) & WHPX_SUSPENDED or symbol == 'main::time::sleep'
            kind = 'I' if idle else 'K' if int(pc, 16) else 'U'
            # A delayed first cancellation has no measured previous interval.
            delta = entries - count - 1 if count else 0
            samples.append((stamp / 1000, cpu, kind, symbol, pc, delta))
    if set(last) != set(range(cpus)):
        raise ValueError('incomplete CPU set')
    return sorted(samples)


def read_services(path, cpus, trace=None):
    """Every WHvRun return before termination is a cancellation or one service."""
    records = struct.Struct('<QQIIHHI')
    output = []
    last = {}
    cancellations = [set() for _ in range(cpus)]
    if trace:
        with trace.open(newline='') as stream:
            for _, cpu, _, _, entry in csv.reader(stream):
                if int(cpu) not in range(cpus):
                    raise ValueError('unexpected trace cpu')
                cancellations[int(cpu)].add(int(entry))
    data = path.read_bytes()
    if len(data) % records.size:
        raise ValueError('truncated service block')
    for begin, end, cpu, entry, port, action, op in records.iter_unpack(data):
        previous, count = last.get(cpu, (0, 0))
        if cpu not in range(cpus) or begin < previous or end < begin or entry <= count:
            raise ValueError('invalid service record')
        cancelled = cancellations[cpu]
        while count + 1 in cancelled:
            count += 1
            cancelled.remove(count)
        if entry != count + 1:
            raise ValueError('missing or duplicate monitor return')
        last[cpu] = end, entry
        output.append((begin, end, cpu, port, action, op))
    for cpu, remaining in enumerate(cancellations):
        first = last.get(cpu, (0, 0))[1] + 1
        if remaining and (min(remaining) != first or max(remaining) != first + len(remaining) - 1):
            raise ValueError('unmatched cancellation records')
    return sorted(output)


def service_window(events, start_ms, end_ms):
    """Report clipped occupied vCPU time and elapsed union in 100 ns ticks."""
    start, end = round(start_ms * 10000), round(end_ms * 10000)
    cursor = start
    union = occupied = longest = 0
    counts, cost = Counter(), Counter()
    for a, b, _, port, action, op in events:
        if a >= end:
            break
        if b <= start and a < start:
            continue
        dma = '+dma' if action & 0x8000 else ''
        key = f'{port:02x}/{action & 0x7fff}{dma}/{op}'
        if a >= start:
            counts[key] += 1
        left, right = max(a, start), min(b, end)
        duration = right - left
        cost[key] += duration
        occupied += duration
        longest = max(longest, duration)
        union += max(0, right - max(cursor, left))
        cursor = max(cursor, right)
    return dict(started=counts, by_op_ticks=cost, occupied_ticks=occupied,
                union_ticks=union, longest_ticks=longest)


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
                returns_since_previous_sample=sum(r[5] for r in rows),
                kernel_active_pct=round(kinds['K'] * 100 / active, 2) if active else None,
                areas=attribution(kernel), kernel_symbols=dict(kernel.most_common()),
                kernel_pcs=places.most_common(30))


def report(data, samples, cpus, pre_ms=0, services=None):
    if not data['valid'] or data['hidden']:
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
        if services is not None:
            result['services'] = service_window(services, origin + start, origin + end)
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
    if 'images_per_s' in data:
        # Each phase is a separate replay. All completion stamps are relative
        # to its own start. The first wave can dominate a local HTTP batch.
        last = 0
        for index, batch in enumerate([data, *data.get('replays', [])]):
            if not batch['valid'] or batch['hidden'] or batch['origin'] != origin:
                raise ValueError('invalid replay or different time origin')
            for key in ('direct', 'fetch_batch', 'blob_decode'):
                phase = batch[key]
                start = phase['start']
                done = phase['completed']
                times = [t for _, t in done]
                if (start < last or sorted(i for i, _ in done) != list(range(112))
                        or times != sorted(times) or times[0] < 0 or not times[-1] > 0):
                    raise ValueError(f'incomplete or unordered PNG batch {key}')
                last = start + times[-1]
                key = f'replay{index}_{key}' if index else key
                window(key, start, last)
                phases[key]['first_ms'] = times[0]
                phases[key]['remaining_ms'] = times[-1] - times[0]
        return phases
    if len(data.get('passes', [])) != 2:
        raise ValueError('expected a two-pass page or PNG batch')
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
    parser.add_argument('--services', type=Path, help='matching TRAMES_WHPX_SERVICE_FILE')
    parser.add_argument('--pre-ms', type=int, default=0,
                        help='additional interval before page timeOrigin, in ms')
    args = parser.parse_args()
    if args.pre_ms < 0 or args.cpus < 1:
        parser.error('expected nonnegative pre-ms and at least one CPU')
    samples = read_samples(args.trace, text_lookup(args.kernel, args.nm), args.cpus)
    services = read_services(args.services, args.cpus, args.trace) if args.services else None
    digests = {p.name: hashlib.sha256(p.read_bytes()).hexdigest()
               for p in [args.kernel, args.trace, args.services, *args.pages] if p}
    print(json.dumps(dict(sha256=digests, pages={
        p.stem: report(json.loads(p.read_text()), samples, args.cpus, args.pre_ms, services)
        for p in args.pages
    }), indent=2))
