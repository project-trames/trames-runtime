# SPDX-License-Identifier: GPL-3.0-or-later
"""Run sparse VMA counts against one or more uninstrumented Session kernels."""
import argparse
import hashlib
from pathlib import Path
import re
import struct
import subprocess
import tempfile

from arm_session import pack
from arm_session_check import capture
from session_handoff import configure
from session_probes import build_probes

# (count, pages per mapping, number of mappings with one resident page)
CASES = ((1, 256, 0), (64, 256, 0), (512, 256, 0), (2048, 256, 0),
         (512, 262144, 0), (512, 256, 64), (512, 256, 512))


SHORT_CASES = tuple((512, pages, touched) for touched in (0, 512)
                    for pages in (1, 4, 16, 17))


def probes(work, amd64, reserved=False, *, short=False):
    elf, = build_probes(work, amd64, ('session_sparse',))
    body = elf.read_bytes()
    for case in SHORT_CASES if short else CASES:
        yield case, configure(body, b'VMAscale', *case, int(reserved))


def verify(case, code, payload, err):
    n, pages, touched = case
    expected = struct.pack('<4Q', n, 4096 * pages, touched, touched * (touched + 1) // 2)
    if code or err or payload != expected:
        raise ValueError((case, code, err[:128], payload[:64]))


def run(work, kernel, monitor, case, elf, *, validate=verify):
    ram = work / 'sparse.ram'
    ram.write_bytes(pack(kernel, elf))
    child = subprocess.run([monitor, ram, '--capture', '45'], capture_output=True,
                           timeout=55, check=True)
    header, code, payload, err = capture(child.stdout)
    validate(case, code, payload, err)
    counters = re.search(rb'^RAM bytes=(\d+) heap=(\d+) reserved=(\d+) peak=(\d+)', header, re.M)
    if not counters:
        raise ValueError(('missing RAM accounting', case))
    return tuple(map(int, counters.groups()))


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument('--kernel', type=Path, action='append', required=True)
    parser.add_argument('--monitor', type=Path, required=True)
    parser.add_argument('--amd64', action='store_true')
    parser.add_argument('--reserved', action='store_true',
                        help='start with PROT_NONE and enable just the pages under test')
    parser.add_argument('--short', action='store_true',
                        help='compare short mappings on both sides of the software projection cutoff')
    args = parser.parse_args()
    with tempfile.TemporaryDirectory() as tmp:
        work = Path(tmp)
        ids = [hashlib.sha256(kernel.read_bytes()).hexdigest() for kernel in args.kernel]
        print('kernel elf mappings pages touched ram heap reserved peak')
        for case, elf in probes(work, args.amd64, args.reserved, short=args.short):
            digest = hashlib.sha256(elf).hexdigest()
            for kernel, version in zip(args.kernel, ids):
                data = run(work, kernel, args.monitor, case, elf)
                print(version, digest, *case, *data, flush=True)


if __name__ == '__main__':
    main()
