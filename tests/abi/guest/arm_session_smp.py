#!/usr/bin/env python3
# SPDX-License-Identifier: GPL-3.0-or-later
"""Exercise the original Linux Session using the existing native ARM64 thread tests."""
import argparse
from pathlib import Path
import re
import struct
import subprocess
import tempfile

from arm_session import pack, payload, launch, filesystem
from arm_session_check import check

# mode, waves, rounds, expected Linux exit (139 denotes SIGSEGV)
CASES = {
    'threads': (0, 8, 4, 37),
    'zero': (4, 64, 0, 37),
    'readonly': (5, 16, 0, 139),
    'none': (6, 16, 0, 139),
    'unmap': (7, 16, 0, 139),
    'rotate': (8, 1, 4, 37),
    'timeout': (17, 32, 0, 37),
}


def run_vm(monitor, ram, expected, all_cpus=False, entropy=False):
    result = subprocess.run([monitor, ram, '--capture'], timeout=25, capture_output=True)
    header, sep, output = result.stdout.partition(b'CAPTURE ')
    if result.returncode or not sep:
        raise ValueError((result.returncode, header[:640], result.stderr[:512]))
    status, body = output.split(b'\n', 1)
    code, out, err = map(int, status.split())
    if code != expected or err or len(body) != out or (not entropy and out):
        raise ValueError((status, body[:120], result.stderr[:512]))
    with ram.open('rb') as f:
        f.seek(0x100000 + 128)
        count, = struct.unpack('<Q', f.read(8))
    rows = [tuple(map(int, row)) for row in re.findall(
        rb'^CPU (\d+) entries=(\d+) faults=(\d+) preempt=(\d+) idle=(\d+)$', header, re.M)]
    if count < 2 or [r[0] for r in rows] != list(range(count)):
        raise ValueError(('missing processor', header))
    if all_cpus and not all(r[1] and r[2] and r[3] for r in rows):
        raise ValueError(('missing execution or preemption', rows))
    if entropy:
        pages = {body[i:i+4096] for i in range(0, out, 4096)}
        if out != 4 * 16384 or len(pages) != 16 or bytes(4096) in pages:
            raise ValueError('expected distinct nonzero entropy pages')
    print(code, rows, flush=True)


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument('--kernel', type=Path)
    parser.add_argument('--monitor', type=Path)
    parser.add_argument('--native', action='store_true')
    parser.add_argument('--threads', type=Path, help='prebuilt arm_threads.S ELF')
    parser.add_argument('--rootfs', type=Path, help='also test Alpine device reads and pipelines')
    parser.add_argument('--case', action='append', choices=list(CASES) + ['entropy', 'pipeline'])
    args = parser.parse_args()
    if not args.native and not (args.kernel and args.monitor):
        parser.error('provide --native or both --kernel and --monitor')
    if args.case and set(args.case) & {'entropy', 'pipeline'} and (not args.rootfs or args.native):
        parser.error('Alpine cases need a VM and --rootfs')
    with tempfile.TemporaryDirectory() as tmp:
        temp = Path(tmp)
        user = bytearray((args.threads or payload(temp, threads=True)).read_bytes())
        offset = user.index(b'M5thread') + 8
        ram = temp / 'session.ram'
        failures = []
        for name, (mode, waves, rounds, code) in CASES.items():
            if args.case and name not in args.case:
                continue
            struct.pack_into('<III', user, offset, waves, rounds, mode)
            print(name, end=' ', flush=True)
            try:
                if args.native:
                    tool = temp / name
                    tool.write_bytes(user)
                    tool.chmod(0o700)
                    result = subprocess.run([tool], cwd=temp, timeout=25, capture_output=True)
                    if result.returncode != (-11 if code == 139 else code) or result.stdout or result.stderr:
                        raise ValueError((result.returncode, result.stderr[:240]))
                    print(result.returncode)
                else:
                    ram.write_bytes(pack(args.kernel, bytes(user)))
                    run_vm(args.monitor.resolve(), ram, code, name == 'rotate')
            except (ValueError, subprocess.TimeoutExpired) as error:
                print('FAIL', error, flush=True)
                failures.append(name)
        if not args.native and args.rootfs:
            root = filesystem(args.rootfs)
            scripts = {
                'entropy': ' '.join('head -c 16384 /dev/urandom &' for _ in range(4)) + ' wait',
                # Fork and reap concurrently. Both sides touch the live limits
                # directory while the parent retains its original limit.
                'pipeline': 'ulimit -Sn 256 || exit 1; for i in 1 2 3 4 5 6 7 8; do '
                            '(ulimit -Sn 128 && ulimit -Sn) | /bin/busybox tr 8 9 | /bin/cat '
                            '|| exit 2; done; ulimit -Sn',
            }
            for name, command in scripts.items():
                if args.case and name not in args.case:
                    continue
                data = launch(root, ['/bin/sh', '-c', command], ['PATH=/bin:/usr/bin'], b'')
                ram.write_bytes(pack(args.kernel, data))
                print(name, end=' ', flush=True)
                try:
                    if name == 'entropy':
                        run_vm(args.monitor.resolve(), ram, 0, entropy=True)
                    else:
                        print(check(args.monitor.resolve(), ram, (b'129\n' * 8 + b'256\n', b'', 0)))
                except (ValueError, subprocess.TimeoutExpired) as error:
                    print('FAIL', error, flush=True)
                    failures.append(name)
        if failures:
            raise SystemExit(f'failed: {failures}')


if __name__ == '__main__':
    main()
