#!/usr/bin/env python3
# SPDX-License-Identifier: GPL-3.0-or-later
"""Measure real timer delivery and check same-CPU sleeper progress."""
import argparse
from pathlib import Path
import re
import statistics
import struct
import subprocess
import tempfile

from arm_session import pack
from arm_session_check import capture
from session_probes import build_probes


def verify(data, baseline=False):
    header, code, out, err = capture(data)
    if code or err or len(out) != 512:
        raise ValueError((code, out[:120], err[:120]))
    elapsed = sorted(struct.unpack('<64Q', out))
    # Measure the guest's monotonic interval including syscall costs. Host
    # descheduling can affect the tail, so never assert a wall-time ceiling.
    if elapsed[0] < 2_000_000:
        raise ValueError(('early wake', elapsed[0]))
    print('sleep_ns median', statistics.median(elapsed), 'p95', elapsed[60], 'max', elapsed[-1])
    if baseline:
        return
    raw = int(re.search(rb' preempt=(\d+) ', header.splitlines()[-1])[1])
    schedule = re.search(rb'^SCHEDULE renew=(\d+) cap=(\d+) ', header, re.M)
    if schedule is None:
        raise ValueError('missing timer breakdown')
    renewed, capped = map(int, schedule.groups())
    # The residency limit alone must not account for all the handoffs.
    if not 0 < renewed < raw or capped >= raw - renewed:
        raise ValueError((raw, renewed, capped))
    print('timer', raw, 'renewed', renewed, 'worker_returns', raw - renewed, 'cap', capped)


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument('kernel', type=Path)
    output = parser.add_mutually_exclusive_group(required=True)
    output.add_argument('--monitor', type=Path)
    output.add_argument('--image', type=Path)
    parser.add_argument('--baseline', action='store_true',
                        help='compare sleep times with a kernel predating the scheduling counters')
    args = parser.parse_args()
    with args.kernel.open('rb') as f:
        amd64 = struct.unpack_from('<H', f.read(20), 18)[0] == 62
    with tempfile.TemporaryDirectory() as tmp:
        folder = Path(tmp)
        probe, = build_probes(folder, amd64, ('session_quantum',))
        image = args.image or folder / 'quantum.ram'
        image.write_bytes(pack(args.kernel, probe.read_bytes()))
        if args.monitor:
            run = subprocess.run([args.monitor.resolve(), image, '--capture', '30'],
                                 timeout=35, capture_output=True, check=True)
            verify(run.stdout, args.baseline)


if __name__ == '__main__':
    main()
