#!/usr/bin/env python3
# SPDX-License-Identifier: GPL-3.0-or-later
"""Oversubscribe two guest CPUs with the same sixteen-slot Linux workload."""
import argparse
from pathlib import Path
import re
import struct
import subprocess
import tempfile


def configure(data, waves, mode):
    token = b'M4threads' + struct.pack('<II', 64, 0)
    if data.count(token) != 1:
        raise ValueError('requires guest-threads')
    ram = bytearray(data)
    struct.pack_into('<II', ram, ram.index(token) + 9, waves, mode)
    return ram


def native(source):
    with tempfile.TemporaryDirectory() as directory:
        program = Path(directory) / 'rotate'
        program.write_bytes(configure(source.read_bytes(), 1, 4))
        program.chmod(0o700)
        data = subprocess.check_output([program.resolve()], timeout=8)
        done, full, first, total = struct.unpack('<4I', data)
        if (done, first, total) != (1, 0, 120) or full > 1:
            raise ValueError('unexpected native rotation')
        print('native', done, full, first, total, flush=True)


def check(runner, path, waves, mode, cooperative):
    result = subprocess.run([runner, path], capture_output=True, text=True, timeout=8)
    output = result.stdout

    def row(name):
        return tuple(map(int, re.search(rf'^{name} (.*)$', output, re.M)[1].split()))

    if (result.returncode or re.findall(r'result=(0x\w+)', output) != ['0x4d350100', '0x4d350000']
            or re.findall(r'^(?:KVM_RUN|WHvRunVirtualProcessor)=(\d+) ', output, re.M) != ['1', '1']):
        raise ValueError(f'{waves} {mode} {result.returncode} {output[-800:]} {result.stderr[-300:]}')
    done, full, first, rest = struct.unpack('<4I', bytes.fromhex(re.search(r'^OUTPUT (.*)$', output, re.M)[1]))
    requests, returned, loans = row('BALANCE')
    starts, _, _, faults = row('REMOTE')
    waits, wakes, expired, _, peer_waits, peer_wakes = row('FUTEX')
    alloc, freed, peak = row('HEAP')
    _, ticks, fired = row('TIMER')
    if (full != waves or done != (0 if mode in (1, 3) else waves)
            or faults or not starts or loans > starts or returned > requests
            or (not ticks) != cooperative or (cooperative and (requests or returned))
            or alloc != freed):
        raise ValueError(f'bad progress or ownership: {output}')
    pending = waits + peer_waits - wakes - peer_wakes - expired
    if mode in (1, 3):
        # Group exit may race the final child's transition to sleeping.
        if not 0 <= pending <= 15 or first or rest:
            raise ValueError(f'bad group exit: {output}')
    elif pending or not loans:
        raise ValueError(f'incomplete transfer: {output}')
    elif mode == 4:
        if (first or rest != 120 * waves or expired
                or min(fired, requests, returned, loans) < 2):
            raise ValueError(f'no sustained rotation: {output}')
    elif mode == 2:
        if first or rest != 16 * waves or expired != rest:
            raise ValueError(f'lost simultaneous deadline: {output}')
    elif (first > 5 * waves or first + rest > 15 * waves
          or not peer_waits or expired or first + rest > wakes + peer_wakes):
        raise ValueError(f'bad wake selection: {output}')
    print(mode, waves, int(cooperative), first, rest, starts, requests, returned, loans,
          peer_waits, expired, pending, row('CLOCK')[0], flush=True)
    return alloc, peak


def exercise(runner, source):
    data = source.read_bytes()
    if struct.unpack_from('<Q', data, 0x11f048)[0] != 256:
        raise ValueError('requires --smp --threads')
    print(source, flush=True)
    with tempfile.TemporaryDirectory() as directory:
        path = Path(directory) / 'threads.ram'
        heaps = set()
        for waves, mode, cooperative in [(2, 4, False), (64, 0, True), (256, 0, False),
                                         (4, 2, True), (4, 2, False), (1, 1, True), (1, 3, True)]:
            ram = configure(data, waves, mode)
            struct.pack_into('<Q', ram, 0x11f030, int(cooperative))
            struct.pack_into('<Q', ram, 0x11f048, 1)
            path.write_bytes(ram)
            heaps.add(check(runner, path, waves, mode, cooperative))
        if len(heaps) != 1:
            raise ValueError('heap usage changed with the workload')


if __name__ == '__main__':
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument('--native', type=Path)
    parser.add_argument('runner', type=Path)
    parser.add_argument('images', nargs='+', type=Path)
    args = parser.parse_args()
    if args.native:
        native(args.native)
    for image in args.images:
        exercise(args.runner.resolve(), image)
