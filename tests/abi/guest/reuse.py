#!/usr/bin/env python3
# SPDX-License-Identifier: GPL-3.0-or-later
"""Check that repeated futex handoffs do not grow the resident kernel heap."""
import argparse
from pathlib import Path
import re
import struct
import sys
import tempfile

sys.path.insert(0, str(Path(__file__).resolve().parent))
from memory import invoke, unpack


def stress(runner, source):
    ram = bytearray(source.read_bytes())
    struct.pack_into('<Q', ram, 0x11f030, 1)  # deterministic cooperative schedule
    token = b'M4memory' + struct.pack('<II', 0, 66)
    if ram.count(token) != 1:
        raise ValueError('requires a guest-memory image with the default turn limit')
    offset = ram.index(token) + 12
    with tempfile.TemporaryDirectory() as directory:
        path = Path(directory) / 'reuse.ram'
        initial = None
        for rounds in (32, 4096, 65536):
            struct.pack_into('<I', ram, offset, 2 * rounds + 2)
            path.write_bytes(ram)
            result = invoke(runner, path, 0x4d350000)
            unpack(bytes.fromhex(re.findall(r'^OUTPUT ([0-9a-f]+)$', result, re.M)[0]))
            allocations, releases, peak = map(
                int, re.findall(r'^HEAP (\d+) (\d+) (\d+)$', result, re.M)[0])
            print(source, rounds, allocations, releases, peak, flush=True)
            waits, wakes, *rest = map(int, re.search(r'^FUTEX (.*)$', result, re.M)[1].split())
            if (waits < 2 * rounds or waits != wakes or any(rest)
                    or allocations != releases or not 0 < peak <= 128 * 1024):
                raise ValueError('unexpected task progress or heap accounting')
            if initial is None:
                initial = allocations, peak
            if (allocations, peak) != initial:
                raise ValueError('allocation count or peak grew with round-trip count')


if __name__ == '__main__':
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument('runner', type=Path)
    parser.add_argument('images', nargs='+', type=Path)
    args = parser.parse_args()
    for image in args.images:
        stress(args.runner.resolve(), image)
