#!/usr/bin/env python3
# SPDX-License-Identifier: GPL-3.0-or-later
"""Validate EL0/EL1 returns, protection faults and two vector policies."""
import argparse
from pathlib import Path
import re
from statistics import median
import struct
import subprocess
import tempfile

MESSAGE = b'Trames init\n'
TOKEN = b'M5armEL0' + struct.pack('<II', 0, 4096)
# ESR exception class, fault status code and FAR.
DENIED = {
    1: (0x24, 14, 0x400000),  # supervisor block
    2: (0x24, 7, 0x200000),   # PROT_NONE
    3: (0x24, 7, 0x200000),   # after munmap
    4: (0x20, 15, 0x200000),  # UXN
    5: (0x24, 15, 0x201000),  # write after RX
}


def run(runner, image, selector=0, negative=False):
    calls = 4096
    result = subprocess.run([runner, image], capture_output=True, text=True, timeout=8)
    out = result.stdout

    def row(label):
        return tuple(int(v, 0) for v in re.search(rf'^{label} (.*)$', out, re.M)[1].split())

    if result.returncode:
        raise ValueError(f'{selector}: {result.returncode} {out} {result.stderr}')
    code, count, faults, stack, ns = row('RESULT')
    esr, pc, far = row('FAULT')
    output = bytes.fromhex(re.search(r'^OUTPUT (.*)$', out, re.M)[1])
    if not 0 < stack < 65536 or not ns:
        raise ValueError(out)
    if negative:
        if (code, count, faults, output) != (0x4d350063, calls + 10, 7, b''):
            raise ValueError(f'missing Q31 failure: {out}')
    elif selector == 6:
        if ((code, count, faults) != (0x4d350025, calls + 12 + 128 * 256, 7)
                or not output.startswith(MESSAGE) or esr or pc or far):
            raise ValueError(f'bad timing result: {out[:300]}')
        freq, *ticks = struct.unpack('<385Q', output[len(MESSAGE):])
        scale = 1e9 / (256 * freq)
        return [[(ticks[i + offset] - ticks[i]) * scale for i in range(0, 384, 3)]
                for offset in (1, 2)]
    elif selector:
        if (code != 0xbad2 or (esr >> 26, esr & 63, far) != DENIED[selector]
                or bool(esr & 64) != (selector == 5) or output
                or not (pc == far if selector == 4 else 0x180000 <= pc < 0x181000)):
            raise ValueError(f'bad denial {selector}: {out}')
    elif (code, count, faults, output, esr, pc, far) != (0x4d350025, calls + 11, 7, MESSAGE, 0, 0, 0):
        raise ValueError(f'bad user result: {out}')
    return ns, stack


def exercise(args, directory):
    if args.native:
        result = subprocess.run([args.native.resolve()], capture_output=True, timeout=8)
        if result.returncode != 37 or result.stdout != MESSAGE:
            raise ValueError(f'bad native execution: {result}')
        print('native passed', flush=True)
    runner = args.runner.resolve()
    images = [args.integer, args.simd, args.clobber, args.negative]
    data = [path.read_bytes() for path in images]
    if (any(len(b) != 4 << 20 or b.count(TOKEN) != 1 for b in data)
            or len({b[0x11f000:0x170000] for b in data}) != 1):
        raise ValueError('different boot inputs')
    path = directory / 'test.ram'
    for image, ram in zip(images[:3], data):
        ns, stack = run(runner, image)
        scratch = bytearray(ram)
        for selector in DENIED:
            struct.pack_into('<I', scratch, ram.index(TOKEN) + 8, selector)
            path.write_bytes(scratch)
            run(runner, path, selector)
        print(image, 'passed', ns, stack, len(DENIED), flush=True)
    run(runner, args.negative, negative=True)
    print('lost Q31 upper half detected', flush=True)
    if not args.samples:
        return
    times = [[], []]
    for n in range(args.samples):
        for variant in (n % 2, 1 - n % 2):
            scratch = bytearray(data[variant])
            struct.pack_into('<I', scratch, scratch.index(TOKEN) + 8, 6)
            struct.pack_into('<Q', scratch, 0x11f008, 1)
            path.write_bytes(scratch)
            times[variant].append(run(runner, path, selector=6))
    for name, series in zip(['integer', 'simd'], times):
        for i, kind in enumerate(['entry', 'gettid']):
            values = [median(row[i]) for row in series]
            all_batches = sorted(v for row in series for v in row[i])
            n = len(all_batches)
            print(name, kind, 'ns', 'median', median(values), 'max', max(values),
                  'batch_p95', all_batches[(95*n - 1)//100],
                  'batch_p99', all_batches[(99*n - 1)//100], 'boots', values)


if __name__ == '__main__':
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument('--native', type=Path)
    parser.add_argument('--samples', type=int, default=0)
    for arg in ['runner', 'integer', 'simd', 'negative', 'clobber']:
        parser.add_argument(arg, type=Path)
    with tempfile.TemporaryDirectory() as temp:
        exercise(parser.parse_args(), Path(temp))
