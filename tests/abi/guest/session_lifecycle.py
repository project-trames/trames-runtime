#!/usr/bin/env python3
# SPDX-License-Identifier: GPL-3.0-or-later
"""Run Linux process, pidfd, wait and scheduling probes with a production Session."""
import argparse
from pathlib import Path
import struct
import subprocess
import tempfile

from arm_alpine import ENV, INTERP, files
from arm_debian import SAMPLE
from arm_session import filesystem, launch, pack, sized
from arm_session_check import check, run_capture
from session_probes import build_probes

CASES = [
    ('status', '/bin/true; echo $?; /bin/false; echo $?', b'0\n1\n'),
    ('private', 'v=old; (v=new; echo "$v"; exit 37); echo "$? $v"', b'new\n37 old\n'),
    ('nested', """/bin/sh -c '/bin/cat etc/alpine-release; echo "$LABEL $1"' sh ok; echo done""",
     b'3.22.6\ntrames ok\ndone\n'),
    ('recycle', 'for n in 1 2 3 4 5 6 7 8; do /bin/true || exit 4; done; echo ok', b'ok\n'),
    ('offset', 'exec 3>/tmp/out; echo one >&3; /bin/echo two >&3; echo three >&3; exec 3>&-; '
               '/bin/cat /tmp/out; echo done', b'one\ntwo\nthree\ndone\n'),
    ('cwd', '(cd /tmp; umask 077; /bin/echo private >child); /bin/cat tmp/child; echo done',
     b'private\ndone\n'),
    ('background', '/bin/sleep 0.02 & p=$!; /bin/false; echo $?; wait "$p"; echo $?', b'1\n0\n'),
    ('null', 'echo ignored >/dev/null; /bin/cat /dev/null; echo ok', b'ok\n'),
    ('replace', 'exec /bin/echo "$LABEL" replaced', b'trames replaced\n'),
]

PROBES = {
    'pidfd': ('errors', 'attributes', 'observe', 'blocking', 'remote', 'clone', 'modern',
              'invalid', 'zombie', 'signals', 'group', 'queued', 'thread', 'limit', 'fdinfo',
              'unwatched', 'wait-vfork', 'permission', 'handoff', 'x-page'),
    'scheduling': ('affinity', 'parameters', 'sched-attr', 'nice', 'group'),
    'family': ('capacity', 'leader', 'ownership', 'waiters', 'stop', 'vfork', 'recipient',
               'zombies', 'group-exit', 'many', 'asid', 'nproc', 'many-limit', 'asid-limit'),
    'process': ('signal', 'replace'),
}


def programs(folder, amd64):
    names = ['arm_' + key for key in PROBES if key != 'process' or not amd64]
    for program in build_probes(folder, amd64, names, assembly=('arm_process',)):
        group = program.name.removeprefix('arm_')
        for name in PROBES[group]:
            yield group + '-' + name, program, [] if name == 'signal' else [name]


def cases(folder, rootfs, amd64, *, pressure=False):
    env = [f'{key}={value}' for key, value in ENV.items()]
    if pressure:
        program, = build_probes(folder, amd64, ['arm_family'])
        root = probe_root(program)
        for name, arg in (('family-exhaust', 'x'), ('family-exhaust-close', 'xq'),
                          ('family-exhaust-write', 'xw')):
            yield name, launch(root, ['/bin/probe', arg], env, b''), b''
        return
    for name, program, args in programs(folder, amd64):
        yield name, launch(probe_root(program), ['/bin/probe', *args], env, b''), b''
    root = filesystem(rootfs)
    for name, script, expected in CASES:
        yield 'shell-' + name, launch(root, ['/bin/sh', '-c', script], env, b''), expected


def probe_root(program, directories=()):
    def entry(name, data=None):
        header = sized(name) + struct.pack('<QQQqQ', 0o755, 0, 0, 0, int(data is not None))
        return header if data is None else header + sized(data)

    return (b''.join(entry(d) for d in directories) + entry(b'bin') + entry(b'tmp') +
            entry(b'bin/probe', program.read_bytes()) +
            entry(b'bin/broken', b'bad executable') + entry(b'sample', SAMPLE))


def native(temp, rootfs, amd64):
    # Keep the native subset isolated from system-wide sysctls, resource
    # exhaustion, privilege changes, and the Session-specific path /bin/probe.
    interp = '/lib/ld-musl-x86_64.so.1' if amd64 else INTERP
    binaries, _, _ = files(rootfs, temp, interp)
    (temp / 'tmp').mkdir()
    (temp / 'bin').mkdir()
    (temp / 'bin/broken').write_bytes(b'bad executable')
    (temp / 'bin/broken').chmod(0o700)
    (temp / 'sample').write_bytes(SAMPLE)
    for name, program, args in programs(temp, amd64):
        if name in ('family-many-limit', 'family-asid-limit', 'family-nproc', 'pidfd-permission',
                    'pidfd-handoff', 'scheduling-group', 'process-replace'):
            continue
        subprocess.run([program, *args], cwd=temp, timeout=30, check=True)
        print('native', name, flush=True)
    loader = temp / Path(interp).name
    for path, data in zip((temp / 'busybox', loader), binaries):
        path.write_bytes(data)
        path.chmod(0o700)
    (temp / 'sh').symlink_to('busybox')
    for name, script, expected in CASES:
        for cmd in ('true', 'false', 'cat', 'echo', 'sleep', 'sh'):
            script = script.replace('/bin/' + cmd, f'{loader} {temp}/busybox {cmd}')
        script = script.replace('/tmp/out', 'tmp/out').replace('cd /tmp;', 'cd tmp;')
        result = subprocess.run([loader, temp / 'sh', '-c', script],
                                env={**ENV, 'PWD': str(temp)}, cwd=temp,
                                capture_output=True, timeout=5)
        if (result.returncode, result.stdout, result.stderr) != (0, expected, b''):
            raise ValueError(f'native {name}: {result}')
        print('native shell-' + name, flush=True)


def check_pressure(monitor, ram):
    (header, code, out, err), monitor_err = run_capture(monitor, ram)
    if code == 218 and len(err) == 24:
        first, second, wait = struct.unpack('<qqq', err)
        raise ValueError(f'fork until ENOMEM produced {first} then {second} children, wait4={wait}')
    if code or out or err:
        raise ValueError((code, out[:120], err[:120], monitor_err[:320]))
    return header.decode().splitlines()[-1]


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument('rootfs', type=Path)
    parser.add_argument('--kernel', type=Path)
    parser.add_argument('--monitor', type=Path)
    parser.add_argument('--amd64', action='store_true')
    parser.add_argument('--native', action='store_true')
    parser.add_argument('--pressure', action='store_true', help='only the bounded VM exhaustion cases')
    parser.add_argument('--memory-mib', type=int, default=512)
    parser.add_argument('--case', action='append', default=[])
    args = parser.parse_args()
    if args.native and (args.pressure or args.case or args.kernel or args.monitor):
        parser.error('--native runs the native subset separately')
    if not args.native and not (args.kernel and args.monitor):
        parser.error('Session requires --kernel and --monitor')
    with tempfile.TemporaryDirectory() as directory:
        folder = Path(directory)
        if args.native:
            return native(folder, args.rootfs, args.amd64)
        ram = folder / 'probe.ram'
        failures, seen = [], set()
        for name, user, expected in cases(folder, args.rootfs, args.amd64, pressure=args.pressure):
            if args.case and name not in args.case:
                continue
            seen.add(name)
            ram.write_bytes(pack(args.kernel, user, args.memory_mib << 20))
            try:
                result = (check_pressure(args.monitor.resolve(), ram) if args.pressure else
                          check(args.monitor.resolve(), ram, (expected, b'', 0)))
                print(name, result, flush=True)
            except (ValueError, subprocess.TimeoutExpired) as error:
                print('FAIL', name, error, flush=True)
                failures.append(name)
        if failures or set(args.case) - seen:
            raise SystemExit(f'failed {failures}, unknown {sorted(set(args.case) - seen)}')


if __name__ == '__main__':
    main()
