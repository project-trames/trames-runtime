#!/usr/bin/env python3
# SPDX-License-Identifier: GPL-3.0-or-later
"""Verify joined writes, shared-mm execution and local random output."""
import argparse
from pathlib import Path
import re
import subprocess
import tempfile

from arm_session import build, pack
from arm_session_check import capture
from session_probes import build_probes


def verify_internal(data, cpus, *, reseed=False):
    """One terminal return per CPU, plus the explicitly requested reseed test."""
    header, code, out, err = capture(data.replace(b'\r\n', b'\n'))
    if (code, out, err) != (0, b'', b''):
        raise ValueError(('internal probe', code, out[:160], err[:160]))
    verify_monitor_returns(header, cpus, reseed=reseed)
    return header


def monitor_returns(header, cpus):
    arm = re.findall(rb'^MONITOR cpu=(\d+) returns=(\d+)$', header, re.M)
    kvm = re.findall(rb'^KVM_RUN=(\d+) ', header, re.M)
    whpx = re.findall(rb'^WHvRunVirtualProcessor=(\d+) ', header, re.M)
    if sum(bool(r) for r in (arm, kvm, whpx)) != 1:
        raise ValueError('missing or ambiguous monitor records')
    if arm and sorted(int(cpu) for cpu, _ in arm) != list(range(cpus)):
        raise ValueError(('missing or duplicate CPU', arm))
    entries = kvm or whpx or [count for _, count in arm]
    if cpus < 1 or len(entries) != cpus or any(int(n) < 1 for n in entries):
        raise ValueError(('invalid monitor records', cpus, entries))
    return list(map(int, entries))


def verify_monitor_returns(header, cpus, *, reseed=False):
    entries = monitor_returns(header, cpus)
    expected = [1] * cpus
    if reseed and cpus > 0:
        expected[0] += 1
    if sorted(entries) != sorted(expected):
        raise ValueError(('unexpected monitor returns', expected, entries))


def verify_uaccess(data, cpus):
    header = verify_internal(data, cpus)
    row, = re.findall(rb'^UACCESS from_user=(\d+) to_user=(\d+)$', header, re.M)
    copied = tuple(map(int, row))
    if not all(copied):
        raise ValueError(('missing current-mm transfers', copied))
    print(header.decode().strip())


def verify_mm(data, cpus):
    header = verify_internal(data, cpus)
    concurrent, = re.findall(rb'^MM concurrent=(\d+)$', header, re.M)
    if (int(concurrent) > 0) != (cpus > 1):
        raise ValueError(('unexpected concurrent root use', cpus, concurrent))
    print(header.decode().strip())


def verify(data):
    header, code, out, err = capture(data)
    if (code, out, err) != (0, b'', b''):
        raise ValueError(('writer probe', code, out[:160], err[:160]))
    row, = re.findall(rb'^WRITES candidates=(\d+) marked=(\d+)$', header, re.M)
    candidates, marked = map(int, row)
    # 513 distinct initial stores, 16 sparse writes through alternating aliases,
    # one in the child, one after mprotect, one after truncate and regrowth.
    if marked != 513 + 16 + 3 or candidates < marked:
        raise ValueError(('unexpected joined write count', candidates, marked))
    edits, = re.findall(rb'^MAPPINGS edits=(\d+) kicks=\d+$', header, re.M)
    if not int(edits):
        raise ValueError('all anonymous edits fell back to a full mm join')
    # This single task visits every leaf again after affinity migration.
    # Exclude the initial fill. Later CPUs together must not need another
    # complete walk of the 513 data pages. Stack, code, COW and explicit
    # protection faults are still expected.
    faults = [int(v) for v in re.findall(rb'^CPU [0-9]+ entries=[0-9]+ faults=([0-9]+)', header, re.M)]
    if faults and sum(faults) - max(faults) >= 513:
        raise ValueError(('repeated translation of migrated working set', faults))
    print(header.decode().strip())


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument('--amd64', action='store_true')
    parser.add_argument('--cpus', type=int, default=4)
    workload = parser.add_mutually_exclusive_group()
    workload.add_argument('--uaccess', action='store_true',
                          help='exercise bounded user copies, faults and revocation on the current mm')
    workload.add_argument('--shared-mm', action='store_true',
                          help='run CLONE_VM, COW and revocation without external services')
    workload.add_argument('--entropy', action='store_true',
                          help='check local getrandom and fork without mid-run monitor returns')
    workload.add_argument('--reseed', action='store_true',
                          help='sleep 61 seconds and check one physical reseed')
    mode = parser.add_mutually_exclusive_group(required=True)
    mode.add_argument('--image', type=Path)
    mode.add_argument('--monitor', type=Path)
    mode.add_argument('--verify', type=Path)
    args = parser.parse_args()

    def check(data):
        if args.entropy or args.reseed:
            return print(verify_internal(data, args.cpus, reseed=args.reseed).decode().strip())
        if args.uaccess:
            return verify_uaccess(data, args.cpus)
        if args.shared_mm:
            return verify_mm(data, args.cpus)
        return verify(data)

    if args.verify:
        return check(args.verify.read_bytes())
    with tempfile.TemporaryDirectory() as tmp:
        directory = Path(tmp)
        kernel = build(directory, args.amd64, args.cpus, write_probe=True)
        name = 'session_mm' if args.shared_mm else 'session_writes'
        if args.uaccess:
            name = 'session_uaccess'
        if args.entropy:
            name = 'session_entropy'
        if args.reseed:
            name = 'session_reseed'
        user, = build_probes(directory, args.amd64, (name,))
        image = args.image or directory / 'writes.ram'
        image.write_bytes(pack(kernel, user))
        if args.monitor:
            seconds = 90 if args.reseed else 25
            run = subprocess.run([args.monitor.resolve(), image, '--capture', str(seconds)],
                                 capture_output=True, timeout=seconds + 5, check=True)
            check(run.stdout)


if __name__ == '__main__':
    main()
