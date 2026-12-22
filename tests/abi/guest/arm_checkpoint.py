#!/usr/bin/env python3
# SPDX-License-Identifier: GPL-3.0-or-later
"""Quiesce both CPUs and boot a new VM from a trusted, same-build checkpoint."""
import argparse
from pathlib import Path
import re
import struct
import subprocess
import tempfile
import time

from arm_layout import RAM, TEXT_IPA


def row(out, label):
    match = re.search(rf'^{label} (.*)$', out, re.M)
    if not match:
        raise ValueError(f'missing {label}: {out}')
    return tuple(int(v, 0) for v in match[1].split())


def run(runner, *args):
    result = subprocess.run([runner.resolve(), *args], capture_output=True, text=True, timeout=8)
    out = result.stdout
    if result.returncode or 'OUTPUT \n' not in out or row(out, 'FAULT') != (0, 0, 0):
        raise ValueError(f'{args}: {result.returncode} {out} {result.stderr}')
    return out


def save(runner, image, directory):
    directory.mkdir(mode=0o700)
    data = bytearray(image.with_name('threads.ram').read_bytes())
    index = data.index(b'M5thread') + 8
    for mode, rounds in ((13, 0), (14, 64), (15, 4), (18, 0)):
        struct.pack_into('<III', data, index, 1, rounds, mode)
        path = directory / f'{mode}.snap'
        with tempfile.TemporaryDirectory() as temp:
            boot = Path(temp) / 'boot.ram'
            boot.write_bytes(data)
            out = run(runner, boot, '--save-idle' if mode == 13 else '--save', path)
        code, calls, faults, _, _ = row(out, 'RESULT')
        live, a, b, clock, pending = row(out, 'SAVED')
        mask, g0, g1, r0, r1, d0, d1 = row(out, 'LOANS')
        births, switches, waits, wakes, exits = row(out, 'TASKS')
        if (code != 0x1840 or not clock or pending != (2 << 32 | 0x820002)
                or (faults, live, mask, g0 + g1, r0 + r1, d0, d1, exits)
                != (1023, 130, 130, 7, 5, 0, 0, 0)):
            raise ValueError(f'incomplete quiescence: {out}')
        if ((mode == 18 and (a, b, births, switches, waits, wakes) != (0, 0, 0, 0, 1, 0))
                or (mode == 13 and (a, b, births, switches) != (1, 0, 0, 0))
                or (mode == 14 and (not a or not b or a == b or births != 15))
                or (mode == 15 and (sorted([a, b]) != [0, 1] or births != 15 or waits - wakes != 15))):
            raise ValueError(f'bad saved tasks: {out}')
        raw = path.read_bytes()
        if len(raw) != RAM or any(raw[p:p+65536] != b'\xa5' * 65536 for p in (0xf0000, 0x102000)):
            raise ValueError('checkpoint contains an old kernel stack')
        print('saved', mode, a, b, calls, switches, waits - wakes, clock, flush=True)


def restore(runner, directory):
    for mode in (13, 14, 15, 18):
        path = directory / f'{mode}.snap'
        out = run(runner, path, '--restore')
        code, calls, faults, stack, ns = row(out, 'RESULT')
        live, g0, g1, r0, r1, d0, d1 = row(out, 'LOANS')
        births, switches, waits, wakes, exits = row(out, 'TASKS')
        missed, expiry = row(out, 'RESUMED')
        if ((code, faults, live, g0, g1, r0 + r1, d0, d1) != (0x4d350025, 1471, 0, 0, 0, 2, 0, 0)
                or not 0 < stack < 65536 or not 50000000 < expiry < ns
                or missed != (2 << 32 | 0x820002) or waits - wakes != int(mode == 18)):
            raise ValueError(f'bad restored VM: {out}')
        if mode == 18:
            if ((calls, births, switches, waits, exits) != (14, 0, 1, 1, 1)
                    or row(out, 'TIMERS') != (0, 0, 1) or ns < 125000000):
                raise ValueError(f'bad restored deadline: {out}')
        elif mode == 13:
            if (calls, births, switches, exits) != (11, 0, 0, 1):
                raise ValueError(f'bad idle restore: {out}')
        elif (births, exits) != (15, 16) or (mode == 15 and wakes < 15):
            raise ValueError(f'lost task: {out}')
        if mode == 14:
            irqs = re.findall(r'^IRQ (.*)$', out, re.M)
            if len(irqs) != 2 or any(int(r.split()[5]) < 63 for r in irqs):
                raise ValueError(f'preemption stopped: {out}')
        print('restored', mode, switches, waits, expiry, ns, flush=True)
    # Damage a live user's vector only after validating the file.
    out = run(runner, directory / '15.snap', '--damage')
    if row(out, 'RESULT')[0] != 0x4d350063:
        raise ValueError(f'undetected resumed Q31 damage: {out}')
    with tempfile.TemporaryDirectory() as temp:
        bad = Path(temp) / 'bad.snap'
        data = bytearray((directory / '13.snap').read_bytes())
        for offset in (0x240000, TEXT_IPA):
            data[offset] ^= 1
            bad.write_bytes(data)
            data[offset] ^= 1
            result = subprocess.run([runner.resolve(), bad, '--restore'], capture_output=True, timeout=8)
            if result.returncode != 2 or b'damaged ARM checkpoint' not in result.stderr:
                raise ValueError(f'bad image accepted: {result}')
    print('detected checkpoint and post-load vector corruption', flush=True)


if __name__ == '__main__':
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument('operation', choices=['save', 'restore', 'both'])
    parser.add_argument('runner', type=Path)
    parser.add_argument('directory', type=Path)
    parser.add_argument('image', type=Path, nargs='?')
    args = parser.parse_args()
    if args.operation != 'restore':
        if args.image is None:
            parser.error('saving requires threads.ram')
        save(args.runner, args.image, args.directory)
    if args.operation == 'both':
        time.sleep(0.2)  # exceed the saved recall budget before resuming
    if args.operation != 'save':
        restore(args.runner, args.directory)
