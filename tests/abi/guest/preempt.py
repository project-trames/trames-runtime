#!/usr/bin/env python3
# SPDX-License-Identifier: GPL-3.0-or-later
"""Require repeated autonomous handoffs in a CPU-bound Linux program."""
import argparse
from pathlib import Path
import re
import struct
import subprocess
import sys

sys.path.insert(0, str(Path(__file__).resolve().parent))
from memory import invoke


def check(data):
    turns, parent, child = struct.unpack('<3Q', data)
    if turns != 64 or min(parent, child) < 32:
        raise ValueError('lost user progress')


def exercise(runner, source):
    result = invoke(runner, source, 0x4d350000)
    check(bytes.fromhex(re.findall(r'^OUTPUT ([0-9a-f]+)$', result, re.M)[0]))
    hz, ticks, fired = map(int, re.findall(r'^TIMER (\d+) (\d+) (\d+)$', result, re.M)[0])
    ns = int(re.findall(r'^CLOCK (\d+) ', result, re.M)[0])
    print(source, hz, ticks, fired, ns, flush=True)
    # Each exchange requires a different CPU owner. The last user exit
    # can switch back to the parent without another interrupt.
    if not hz or ticks != (hz + 3999) // 4000 or fired < 63 or not ns:
        raise ValueError('unexpected local timer activity')


if __name__ == '__main__':
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument('--native', type=Path)
    parser.add_argument('runner', type=Path)
    parser.add_argument('images', nargs='+', type=Path)
    args = parser.parse_args()
    if args.native:
        check(subprocess.check_output([args.native.resolve()], timeout=8))
        print('native passed', flush=True)
    for image in args.images:
        for _ in range(5):
            exercise(args.runner.resolve(), image)
