#!/usr/bin/env python3
# SPDX-License-Identifier: GPL-3.0-or-later
"""Measure Linux task operations and futex handoffs, including translation lifetime."""
import argparse
import hashlib
import json
from pathlib import Path
import re
import struct
import subprocess
import tempfile

from arm_session import pack
from arm_session_check import capture
from arm_session_smp import verify_cpus
from session_probes import build_probes
from session_writes import verify_monitor_returns


def configure(image, tag, *values):
    if image.count(tag) != 1:
        raise ValueError(('probe configuration', tag))
    payload = bytearray(image)
    struct.pack_into('<' + 'I' * len(values), payload, image.index(tag) + len(tag), *values)
    return bytes(payload)


STALE = {'replace': 0, 'readonly': 1, 'unmap': 2, 'none': 3, 'cow': 4}
SIGNALS = {'readonly', 'unmap', 'none'}
SILENT = {*STALE, 'sparse_cow'}
# session_handoff.c varies one input at a time along the path from a private
# thread word to separate address spaces. 'shared' is the older footprint test.
MODES = {'same': 0, 'shared': 0, 'cross': 0, 'fork': 1, 'mapped-private': 2,
         'mapped-shared': 3, 'clone-vm': 4, 'clone-mm': 5, 'anon-private': 6, 'anon-shared': 7}
SAME_MM = set(MODES) - {'fork', 'clone-mm'}


def cases(cpus):
    turns = [case for case in MODES if case != 'cross' or cpus > 1]
    return turns + list(STALE) + ['sparse_cow']


# Order matches the operation enum in session_task_cost.c. These are product
# runs, with one thread clock (the caller's) and a separate wall clock. A
# zero trip count includes all setup, warmup and exit for allocator controls.
TASKS = ('getpid', 'pread8', 'copy-zero', 'copy-one', 'pipe-ready', 'pipe-wait')


CLOCKS = ('cpu-sleep', 'cpu-absolute', 'cpu-virtual', 'cpu-prof', 'cpu-posix', 'cpu-limit')


def probes(directory, amd64, cpus, rounds, pages, *, task_cost=False, fds=0, maps=0,
           cpu_clocks=False):
    if cpu_clocks:
        binary, = build_probes(directory, amd64, ('session_cpu_clocks',), strip=True)
        for kind, case in enumerate(CLOCKS):
            yield case, configure(binary.read_bytes(), b'CpuClock', kind)
        return
    if task_cost:
        binary, = build_probes(directory, amd64, ('session_task_cost',), strip=True)
        image = binary.read_bytes()
        for op, case in enumerate(TASKS):
            yield case, configure(image, b'TaskCost', op, rounds, fds, maps)
        return
    turns, stale = build_probes(directory, amd64, ('session_handoff', 'session_stale'))
    for case in cases(cpus):
        if case == 'sparse_cow':
            private, = build_probes(directory, amd64, ('session_private',), strip=True)
            yield case, private.read_bytes()
        elif case in STALE:
            yield case, configure(stale.read_bytes(), b'MMretire', STALE[case])
        else:
            yield case, configure(turns.read_bytes(), b'MMswitch', rounds, case == 'cross',
                                  MODES[case], pages if case == 'shared' else 0)


def timings(out, rounds):
    count, elapsed, a, b, w0, w1, n0, n1 = struct.unpack('<8Q', out)
    # Successful waits/wakes can differ from the number of turns (a peer
    # may already be running or see the store before reaching FUTEX_WAIT).
    if count != 2 * rounds or not elapsed or w0 + w1 > count + 1 or n0 + n1 > count + 1:
        raise ValueError(('unexpected counters', count, elapsed, w0, w1, n0, n1))
    return dict(turns=count, elapsed_ns=elapsed, ns_per_turn=elapsed / count,
                thread_ns=[a, b], waits=[w0, w1], wakes=[n0, n1])


def output(case, status, out, err, rounds):
    if status != (139 if case in SIGNALS else 0) or err or (case in SILENT and out):
        raise ValueError((case, status, out[:80], err[:160]))
    if case in CLOCKS:
        if len(out) != 32:
            raise ValueError(('incomplete process clock report', len(out)))
        kind, before, target, after = struct.unpack('<4Q', out)
        expected = (before // 10**9 + 1) * 10**9 if case == 'cpu-limit' else before + 30_000_000
        if kind != CLOCKS.index(case) or target != expected or after < target:
            raise ValueError(('invalid process clock report', case, kind, before, target, after))
        return dict(before_ns=before, target_ns=target, after_ns=after)
    if case in TASKS:
        if len(out) != 32:
            raise ValueError(('incomplete task counters', len(out)))
        op, count, wall, cpu = struct.unpack('<4Q', out)
        if op != TASKS.index(case) or count != rounds or (count and not wall):
            raise ValueError(('unexpected task counters', case, op, count, rounds, wall))
        return dict(operations=count, elapsed_ns=wall, caller_ns=cpu)
    return {} if case in SILENT else timings(out, rounds)


def counters(header, name):
    line, = re.findall(rb'^' + name + rb' (.+)$', header, re.M)
    return {k.decode(): int(v) for k, v in re.findall(rb'(\w+)=(\d+)', line)}


def handoff_counters(header, cpus, waits):
    """Classify completion ownership, distinct from the number of CPU sleeps."""
    rows = re.findall(rb'^HANDOFF (\d+) (.+)$', header, re.M)
    if cpus < 2 or [int(i) for i, _ in rows] != list(range(cpus)):
        raise ValueError('missing handoff records')
    fields = ('mismatch inline running retiring returned locked selecting unlocking published').split()
    result = []
    total = 0
    for _, body in rows:
        pairs = re.findall(rb'(\w+)=(\d+)', body)
        if [key.decode() for key, _ in pairs] != fields:
            raise ValueError(('incomplete handoff counters', body))
        row = dict(zip(fields, (int(value) for _, value in pairs)))
        if not row['running'] <= row['retiring'] <= row['returned']:
            raise ValueError(('reversed observation order', row))
        total += row['inline'] + sum(row[k] for k in fields[4:])
        result.append(row)
    # The join on CHILD_CLEARTID may make one additional successful wait.
    if waits is not None and not waits <= total <= waits + 1:
        raise ValueError(('missing or duplicate futex winner', total, waits))
    return result


def idle_counters(header, cpus):
    rows = re.findall(rb'^IDLE (\d+) (.+)$', header, re.M)
    totals = re.findall(rb'^CPU (\d+) .* idle=(\d+)$', header, re.M)
    expected = list(range(cpus))
    if cpus < 2 or any([int(i) for i, _ in entries] != expected for entries in (rows, totals)):
        raise ValueError('missing idle records')
    fields = ('hz executor control resource queue executor_ticks control_ticks resource_ticks '
              'queue_ticks ready polls poll_ticks ipi merged').split()
    result = []
    for (_, body), (_, total) in zip(rows, totals):
        pairs = re.findall(rb'(\w+)=(\d+)', body)
        if [key.decode() for key, _ in pairs] != fields:
            raise ValueError(('incomplete idle counters', body))
        row = dict(zip(fields, (int(value) for _, value in pairs)))
        if (not row['hz'] or row['ready'] > row['queue']
                or sum(row[k] for k in fields[1:5]) != int(total)):
            raise ValueError(('unaccounted sleep', row, total))
        result.append(row)
    return result


def verify(data, case, cpus, rounds, *, baseline=False, product=False):
    if case in TASKS and not product:
        raise ValueError('task cost requires a product image')
    header, code, out, err = capture(data)
    # The HVF monitor only reports return counts on diagnostic images.
    # Its product output supplies the actual per-CPU records for SMP.
    hvf = header.startswith(b'HVF reason=')
    if hvf and product:
        if cpus > 1:
            verify_cpus(header, cpus, False)
        elif b'\nCPU ' in header:
            raise ValueError('unexpected SMP image')
    else:
        verify_monitor_returns(header, cpus)
    result = output(case, code, out, err, rounds)
    # The monitor accounts for the whole kernel heap, including the
    # shared set dirtied before the clock starts. Old captures omit RAM.
    if re.search(rb'^RAM ', header, re.M):
        ram = counters(header, b'RAM')
        if not {'bytes', 'heap', 'reserved', 'peak'} <= ram.keys():
            raise ValueError(('incomplete memory counters', ram))
        result['ram'] = ram
    if product:
        if re.search(rb'^(WRITES|ROOTS|TLB|PUBLICATION|ADMISSION|UACCESS|IDLE|HANDOFF) ', header, re.M):
            raise ValueError('instrumented kernel in production timing run')
        return result
    if re.search(rb'^IDLE ', header, re.M):
        result['idle'] = idle_counters(header, cpus)
    if re.search(rb'^HANDOFF ', header, re.M):
        waits = sum(result['waits']) if case in SAME_MM else None
        result['handoff'] = handoff_counters(header, cpus, waits)
    admissions = counters(header, b'ROOTS')
    edits = counters(header, b'MAPPINGS')
    result.update(admissions=admissions, mappings=edits, cow=counters(header, b'COW'),
                  writes=counters(header, b'WRITES'))
    if baseline and b'\nTLB ' not in header:
        return result
    tlb = counters(header, b'TLB')
    result['tlb'] = tlb
    if sum(tlb[k] for k in ('first', 'switches', 'revoked', 'hits')) != admissions['installs']:
        raise ValueError(('unaccounted admission', case, result))
    if tlb['detach'] != tlb['first'] or tlb['retired'] != tlb['freed']:
        raise ValueError(('incomplete retirement', case, result))
    if baseline:
        return result
    result['publication'] = counters(header, b'PUBLICATION')
    admission = counters(header, b'ADMISSION')
    result['admission'] = admission
    if 'resumes' in admission or not baseline:
        resumes = admission['resumes']
        if resumes > tlb['hits'] + tlb['revoked']:
            raise ValueError(('invalid parked root reuse', case, result))
        if case == 'same' and tlb['hits'] and not resumes:
            raise ValueError(('same-mm handoff never resumed the resident root', result))
    if admission['indexes'] < tlb['first'] + tlb['switches']:
        raise ValueError(('missing cold table lookup', case, result))
    if case in SAME_MM:
        if result['publication']['explicit'] or tlb['words'] or tlb['epochs']:
            raise ValueError(('per-mapping work on an unchanged mm', case, result))
        # The working set is MAP_SHARED | MAP_ANONYMOUS. The test checks
        # every byte it dirtied after the handoff. These pages are their own
        # backing and cannot create file dirty records or require rearming.
        if admission['drains'] or admission['indexes'] > tlb['first']:
            raise ValueError(('unnecessary root admission', case, result))
        if result['writes'] != dict(candidates=0, marked=0):
            raise ValueError(('file writeback on shared RAM', case, result))
        if (tlb['first'] > cpus or tlb['switches'] or tlb['revoked'] or edits['edits'] or
                not 0 < tlb['first'] <= admissions['installs']):
            raise ValueError(('unexpected translation change', case, result))
        # Includes setup and exit. A single pinned CPU must retain the
        # context over every actually blocked wait after initial admission.
        if case != 'cross' and tlb['hits'] + cpus < sum(result['waits']):
            raise ValueError(('lost same-mm contexts', case, result))
    elif case in ('fork', 'clone-mm') and not tlb['switches']:
        raise ValueError(('no isolation switch', result))
    elif case == 'replace' and not tlb['retired']:
        raise ValueError(('missing subtree retirement', result))
    return result


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument('--cpus', type=int, required=True)
    parser.add_argument('--amd64', action='store_true')
    parser.add_argument('--rounds', type=int, default=256)
    parser.add_argument('--pages', type=int, default=512)
    workload = parser.add_mutually_exclusive_group()
    workload.add_argument('--task-cost', action='store_true',
                          help='measure a warm task operation: ' + ', '.join(TASKS))
    workload.add_argument('--cpu-clocks', action='store_true',
                          help='arm process CPU deadlines after a peer enters userspace')
    parser.add_argument('--fds', type=int, default=0, help='unrelated eventfds for --task-cost')
    parser.add_argument('--maps', type=int, default=0, help='unrelated mappings for --task-cost')
    parser.add_argument('--case', help='run a single probe, e.g. shared for --pages scaling')
    parser.add_argument('--kernel', type=Path, help='Session kernel matching --cpus')
    kind = parser.add_mutually_exclusive_group()
    kind.add_argument('--baseline', action='store_true', help='accept historical root traffic')
    kind.add_argument('--product', action='store_true', help='time a kernel without the write probe')
    action = parser.add_mutually_exclusive_group(required=True)
    action.add_argument('--elf', type=Path, help='export identical native Linux ELF inputs')
    action.add_argument('--images', type=Path, help='pack RAM for another monitor')
    action.add_argument('--monitor', type=Path)
    action.add_argument('--verify', type=Path, help='directory with CASE.out capture files')
    action.add_argument('--native', action='store_true', help='run directly on matching Linux')
    args = parser.parse_args()
    if not (args.elf or args.verify or args.native or args.kernel):
        parser.error('image generation and monitor runs require --kernel')
    if args.cpu_clocks and args.cpus < 2:
        parser.error('process CPU deadline probes require two CPUs')
    if args.task_cost or args.cpu_clocks:
        if args.baseline:
            parser.error('task and CPU deadline probes require product images')
        args.product = True
    if not args.task_cost and (args.fds or args.maps):
        parser.error('--fds and --maps require --task-cost')
    if (args.cpus < 1 or not 0 <= args.rounds < (1 << 30) or (not args.task_cost and not args.rounds)
            or not 0 < args.pages < (1 << 32) or not 0 <= args.fds < (1 << 32)
            or not 0 <= args.maps < (1 << 32)):
        parser.error('invalid CPU count or probe arguments')
    selected = CLOCKS if args.cpu_clocks else TASKS if args.task_cost else cases(args.cpus)
    if args.case is not None:
        if args.case not in selected:
            parser.error('case not available for this CPU count')
        selected = [args.case]
    if args.verify:
        for case in selected:
            result = verify((args.verify / (case + '.out')).read_bytes(), case, args.cpus,
                            args.rounds, baseline=args.baseline, product=args.product)
            print(json.dumps(dict(case=case, **result)))
        return
    with tempfile.TemporaryDirectory() as tmp:
        work = Path(tmp)
        folder = args.elf or args.images or work
        folder.mkdir(exist_ok=True, parents=True)
        for case, elf in probes(work, args.amd64, args.cpus, args.rounds, args.pages,
                               task_cost=args.task_cost, fds=args.fds, maps=args.maps,
                               cpu_clocks=args.cpu_clocks):
            if case not in selected:
                continue
            result = {}
            if args.native or args.elf:
                binary = folder / case
                binary.write_bytes(elf)
                binary.chmod(0o700)
                if args.native:
                    p = subprocess.run([binary], capture_output=True, timeout=25)
                    status = 128 - p.returncode if p.returncode < 0 else p.returncode
                    result = output(case, status, p.stdout, p.stderr, args.rounds)
            else:
                image = folder / (case + '.ram')
                data = pack(args.kernel, elf)
                count, = struct.unpack_from('<Q', data, 0x100000 + 128)
                if (count or 1) != args.cpus:
                    raise ValueError(('incorrect CPU topology', count, args.cpus))
                image.write_bytes(data)
                if args.monitor:
                    raw = subprocess.check_output([args.monitor, image, '--capture', '20'], timeout=25)
                    result = verify(raw, case, args.cpus, args.rounds,
                                    baseline=args.baseline, product=args.product)
            print(json.dumps(dict(case=case, sha256=hashlib.sha256(elf).hexdigest(), **result)),
                  flush=True)


if __name__ == '__main__':
    main()
