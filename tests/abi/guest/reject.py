#!/usr/bin/env python3
# SPDX-License-Identifier: GPL-3.0-or-later
"""Check in-VM rejection of malformed inputs in the paired trusted probe."""
import argparse
from pathlib import Path
import struct
import subprocess
import tempfile


def verify(runner, source):
    original = source.read_bytes()
    start = 0x120000
    ph = start + struct.unpack_from('<Q', original, start + 32)[0]
    if original[start:start + 4] != b'\x7fELF' or ph != start + 64:
        raise ValueError('expected the static two-segment fixture')
    with tempfile.TemporaryDirectory() as directory:
        image = Path(directory) / 'malformed.ram'
        for reason, address, fmt, value, expected in [
                ('size', 0x11f000, 'Q', 0x50001, 0xe001),
                ('machine', start + 18, 'H', 183, 0xe002),
                ('dynamic', ph + 56, 'I', 2, 0xe003),
                ('outside', ph + 56 + 16, 'Q', 0x1e0000, 0xe004),
                ('overlap', ph + 56 + 16, 'Q', 0x180000, 0xe005),
                ('write-execute', ph + 56 + 4, 'I', 7, 0xe005),
                ('nonexec-entry', start + 24, 'Q', 0x181000, 0xe006)]:
            ram = bytearray(original)
            struct.pack_into('<' + fmt, ram, address, value)
            image.write_bytes(ram)
            result = subprocess.run([runner, image], timeout=8, capture_output=True, text=True)
            if result.returncode != 1 or f'result={expected:#x}' not in result.stdout.split():
                raise RuntimeError(f'{reason}: rc={result.returncode} {result.stdout[-200:]} {result.stderr[-200:]}')
            print(source, reason, hex(expected))


if __name__ == '__main__':
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument('runner', type=Path)
    parser.add_argument('image', nargs='+', type=Path)
    args = parser.parse_args()
    for path in args.image:
        verify(args.runner.resolve(), path)
