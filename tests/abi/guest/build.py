#!/usr/bin/env python3
# SPDX-License-Identifier: GPL-3.0-or-later
"""Run the original Linux amd64 workload ELFs under the production Session."""
import argparse
from pathlib import Path

from arm_session import build, pack, payload

WORKLOADS = ('memory', 'threads', 'preempt', 'sleep', 'parallel', 'shared',
             'handoff', 'deadlines', 'deferred', 'elastic', 'pressure', 'init')


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument('output', type=Path)
    parser.add_argument('--cpus', type=int, default=1)
    parser.add_argument('--avx', action='store_true', help='require user AVX in the supplied workload')
    parser.add_argument('--boot-probe', choices=['arena', 'guard', 'pause'])
    inputs = parser.add_mutually_exclusive_group()
    inputs.add_argument('--program', type=Path)
    for name in WORKLOADS:
        inputs.add_argument('--' + name, dest='workload', action='store_const', const=name)
    args = parser.parse_args()
    args.output.mkdir(parents=True, exist_ok=True)
    kernel = build(args.output, True, args.cpus, boot_probe=args.boot_probe)
    user = args.program or payload(args.output, True, workload=args.workload, avx=args.avx)
    image = args.output / ((args.workload or 'program') + '.ram')
    image.write_bytes(pack(kernel, user))
    print(image)


if __name__ == '__main__':
    main()
