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
    # Tickless-alone omits periodic quantum renewals when uncontended; when
    # renewals do occur under contention, residency caps must not dominate.
    if renewed > raw or (raw > renewed and capped >= raw - renewed):
        raise ValueError((raw, renewed, capped))
    print('timer', raw, 'renewed', renewed, 'worker_returns', raw - renewed, 'cap', capped)


def verify_watchdog(code, out, err, cpus):
    """Check the monitor's failure path separately from real progress tests."""
    if code != 124 or b'CAPTURE ' in out:
        raise ValueError(('expected diagnostic timeout', code, out[-160:]))
    rows = re.findall(rb'^IDLE cpu=(\d+) kind=(\w+) seq=(\d+) start=(\d+) until=(\d+) ', err, re.M)
    if len(rows) != cpus or {int(row[0]) for row in rows} != set(range(cpus)):
        raise ValueError(('missing CPU report', err))
    if not any(kind == b'queue' and int(seq) and int(end) > int(start)
               for _, kind, seq, start, end in rows):
        raise ValueError(('missing timed queue wait', err))
    print('diagnostic timeout', cpus, 'CPU reports, timed queue wait observed')


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument('kernel', type=Path)
    output = parser.add_mutually_exclusive_group(required=True)
    output.add_argument('--monitor', type=Path)
    output.add_argument('--image', type=Path)
    parser.add_argument('--baseline', action='store_true',
                        help='compare sleep times with a kernel predating the scheduling counters')
    parser.add_argument('--watchdog', action='store_true',
                        help='check an intentional 1 s timeout with a diagnostic amd64 monitor')
    args = parser.parse_args()
    with args.kernel.open('rb') as f:
        amd64 = struct.unpack_from('<H', f.read(20), 18)[0] == 62
    if args.watchdog and (not amd64 or args.baseline):
        parser.error('--watchdog requires an amd64 kernel with idle reporting')
    with tempfile.TemporaryDirectory() as tmp:
        folder = Path(tmp)
        name = 'session_watchdog' if args.watchdog else 'session_quantum'
        probe, = build_probes(folder, amd64, (name,))
        image = args.image or folder / 'quantum.ram'
        image.write_bytes(pack(args.kernel, probe.read_bytes()))
        if args.monitor:
            seconds = 1 if args.watchdog else 30
            run = subprocess.run([args.monitor.resolve(), image, '--capture', str(seconds)],
                                 timeout=seconds + 5, capture_output=True)
            if args.watchdog:
                with image.open('rb') as ram:
                    ram.seek(0x100000 + 16 * 8)
                    cpus, = struct.unpack('<Q', ram.read(8))
                verify_watchdog(run.returncode, run.stdout, run.stderr, cpus or 1)
            else:
                run.check_returncode()
                verify(run.stdout, args.baseline)


if __name__ == '__main__':
    main()
