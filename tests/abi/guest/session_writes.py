#!/usr/bin/env python3
# SPDX-License-Identifier: GPL-3.0-or-later
"""Verify joined hardware writes or shared-mm execution without monitor services."""
import argparse
from pathlib import Path
import re
import subprocess
import tempfile

from arm_session import build, pack
from arm_session_check import capture
from session_probes import build_probes


def verify_mm(data, cpus):
    """The final exit of each CPU is mandatory. Any earlier service is unexpected."""
    header, code, out, err = capture(data.replace(b'\r\n', b'\n'))
    if (code, out, err) != (0, b'', b''):
        raise ValueError(('shared mm probe', code, out[:160], err[:160]))
    concurrent, = re.findall(rb'^MM concurrent=(\d+)$', header, re.M)
    if (int(concurrent) > 0) != (cpus > 1):
        raise ValueError(('unexpected concurrent root use', cpus, concurrent))
    arm = re.findall(rb'^MONITOR cpu=(\d+) returns=(\d+)$', header, re.M)
    kvm = re.findall(rb'^KVM_RUN=(\d+) ', header, re.M)
    whpx = re.findall(rb'^WHvRunVirtualProcessor=(\d+) ', header, re.M)
    if sum(bool(r) for r in (arm, kvm, whpx)) != 1:
        raise ValueError('missing or ambiguous monitor records')
    if arm and sorted(int(cpu) for cpu, _ in arm) != list(range(cpus)):
        raise ValueError(('missing or duplicate CPU', arm))
    entries = kvm or whpx or [count for _, count in arm]
    if cpus < 1 or list(map(int, entries)) != [1] * cpus:
        raise ValueError(('expected only terminal monitor returns', cpus, entries))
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
    parser.add_argument('--shared-mm', action='store_true',
                        help='run CLONE_VM, COW and revocation without external services')
    mode = parser.add_mutually_exclusive_group(required=True)
    mode.add_argument('--image', type=Path)
    mode.add_argument('--monitor', type=Path)
    mode.add_argument('--verify', type=Path)
    args = parser.parse_args()
    def check(data):
        if args.shared_mm:
            return verify_mm(data, args.cpus)
        return verify(data)

    if args.verify:
        return check(args.verify.read_bytes())
    with tempfile.TemporaryDirectory() as tmp:
        directory = Path(tmp)
        kernel = build(directory, args.amd64, args.cpus, write_probe=True)
        name = 'session_mm' if args.shared_mm else 'session_writes'
        user, = build_probes(directory, args.amd64, (name,))
        image = args.image or directory / 'writes.ram'
        image.write_bytes(pack(kernel, user))
        if args.monitor:
            run = subprocess.run([args.monitor.resolve(), image, '--capture', '25'],
                                 capture_output=True, timeout=30, check=True)
            check(run.stdout)


if __name__ == '__main__':
    main()
