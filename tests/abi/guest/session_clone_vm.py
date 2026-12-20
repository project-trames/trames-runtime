# SPDX-License-Identifier: GPL-3.0-or-later
"""Check concurrent mm owners and compare Session heap peaks using the same ELF."""
import argparse
import hashlib
from pathlib import Path
import struct
import subprocess
import tempfile

from session_handoff import configure
from session_probes import build_probes
from session_sparse import run


def verify(case, code, payload, err):
    n, = case
    total = n * (n + 1) // 2
    if code or err or payload != struct.pack('<3Q', n, total, total + n):
        raise ValueError(('CLONE_VM', n, code, err[:128], payload[:64]))


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument('--kernel', type=Path, action='append', default=[])
    parser.add_argument('--monitor', type=Path)
    parser.add_argument('--amd64', action='store_true')
    parser.add_argument('--native', action='store_true', help='execute on a same-ISA Linux host')
    parser.add_argument('--peers', nargs='+', type=int, default=[1, 2, 8, 32, 33, 64, 65, 128])
    args = parser.parse_args()
    if bool(args.kernel) != bool(args.monitor) or not (args.kernel or args.native):
        parser.error('supply --native or --kernel with --monitor')
    if not all(0 < count <= 0x7fffffff for count in args.peers):
        parser.error('peer counts must be positive and fit a Linux futex wake count')
    with tempfile.TemporaryDirectory() as tmp:
        work = Path(tmp)
        image, = build_probes(work, args.amd64, ('session_clone_vm',))
        body = image.read_bytes()
        ids = [hashlib.sha256(path.read_bytes()).hexdigest() for path in args.kernel]
        print('kernel elf peers ram heap reserved peak')
        for n in args.peers:
            elf = configure(body, b'MMowners', n)
            digest = hashlib.sha256(elf).hexdigest()
            if args.native:
                image.write_bytes(elf)
                child = subprocess.run([image], capture_output=True, timeout=45)
                verify((n,), child.returncode, child.stdout, child.stderr)
                print('native', digest, n, '-', '-', '-', '-', flush=True)
            for kernel, version in zip(args.kernel, ids):
                data = run(work, kernel, args.monitor, (n,), elf, validate=verify)
                print(version, digest, n, *data, flush=True)


if __name__ == '__main__':
    main()
