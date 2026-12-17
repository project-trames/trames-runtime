#!/usr/bin/env python3
# SPDX-License-Identifier: GPL-3.0-or-later
"""Measure raw syscall and hot descriptor costs. Validate page-table reuse separately."""
import argparse
import json
from pathlib import Path
import re
import struct
import subprocess
import tempfile

from arm_session import pack
from arm_session_check import capture
from session_probes import build_probes


def timings(out):
    if len(out) != 48:
        raise ValueError('missing return timings')
    pid, pid_ns, tid, tid_ns, pairs, pair_ns = struct.unpack('<6Q', out)
    if (pid, tid, pairs) != (4096, 4096, 1024) or min(pid_ns, tid_ns, pair_ns) == 0:
        raise ValueError('invalid return series')
    return dict(getpid=pid_ns/pid, gettid=tid_ns/tid, eventfd_pair=pair_ns/pairs)


def verify(data, *, require_reuse=False):
    header, code, out, err = capture(data)
    if code or err:
        raise ValueError(('return probe', code, err[:160]))
    result = dict(ns_per_op=timings(out))
    roots = re.findall(rb'^ROOTS installs=(\d+) returns=(\d+)$', header, re.M)
    if not roots and not require_reuse:
        return result
    if len(roots) != 1:
        raise ValueError('missing or duplicate root statistics')
    installs, returns = map(int, roots[0])
    entries = re.findall(rb'^CPU \d+ entries=(\d+) ', header, re.M)
    if entries and sum(map(int, entries)) != installs + returns:
        raise ValueError('root statistics disagree with CPU entries')
    # Counts include timer expiry, signal frames, blocked reads and startup.
    # Reject a per-trap reload without imposing any wall-clock threshold.
    if not installs or returns <= installs or installs + returns < 2*4096 + 2*1024 + 2*128:
        raise ValueError(('insufficient direct returns', installs, returns))
    result.update(installs=installs, returns=returns)
    return result


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument('--kernel', type=Path)
    parser.add_argument('--require-reuse', action='store_true',
                        help='require a kernel built with session_write_probe')
    action = parser.add_mutually_exclusive_group(required=True)
    action.add_argument('--verify', type=Path)
    action.add_argument('--image', type=Path)
    action.add_argument('--monitor', type=Path)
    args = parser.parse_args()
    if args.verify:
        data = args.verify.read_bytes()
    else:
        if not args.kernel:
            parser.error('--kernel is required when building an image')
        with args.kernel.open('rb') as kernel:
            amd64 = struct.unpack_from('<H', kernel.read(20), 18)[0] == 62
        with tempfile.TemporaryDirectory() as tmp:
            directory = Path(tmp)
            probe, = build_probes(directory, amd64, ('session_returns',))
            image = args.image or directory / 'returns.ram'
            image.write_bytes(pack(args.kernel, probe.read_bytes(), 128 << 20))
            if args.image:
                return
            data = subprocess.run([args.monitor.resolve(), image, '--capture', '20'],
                                  capture_output=True, check=True, timeout=25).stdout
    print(json.dumps(verify(data, require_reuse=args.require_reuse)))


if __name__ == '__main__':
    main()
