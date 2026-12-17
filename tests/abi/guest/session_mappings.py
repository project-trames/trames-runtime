#!/usr/bin/env python3
# SPDX-License-Identifier: GPL-3.0-or-later
"""Check Linux mapping edits and report guest translation cost."""
import argparse
from pathlib import Path
import re
import struct
import tempfile

from arm_session import pack
from arm_session_check import check
from session_probes import build_probes


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument('kernel', type=Path)
    output = parser.add_mutually_exclusive_group(required=True)
    output.add_argument('--monitor', type=Path)
    output.add_argument('--image', type=Path)
    args = parser.parse_args()
    with args.kernel.open('rb') as kernel:
        amd64 = struct.unpack_from('<H', kernel.read(20), 18)[0] == 62
    with tempfile.TemporaryDirectory() as tmp:
        folder = Path(tmp)
        probe, = build_probes(folder, amd64, ('session_mappings',))
        image = args.image or folder / 'maps.ram'
        image.write_bytes(pack(args.kernel, probe.read_bytes()))
        if args.monitor:
            result = check(args.monitor.resolve(), image, (b'', b'', 0))
            print(result)
            # A full refill on each of 32 edits would cost 32 * 512 faults.
            # Allow migration on four CPUs and cold COW, but reject that loop.
            if int(re.search(r'\bfaults=(\d+)', result)[1]) >= 32 * 512 // 2:
                raise ValueError('unrelated mappings were repeatedly faulted')


if __name__ == '__main__':
    main()
