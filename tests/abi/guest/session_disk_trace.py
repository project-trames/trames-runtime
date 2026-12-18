# SPDX-License-Identifier: GPL-3.0-or-later
"""Offline analysis of a stopped POSIX monitor built with SESSION_DISK_TRACE."""
from collections import Counter
import struct


def disk_phases(path, cpus, result):
    trace = result['phases']
    lo, hi = trace['start_ns']
    if hi < lo:
        raise ValueError('invalid host clock bracket')
    start = (lo+hi)//2
    frames = trace['frames']
    bounds = [0, start, start+frames[0]['end']*1000, start+frames[1]['end']*1000,
              start+round(result['milestones_s']['burst']*1e9),
              start+round(result['exec_exit_s']*1e9)]
    if any(a >= b for a, b in zip(bounds, bounds[1:])):
        raise ValueError('invalid workload intervals')

    record = struct.Struct('<4Q')
    capacity = 262144  # DISK_RECORDS in session_disk.h
    stride = 16 + capacity*record.size
    if cpus < 1 or path.stat().st_size != cpus*stride:
        raise ValueError('wrong disk trace size')
    events = []
    with path.open('rb') as f:
        for cpu in range(cpus):
            f.seek(cpu*stride)
            count, dropped = struct.unpack('<QQ', f.read(16))
            if count > capacity or dropped:
                raise ValueError('disk trace overflow')
            last = 0
            for a, b, op, n in record.iter_unpack(f.read(count*record.size)):
                if not last <= a <= b or a == 0:
                    raise ValueError('invalid disk service interval')
                last = b
                events.append((a, b, op, n))
    events.sort()
    if not any(start <= a < bounds[-1] for a, *_ in events):
        raise ValueError('no disk calls in workload')
    report = dict(clock_bracket_ns=hi-lo, total_calls=len(events))
    names = ('pre_exec', 'greeting', 'new_session', 'interaction', 'exit')
    for name, begin, end in zip(names, bounds, bounds[1:]):
        until, occupied, service = begin, 0, 0
        calls, requested, by_op, page_calls = Counter(), Counter(), Counter(), Counter()
        for a, b, op, n in events:
            if a >= end:
                break
            if b < begin:
                continue
            if a >= begin:
                calls[op] += 1
                requested[op] += n
                if n == 4096:
                    page_calls[op] += 1
            # Clip overlapping requests to the interval. Service time adds
            # lanes, occupied time counts simultaneous calls only once.
            a, b = max(begin, a), min(end, b)
            service += b-a
            by_op[op] += b-a
            occupied += max(0, b-max(until, a))
            until = max(until, b)
        report[name] = dict(calls=calls, requested=requested, requests_4096=page_calls,
                            service_by_op_ms={op: ns/1e6 for op, ns in by_op.most_common()},
                            service_ms=service/1e6, occupied_ms=occupied/1e6)
    return report
