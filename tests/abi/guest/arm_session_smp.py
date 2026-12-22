#!/usr/bin/env python3
# SPDX-License-Identifier: GPL-3.0-or-later
"""Exercise the original Linux Session with native Linux thread tests."""
import argparse
from pathlib import Path
import re
import struct
import subprocess
import tempfile

from arm_session import pack, payload, launch, filesystem
from arm_session_check import capture, check
from session_probes import build_probes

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


def verify_cpus(header, count, all_cpus):
    rows = [tuple(map(int, row)) for row in re.findall(
        rb'^CPU (\d+) entries=(\d+) faults=(\d+) preempt=(\d+) idle=(\d+)$', header, re.M)]
    if count < 2 or [r[0] for r in rows] != list(range(count)):
        raise ValueError(('missing processor', header))
    if all_cpus:
        # After root migration a CPU can spend its entire slice executing
        # already populated translations. Faults belong to the workload.
        if not all(entries >= preempt > 0 for _, entries, _, preempt, _ in rows):
            raise ValueError(('missing execution or preemption', rows))
        totals, = re.findall(rb'^Session exit=\d+ faults=(\d+) preempt=(\d+) ', header, re.M)
        faults = sum(r[2] for r in rows)
        if not faults or tuple(map(int, totals)) != (faults, sum(r[3] for r in rows)):
            raise ValueError(('incorrect fault or preemption accounting', totals, rows))
    return rows


def run_vm(monitor, ram, expected, all_cpus=False, entropy=False):
    result = subprocess.run([monitor, ram, '--capture'], timeout=25, capture_output=True)
    if result.returncode:
        raise ValueError((result.returncode, result.stdout[:640], result.stderr[:512]))
    header, code, body, err = capture(result.stdout)
    if code != expected or err or (not entropy and body):
        raise ValueError((code, body[:120], err[:120], result.stderr[:512]))
    with ram.open('rb') as f:
        f.seek(0x100000 + 128)
        count, = struct.unpack('<Q', f.read(8))
    rows = verify_cpus(header, count, all_cpus)
    if entropy:
        pages = {body[i:i+4096] for i in range(0, len(body), 4096)}
        if len(body) != 4 * 16384 or len(pages) != 16 or bytes(4096) in pages:
            raise ValueError('expected distinct nonzero entropy pages')
    print(code, rows, flush=True)


def scripts():
    return {
        'entropy': ' '.join('head -c 16384 /dev/urandom &' for _ in range(4)) + ' wait',
        # Fork and reap concurrently. Both sides touch the live limits
        # directory while the parent retains its original limit.
        'pipeline': 'ulimit -Sn 256 || exit 1; for i in 1 2 3 4 5 6 7 8; do '
                    '(ulimit -Sn 128 && ulimit -Sn) | /bin/busybox tr 8 9 | /bin/cat '
                    '|| exit 2; done; ulimit -Sn',
    }


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument('--kernel', type=Path)
    parser.add_argument('--monitor', type=Path)
    parser.add_argument('--native', action='store_true')
    parser.add_argument('--amd64', action='store_true')
    parser.add_argument('--threads', type=Path, help='prebuilt native thread ELF')
    parser.add_argument('--rootfs', type=Path, help='also test Alpine device reads and pipelines')
    parser.add_argument('--rights', type=Path, help='prebuilt native Unix descriptor transfer ELF')
    parser.add_argument('--locks', type=Path, help='prebuilt native record lock ELF')
    parser.add_argument('--transfer', type=Path, help='prebuilt native file transfer ELF')
    parser.add_argument('--case', action='append', choices=list(CASES) + ['rights', 'locks', 'transfer', 'entropy', 'pipeline'])
    args = parser.parse_args()
    if not args.native and not (args.kernel and args.monitor):
        parser.error('provide --native or both --kernel and --monitor')
    if args.case and set(args.case) & {'entropy', 'pipeline'} and (not args.rootfs or args.native):
        parser.error('Alpine cases need a VM and --rootfs')
    with tempfile.TemporaryDirectory() as tmp:
        temp = Path(tmp)
        ram = temp / 'session.ram'
        failures = []
        user = None
        for name in [*CASES, 'rights', 'locks', 'transfer']:
            if args.case and name not in args.case:
                continue
            if name in ('rights', 'locks', 'transfer'):
                probe = getattr(args, name) or build_probes(temp, args.amd64, ('session_' + name,))[0]
                program, code = probe.read_bytes(), 0
            else:
                if user is None:
                    user = bytearray((args.threads or payload(temp, args.amd64, threads=True)).read_bytes())
                    offset = user.index(b'M5thread') + 8
                mode, waves, rounds, code = CASES[name]
                struct.pack_into('<III', user, offset, waves, rounds, mode)
                program = bytes(user)
            print(name, end=' ', flush=True)
            try:
                if args.native:
                    tool = temp / name
                    tool.write_bytes(program)
                    tool.chmod(0o700)
                    result = subprocess.run([tool], cwd=temp, timeout=25, capture_output=True)
                    if result.returncode != (-11 if code == 139 else code) or result.stdout or result.stderr:
                        raise ValueError((result.returncode, result.stderr[:240]))
                    print(result.returncode)
                else:
                    ram.write_bytes(pack(args.kernel, program))
                    run_vm(args.monitor.resolve(), ram, code, name == 'rotate')
            except (ValueError, subprocess.TimeoutExpired) as error:
                print('FAIL', error, flush=True)
                failures.append(name)
        if not args.native and args.rootfs:
            root = filesystem(args.rootfs)
            for name, command in scripts().items():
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
