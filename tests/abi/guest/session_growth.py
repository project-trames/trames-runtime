#!/usr/bin/env python3
# SPDX-License-Identifier: GPL-3.0-or-later
"""Run the production Session kernel with a partially backed RAM aperture."""
import argparse
from pathlib import Path
import re
import subprocess
import tempfile

from arm_session import build, pack
from arm_session_check import capture
from session_probes import build_probes

INITIAL = 128 << 20
CAPACITY = 288 << 20


def image(kernel, payload):
    return pack(kernel, payload, INITIAL, max_memory=CAPACITY)


def verify(data):
    header, code, out, err = capture(data)
    if (code, out, err) != (0, b'', b''):
        raise ValueError(('memory extension', code, out[:128], err[:128]))
    match = re.search(rb'^RAM_EXTENT initial=(\d+) capacity=(\d+) mapped=(\d+) published=(\d+)$',
                      header, re.M)
    if not match or tuple(map(int, match.groups())) != (INITIAL, CAPACITY, CAPACITY, CAPACITY):
        raise ValueError(('unexpected RAM grant', header[:640]))
    print(header.decode().strip())


if __name__ == '__main__':
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument('--amd64', action='store_true')
    action = parser.add_mutually_exclusive_group(required=True)
    action.add_argument('--image', type=Path)
    action.add_argument('--monitor', type=Path)
    action.add_argument('--verify', type=Path)
    args = parser.parse_args()
    if args.verify:
        verify(args.verify.read_bytes())
    else:
        with tempfile.TemporaryDirectory() as tmp:
            folder = Path(tmp)
            probe, = build_probes(folder, args.amd64, ('session_growth',))
            path = args.image or folder / 'growth.ram'
            path.write_bytes(image(build(folder, args.amd64, 4), probe))
            if args.monitor:
                run = subprocess.run([args.monitor.resolve(), path, '--capture', '45'],
                                     capture_output=True, timeout=50, check=True)
                verify(run.stdout)
