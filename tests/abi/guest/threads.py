#!/usr/bin/env python3
# SPDX-License-Identifier: GPL-3.0-or-later
"""Exercise slot reuse, bounded wake, broadcast and exit with live waiters."""
import argparse
from pathlib import Path
import re
import struct
import subprocess
import sys
import tempfile

sys.path.insert(0, str(Path(__file__).resolve().parent))
from memory import invoke


def native(program):
    data = subprocess.check_output([program.resolve()], timeout=8)
    waves, full, first, rest = struct.unpack('<4I', data)
    print(program, waves, full, first, rest, flush=True)
    # Native tasks can still be between publishing readiness and WAIT.
    if waves != 64 or full > waves or first > waves * 5 or first + rest > waves * 15:
        raise ValueError('unexpected native progress')


def exercise(runner, source):
    ram = bytearray(source.read_bytes())
    token = b'M4threads' + struct.pack('<II', 64, 0)
    if ram.count(token) != 1:
        raise ValueError('expected a guest-threads image')
    offset = ram.index(token) + len(b'M4threads')
    with tempfile.TemporaryDirectory() as directory:
        path = Path(directory) / 'threads.ram'
        warm = None
        cases = ((1, 0, 0), (2, 0, 0), (64, 0, 0), (1024, 0, 0), (1, 1, 0),
                 (1024, 0, 1), (4, 2, 1), (1, 3, 0))
        for waves, mode, preempt in cases:
            struct.pack_into('<Q', ram, 0x11f030, int(not preempt))
            struct.pack_into('<II', ram, offset, waves, mode)
            path.write_bytes(ram)
            result = invoke(runner, path, 0x4d350000)
            output = bytes.fromhex(re.findall(r'^OUTPUT ([0-9a-f]+)$', result, re.M)[0])
            counts = struct.unpack('<4I', output)
            allocated, freed, peak = map(
                int, re.findall(r'^HEAP (\d+) (\d+) (\d+)$', result, re.M)[0])
            fired = int(re.findall(r'^TIMER \d+ \d+ (\d+)$', result, re.M)[0])
            print(source, waves, mode, counts, allocated, freed, peak, fired, flush=True)
            if bool(fired) != bool(preempt):
                raise ValueError('unexpected preemption mode')
            waits, wakes, expired, *rest = map(int, re.search(r'^FUTEX (.*)$', result, re.M)[1].split())
            outstanding = 15 if mode in (1, 3) else 0
            if (waits != wakes + expired + outstanding or any(rest)
                    or (not preempt and waits < waves * 15)
                    or (mode == 2 and expired != waves * 16)):
                raise ValueError('unexpected wait accounting')
            if allocated != freed or not 0 < peak <= 128 * 1024:
                raise ValueError('unexpected heap accounting')
            if mode == 2:
                halts = int(re.findall(r'^IDLE (\d+) ', result, re.M)[0])
                if counts != (waves, waves, 0, 16 * waves) or not halts:
                    raise ValueError('lost timeout or failed to idle')
                continue
            if preempt:
                # A time slice may expire between publishing readiness and WAIT.
                done, full, first, rest = counts
                if (done != waves or full != waves or first > waves * 5
                        or first + rest > waves * 15):
                    raise ValueError('lost task under preemption')
                continue
            expected = (0, 1, 0, 0) if mode else (waves, waves, 5 * waves, 10 * waves)
            if counts != expected:
                raise ValueError('lost task or unexpected wake count')
            # Only the fixed console setup allocates, independent of wave count.
            if warm is None:
                warm = allocated, peak
            if (allocated, peak) != warm:
                raise ValueError('allocation count or peak grew with task reuse')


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
