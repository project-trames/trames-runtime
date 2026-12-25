#!/usr/bin/env python3
# SPDX-License-Identifier: GPL-3.0-or-later
"""Check Linux mapping edits, private fork faults or physical exhaustion and recovery."""
import argparse
import json
from pathlib import Path
import re
import struct
import subprocess
import tempfile

from arm_session import launch, pack, sized
from arm_session_check import capture, check
from session_probes import build_probes


def shmem_rows(data):
    fields = ('anon_ns', 'anon_again_ns', 'anon_unmap_ns', 'memfd_ns',
              'memfd_again_ns', 'alias_write_ns', 'alias_write_again_ns',
              'alias_read_ns', 'alias_read_again_ns', 'promote_ns', 'unmap_ns', 'close_ns',
              'blocks_512')
    record = struct.Struct(f'<{len(fields)}Q')
    if len(data) != 4 * record.size:
        raise ValueError(('unexpected shmem output length', len(data)))
    return [dict(zip(fields, row), stride_bytes=stride) for row, stride in
            zip(record.iter_unpack(data), (4096, 4096, 65536, 65536))]


def cow_rows(data, *, tasks=False):
    """Decode fork probe stdout from a Session monitor or the product CLI."""
    if tasks:
        fields = ('peer', 'last', 'write_ns', 'reread_ns')
        expected = [(peer, last) for peer in (0, 1) for last in (0, 1)]
    else:
        fields = ('pages', 'changed', 'child_ns', 'read_ns', 'write_ns', 'reread_ns')
        expected = [(pages, pages // stride) for pages in (64, 512, 2048) for stride in (64, 1)]
    record = struct.Struct(f'<{len(fields)}Q')
    if len(data) != len(expected) * record.size:
        raise ValueError(('unexpected COW output length', len(data)))
    rows = list(record.iter_unpack(data))
    if [row[:2] for row in rows] != expected:
        raise ValueError(('unexpected COW cases', rows))
    return [dict(zip(fields, row)) for row in rows]


def verify_cow(data, *, tasks=False):
    header, code, out, err = capture(data)
    if code or err:
        raise ValueError(('fork probe', code, err[:160]))
    result = dict(header=header.decode().splitlines()[-1], cases=cow_rows(out, tasks=tasks))
    # The optional counters include startup, cooperation and teardown.
    # They cannot be attributed to any one of the timed loops.
    splits = re.findall(rb'^COW local_splits=(\d+)$', header, re.M)
    if splits:
        if len(splits) != 1:
            raise ValueError('duplicate COW statistics')
        result['local_splits'] = int(splits[0])
    return result


def executable_launch(elf):
    # A raw ELF launch intentionally bypasses the filesystem.
    root = sized(b'probe') + struct.pack('<QQQqQ', 0o755, 0, 0, 0, 1) + sized(elf)
    return launch(root, ['/probe'], [], b'')


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument('kernel', type=Path)
    test = parser.add_mutually_exclusive_group()
    test.add_argument('--executable', action='store_true',
                      help='verify private ELF pages, partial BSS, fork and exec from an inode')
    test.add_argument('--pressure', action='store_true',
                      help='exhaust a 128 MiB guest and verify parent and fork recovery')
    test.add_argument('--fork-pressure', action='store_true',
                      help='exhaust fork metadata, check rollback and retry clone and clone3')
    test.add_argument('--cow', action='store_true',
                      help='verify parent and child isolation and time sparse and dense writes')
    test.add_argument('--cow-tasks', action='store_true',
                      help='measure first stores across process and shared-mm lifetimes')
    test.add_argument('--proc-retire', action='store_true',
                      help='read smaps_rollup while shared-mm tasks retire')
    test.add_argument('--shmem', action='store_true',
                      help='check shared file faults, SCM_RIGHTS, fork, holes, COW and remap')
    test.add_argument('--shmem-bench', action='store_true',
                      help='time 100 MiB anonymous and shared mappings, dense and sparse')
    test.add_argument('--userfault', action='store_true',
                      help='check user-mode faults, copy, wake, zero, unregister and close')
    output = parser.add_mutually_exclusive_group(required=True)
    output.add_argument('--monitor', type=Path)
    output.add_argument('--image', type=Path)
    args = parser.parse_args()
    with args.kernel.open('rb') as kernel:
        amd64 = struct.unpack_from('<H', kernel.read(20), 18)[0] == 62
    with tempfile.TemporaryDirectory() as tmp:
        folder = Path(tmp)
        name = 'session_pressure' if args.pressure else 'session_mappings'
        if args.fork_pressure:
            name = 'session_fork_pressure'
        if args.cow or args.cow_tasks:
            name = 'session_cow_tasks' if args.cow_tasks else 'session_cow'
        if args.executable:
            name = 'session_elf'
        if args.proc_retire:
            name = 'session_proc_retire'
        if args.shmem:
            name = 'session_shmem'
        if args.shmem_bench:
            name = 'session_shmem_bench'
        if args.userfault:
            name = 'session_userfault'
        probe, = build_probes(folder, amd64, (name,))
        image = args.image or folder / 'maps.ram'
        memory = None if name == 'session_mappings' else 128 << 20
        if args.shmem_bench:
            memory = 512 << 20
        payload = probe.read_bytes()
        if args.executable or args.proc_retire:
            payload = executable_launch(payload)
        image.write_bytes(pack(args.kernel, payload, memory))
        if args.monitor:
            if args.cow or args.cow_tasks or args.shmem_bench:
                run = subprocess.run([args.monitor.resolve(), image, '--capture', '20'],
                                     capture_output=True, timeout=25, check=True)
                if args.shmem_bench:
                    header, code, out, err = capture(run.stdout)
                    if code or err:
                        raise ValueError(('shmem probe', code, err[:160]))
                    print(json.dumps(dict(header=header.decode().splitlines()[-1],
                                          cases=shmem_rows(out))))
                else:
                    print(json.dumps(verify_cow(run.stdout, tasks=args.cow_tasks)))
                return
            result = check(args.monitor.resolve(), image, (b'', b'', 0))
            print(result)
            if name != 'session_mappings':
                return
            # A full refill on each of 32 edits would cost 32 * 512 faults.
            # Allow migration on four CPUs and cold COW, but reject that loop.
            if int(re.search(r'\bfaults=(\d+)', result)[1]) >= 32 * 512 // 2:
                raise ValueError('unrelated mappings were repeatedly faulted')


if __name__ == '__main__':
    main()
