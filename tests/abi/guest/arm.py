#!/usr/bin/env python3
# SPDX-License-Identifier: GPL-3.0-or-later
"""Build an identical AArch64 boot image for HVF and KVM."""
import argparse
from pathlib import Path
from arm_session import build, pack, payload


if __name__ == '__main__':
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument('output', type=Path)
    parser.add_argument('--cpus', type=int, default=1)
    parser.add_argument('--boot-probe', choices=['arena', 'guard', 'pause'])
    args = parser.parse_args()
    args.output.mkdir(parents=True, exist_ok=True)
    kernel = build(args.output, cpus=args.cpus, boot_probe=args.boot_probe)
    for name in ('arm', 'threads'):
        image = args.output / (name + '.ram')
        image.write_bytes(pack(kernel, payload(args.output, threads=name == 'threads')))
        print(image)
