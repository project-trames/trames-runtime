#!/usr/bin/env python3
# SPDX-License-Identifier: GPL-3.0-or-later
"""Force real slot changes with a live peer, then inject grant failures."""
import argparse
from pathlib import Path
import re
import struct
import subprocess
import tempfile


def check(runner, image, mode, rounds, pages, trigger=0):
    result = subprocess.run([runner, image], capture_output=True, text=True, timeout=8)
    output = result.stdout
    done = rounds if mode == 1 else int(mode == 4)
    refused = int(mode != 1)
    requests = 2 * done + refused
    if (result.returncode or re.findall(r'result=(0x\w+)', output) != ['0x4d350100', '0x4d350000']
            or re.findall(r'^(?:KVM_RUN|WHvRunVirtualProcessor)=(\d+) ', output, re.M) != ['1', str(requests + 1)]
            or re.findall(r'^EXTENT (.*)$', output, re.M) != [f'{requests} {done} {done}']
            or re.findall(r'^OUTPUT (.*)$', output, re.M) != [struct.pack('<I', done).hex()]):
        raise ValueError(f'{image} {mode} {rounds}: {result.returncode} {output[-1100:]} {result.stderr[-300:]}')
    alloc, freed, _ = map(int, re.search(r'^HEAP (.*)$', output, re.M)[1].split())
    faults, batches, leaves, promotions = map(int, re.search(r'^SHARED (.*)$', output, re.M)[1].split())
    remote = tuple(map(int, re.search(r'^REMOTE (.*)$', output, re.M)[1].split()))
    if trigger:
        # A timer can also move the parent while the child returns on
        # boot. Count the parent's subsequent forwarded syscall per loan.
        loans = int(re.search(r'^BALANCE (.*)$', output, re.M)[1].split()[2])
        if remote != (1 + loans, 0, int(trigger == 2) + loans, int(trigger == 1)):
            raise ValueError(f'unexpected migration: {output}')
    elif (batches, leaves) != (452 * done + 448 * refused, (961 + pages) * done + 448 * refused):
        raise ValueError(f'unexpected shootdowns: {output}')
    if alloc != freed or (not trigger and faults != (pages - 1) * done) or promotions:
        raise ValueError(f'unexpected reuse: {output}')
    print(trigger, mode, pages, done, requests, faults, batches, leaves, re.search(r'^CLOCK (\d+)', output, re.M)[1], flush=True)


def exercise(runner, source):
    ram = bytearray(source.read_bytes())
    token = b'M5extent' + struct.pack('<I', 16)
    if ram.count(token) != 1 or struct.unpack_from('<Q', ram, 0x11f068)[0] != 1:
        raise ValueError('requires --smp --elastic')
    print(source, flush=True)
    struct.pack_into('<Q', ram, 0x11f030, 1)
    struct.pack_into('<Q', ram, 0x11f048, 1)
    with tempfile.TemporaryDirectory() as directory:
        path = Path(directory) / 'elastic.ram'
        offset = ram.index(token) + 8
        for mode, rounds, pages in [(1, 16, n) for n in (1, 8, 32, 64)] + [
                (1, 1, 64), (1, 64, 64), (2, 1, 64), (3, 1, 64), (4, 2, 64)]:
            struct.pack_into('<Q', ram, 0x11f068, mode)
            struct.pack_into('<III', ram, offset, rounds, 0, pages)
            path.write_bytes(ram)
            check(runner, path, mode, rounds, pages)
        struct.pack_into('<Q', ram, 0x11f068, 1)
        struct.pack_into('<Q', ram, 0x11f030, 0)
        for trigger in (1, 2):
            struct.pack_into('<II', ram, offset, 1, trigger)
            path.write_bytes(ram)
            check(runner, path, 1, 1, 1, trigger)


if __name__ == '__main__':
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument('--native', type=Path)
    parser.add_argument('runner', type=Path)
    parser.add_argument('images', nargs='+', type=Path)
    args = parser.parse_args()
    if args.native:
        if subprocess.check_output([args.native.resolve()], timeout=8) != struct.pack('<I', 16):
            raise ValueError('unexpected native output')
        print('native passed', flush=True)
    for image in args.images:
        exercise(args.runner.resolve(), image)
