#!/usr/bin/env python3
# SPDX-License-Identifier: GPL-3.0-or-later
"""Check per-CPU entry, IPI handoffs and execution of the static init ELF."""
import argparse
from pathlib import Path
import re
import struct
import subprocess
import tempfile


def run(command):
    result = subprocess.run(command, timeout=8, capture_output=True, text=True)
    if result.returncode != 37:
        raise RuntimeError(f'{command}: rc={result.returncode} {result.stdout[-650:]} {result.stderr[-250:]}')
    return result.stdout


def check(runner, image, rounds, edits, pages):
    result = run([runner, image])
    if (re.findall(r'^OUTPUT (.*)$', result, re.M) != [b'Trames init\n'.hex()]
            or re.findall(r'result=(0x\w+)', result) != ['0x4d350100', '0x4d350025']):
        raise ValueError(result)
    if re.findall(r'^REMOTE (.*)$', result, re.M) != ['1 1 1 0']:
        raise ValueError('expected local stack access and a local futex wake followed by yield')
    if re.findall(r'^SHARED (.*)$', result, re.M) != ['1 0 0 1']:
        raise ValueError('missing local zero promotion or unexpected shootdown')
    rows = [tuple(map(int, line.split())) for line in re.findall(r'^CPU (.*)$', result, re.M)]
    if len(rows) != 2 or rows[0][2] == rows[1][2]:
        raise ValueError(rows)
    for cpu, row in enumerate(rows):
        index, top, _, steps, sent, received, halts = row
        if index != cpu or top != (0xd0000 if cpu else 0x100000) or steps != rounds:
            raise ValueError(rows)
        if sent > rounds + 2 * edits + 2 * (1 - cpu) or received > rows[1-cpu][4] or received > halts:
            raise ValueError(rows)
        if rounds >= 256 and not (sent and received and halts):
            raise ValueError('missing cross-CPU interrupts')
    ns = int(re.findall(r'^CLOCK (\d+) ', result, re.M)[0])
    actual = tuple(map(int, re.findall(r'^TLB (\d+) (\d+) (\d+)$', result, re.M)[0]))
    if actual != (edits * pages, edits, edits * pages):
        raise ValueError(f'unexpected peer translations: {actual}')
    print(rounds, edits, pages, ns, *rows[0][4:], *rows[1][4:], flush=True)


def exercise(runner, source):
    ram = bytearray(source.read_bytes())
    if struct.unpack_from('<Q', ram, 0x11f048)[0] != 256:
        raise ValueError('requires --smp --init')
    print(source, flush=True)
    with tempfile.TemporaryDirectory() as directory:
        path = Path(directory) / 'dual.ram'
        cases = [(n, 0, 0) for n in (1, 256, 4096, 4096, 4096)]
        cases += [(16, 128, pages) for pages in (1, 8, 64, 512)]
        for n, edits, pages in cases:
            struct.pack_into('<3Q', ram, 0x11f048, n, edits, pages)
            path.write_bytes(ram)
            check(runner, path, n, edits, pages)


if __name__ == '__main__':
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument('--native', type=Path)
    parser.add_argument('runner', type=Path)
    parser.add_argument('images', nargs='+', type=Path)
    args = parser.parse_args()
    if args.native and run([args.native.resolve()]) != 'Trames init\n':
        raise ValueError('unexpected native output')
    for source in args.images:
        exercise(args.runner.resolve(), source)
