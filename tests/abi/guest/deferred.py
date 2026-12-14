#!/usr/bin/env python3
# SPDX-License-Identifier: GPL-3.0-or-later
"""Require a scheduling point after a timer interrupted a transferred syscall."""
import argparse
from pathlib import Path
import re
import struct
import subprocess


def check(runner, path):
    ram = path.read_bytes()
    if (struct.unpack_from('<Q', ram, 0x11f030)[0] != 1
            or struct.unpack_from('<Q', ram, 0x11f048)[0] != 256):
        raise ValueError('requires --smp --deferred')
    result = subprocess.run([runner, path], capture_output=True, text=True, timeout=8)
    s = result.stdout
    if (result.returncode or re.findall(r'result=(0x\w+)', s) != ['0x4d350100', '0x4d350000']
            or re.findall(r'^(?:KVM_RUN|WHvRunVirtualProcessor)=(\d+) ', s, re.M) != ['1', '1']
            or re.findall(r'^REMOTE (.*)$', s, re.M) != ['2 1 2 0']
            or re.findall(r'^BALANCE (.*)$', s, re.M) != ['0 0 1']
            or not re.search(r'^TIMER \d+ 0 0$', s, re.M)):
        raise ValueError(f'{path}: {result.returncode} {s[-900:]} {result.stderr[-250:]}')
    alloc, freed, _ = map(int, re.search(r'^HEAP (.*)$', s, re.M)[1].split())
    if alloc != freed:
        raise ValueError('unbalanced heap')


if __name__ == '__main__':
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument('--native', type=Path)
    parser.add_argument('runner', type=Path)
    parser.add_argument('images', nargs='+', type=Path)
    args = parser.parse_args()
    if args.native:
        subprocess.run([args.native.resolve()], check=True, timeout=8)
        print('native passed', flush=True)
    for image in args.images:
        for _ in range(8):
            check(args.runner.resolve(), image)
        print(image, '8 deferred transfers passed', flush=True)
