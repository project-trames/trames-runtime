#!/usr/bin/env python3
# SPDX-License-Identifier: GPL-3.0-or-later
"""Race anonymous first touches, bidirectional zero promotion and user TLB invalidation."""
import argparse
from pathlib import Path
import re
import struct
import subprocess
import tempfile


def check(runner, path, pages, rounds):
    result = subprocess.run([runner, path], capture_output=True, text=True, timeout=8)
    output = result.stdout
    if (result.returncode or re.findall(r'result=(0x\w+)', output) != ['0x4d350100', '0x4d350000']
            or re.findall(r'^OUTPUT (.*)$', output, re.M) != [struct.pack('<I', rounds).hex()]
            or re.findall(r'^REMOTE (.*)$', output, re.M) != ['1 1 1 0']):
        raise ValueError(f'{path} {pages} {rounds}: {result.returncode} {output[-800:]} {result.stderr[-300:]}')
    allocated, freed, _ = map(int, re.search(r'^HEAP (.*)$', output, re.M)[1].split())
    if allocated != freed:
        raise ValueError('unbalanced heap')
    faults, batches, leaves, promotions = map(int, re.search(r'^SHARED (.*)$', output, re.M)[1].split())
    # One stack promotion and one user promotion per round. The boot
    # processor promotes the opposite end and issues three range edits.
    if (batches, leaves, promotions) != (4*rounds, (1+3*(pages+1))*rounds, rounds+1):
        raise ValueError(f'unexpected invalidation counts: {output}')
    minimum = (pages - 1 if pages == 510 else 1) * rounds + 1
    if not minimum <= faults <= pages * rounds + 1:
        raise ValueError('unexpected local first touches')
    retries = re.search(r'^RETRY (.*)$', output, re.M)[1].split()
    print(pages, rounds, faults, batches, leaves, promotions, *retries, re.search(r'^CLOCK (\d+)', output, re.M)[1],
          flush=True)


def reject(runner, path, error):
    result = subprocess.run([runner, path], capture_output=True, text=True, timeout=8)
    output = result.stdout
    expected = ['0x4d350100', f'{0xbad20000 | error:#x}']
    if (result.returncode != 1 or re.findall(r'result=(0x\w+)', output) != expected
            or re.findall(r'^REMOTE (.*)$', output, re.M) != ['1 1 0 1']
            or re.findall(r'^SHARED (.*)$', output, re.M) != ['2 2 3 2']):
        raise ValueError(f'unexpected denial: {result.returncode} {output[-800:]} {result.stderr[-300:]}')
    print('denied', error, flush=True)


def exercise(runner, source):
    ram = bytearray(source.read_bytes())
    token = b'M5shared' + struct.pack('<II', 64, 32)
    if ram.count(token) != 1 or struct.unpack_from('<Q', ram, 0x11f048)[0] != 256:
        raise ValueError('expected --smp --shared image')
    offset = ram.index(token) + 8
    struct.pack_into('<Q', ram, 0x11f048, 1)
    print(source, flush=True)
    with tempfile.TemporaryDirectory() as directory:
        path = Path(directory) / 'shared.ram'
        for pages, rounds in [(1, 256), (8, 128), (64, 64), (510, 32)]:
            struct.pack_into('<II', ram, offset, pages, rounds)
            path.write_bytes(ram)
            check(runner, path, pages, rounds)
        for selector, error in [(1, 7), (2, 4)]:
            struct.pack_into('<III', ram, offset, 1, 1, selector)
            path.write_bytes(ram)
            reject(runner, path, error)


if __name__ == '__main__':
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument('--native', type=Path)
    parser.add_argument('runner', type=Path)
    parser.add_argument('images', nargs='+', type=Path)
    args = parser.parse_args()
    if args.native:
        if subprocess.check_output([args.native.resolve()], timeout=8) != struct.pack('<I', 32):
            raise ValueError('unexpected native output')
        print('native passed', flush=True)
    for image in args.images:
        exercise(args.runner.resolve(), image)
