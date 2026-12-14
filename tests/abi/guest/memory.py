#!/usr/bin/env python3
# SPDX-License-Identifier: GPL-3.0-or-later
"""Exercise protection failures and summarize the guest-memory Linux program."""
import argparse
import json
from pathlib import Path
import re
from statistics import median
import struct
import subprocess
import tempfile


def invoke(runner, ram, expected):
    result = subprocess.run([runner, ram], capture_output=True, text=True, timeout=8)
    if (result.returncode != int(expected != 0x4d350000)
            or f'result={expected:#x}' not in result.stdout.split()):
        raise RuntimeError(f'{ram} rc={result.returncode} {result.stdout[-200:]} {result.stderr[-200:]}')
    return result.stdout


def reject(runner, source):
    ram = bytearray(source.read_bytes())
    token = b'M4memory' + bytes(4)
    if ram.count(token) != 1:
        raise ValueError('expected one guest-memory selector')
    index = ram.index(token) + 8
    with tempfile.TemporaryDirectory() as directory:
        image = Path(directory) / 'fault.ram'
        for selector, (reason, error) in enumerate([
                ('readonly-store', 7), ('unmapped-load', 4),
                ('supervisor-alias', 5), ('nx-fetch', 21)], 1):
            struct.pack_into('<I', ram, index, selector)
            image.write_bytes(ram)
            invoke(runner, image, 0xbad20000 | error)
            print(source.name, reason, error, flush=True)


def unpack(data):
    ticks = struct.unpack('<45Q', data)
    if not all(ticks):
        raise ValueError('missing TSC samples')
    return ticks


def measure(runner, images):
    for image in images:
        reject(runner, image)
    for name in 'ABBAABBAAB':
        text = invoke(runner, images[name == 'B'], 0x4d350000)
        ns, host = map(int, re.findall(r'^CLOCK (\d+) (\d+)$', text, re.M)[0])
        data = bytes.fromhex(re.findall(r'^OUTPUT ([0-9a-f]+)$', text, re.M)[0])
        ticks = unpack(data)
        if not ns or sum(ticks) > host * 1.01:
            raise ValueError('check TSC calibration')
        print(json.dumps([name, ns, host, ticks]), flush=True)


def summarize(lines):
    samples = {'A': [], 'B': []}
    order = ''
    for line in lines:
        if not line.startswith('['):
            continue
        name, ns, host, ticks = json.loads(line)
        order += name
        if len(ticks) != 45 or min(ticks) <= 0 or ns <= 0 or host <= 0:
            raise ValueError('invalid sample')
        # First loop consumes fresh pool frames, later loops reuse dirty
        # frames. Separate these populations instead of mixing their costs.
        rows = [[value * ns / host / count for value, count in
                 zip(ticks[i:i+4], (256, 256, 256, 512))] for i in range(0, 44, 4)]
        warm = [median(column) for column in zip(*rows[1:])]
        samples[name].append(rows[0] + warm + [ticks[-1] * ns / host / 32])
    if order != 'ABBAABBAAB':
        raise ValueError('incomplete A/B runs')
    print('ns: first and reused (read promote write resident), futex round trip')
    for name, runs in samples.items():
        print(name, *(f'{median(column):.2f}' for column in zip(*runs)))


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument('--native', type=Path, help='also execute the trusted native Linux ELF')
    parser.add_argument('--log', type=Path, help='recompute results from an existing log')
    parser.add_argument('paths', nargs='*', type=Path, help='runner integer.ram simd.ram')
    args = parser.parse_args()
    if args.log:
        summarize(args.log.read_text().splitlines())
        return
    if len(args.paths) != 3:
        parser.error('expected runner and two memory.ram images')
    if args.native:
        data = subprocess.check_output([args.native.resolve()], timeout=8)
        print('native', len(unpack(data)), 'deltas', flush=True)
    measure(args.paths[0].resolve(), args.paths[1:])


if __name__ == '__main__':
    main()
