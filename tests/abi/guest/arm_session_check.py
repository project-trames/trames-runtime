# SPDX-License-Identifier: GPL-3.0-or-later
"""Run the distribution through the production Session and a supplied VM monitor."""
import argparse
from pathlib import Path
import platform
import struct
import re
import subprocess
import tempfile

from arm_alpine import distribution_cases, ENV, files, native, INTERP
from arm_session import filesystem, launch, pack, payload, sized

# Keep the original distribution probes, including exact stdout and exit status.
EXTRA = [
    ('pipe', 'printf "a\\nb\\n" | /bin/busybox tr a-z A-Z | /bin/cat', b'A\nB\n', b'', 0),
    ('child', '(exit 23) & p=$!; wait "$p"; echo "$?"', b'23\n', b'', 0),
    ('exec', 'exec /bin/busybox printf "%s\\n" replaced', b'replaced\n', b'', 0),
    ('modify', 'cd /tmp && echo data > one && /bin/busybox ln one two && '
               'echo second >> two && /bin/rm two && /bin/cat one', b'data\nsecond\n', b'', 0),
    ('stderr', 'echo hello; echo problem >&2; exit 12', b'hello\n', b'problem\n', 12),
    ('preempt', 'n=0; while [ "$n" -lt 20000 ]; do n=$((n+1)); done; echo "$n"',
     b'20000\n', b'', 0),
    ('streams', '/bin/cat; echo end >&2', bytes(range(256)) * 256, b'end\n', 0),
]


def capture(data):
    header = re.search(rb'^CAPTURE (\d+) (\d+) (\d+)\n', data, re.M)
    if not header:
        raise ValueError(('missing Session result', data[:600]))
    code, out, err = map(int, header.groups())
    body = data[header.end():]
    if code > 255 or len(body) != out + err:
        raise ValueError(('invalid Session result', header.groups(), len(body)))
    return data[:header.start()], code, body[:out], body[out:]


def run_capture(monitor, ram):
    run = subprocess.run([monitor, ram, '--capture'], capture_output=True, timeout=25)
    if run.returncode:
        raise ValueError((run.returncode, run.stdout[:600], run.stderr[:600]))
    return capture(run.stdout), run.stderr


def check(monitor, ram, expected):
    (header, code, out, err), monitor_err = run_capture(monitor, ram)
    if (out, err, code) != expected:
        raise ValueError((code, len(out), len(err), out[:240], err[:240], monitor_err[:320]))
    return header.decode().splitlines()[-1]


def alpine(rootfs, amd64=False):
    root = filesystem(rootfs)
    cases = [(name, argv, stdin, stdout, b'', code) for name, argv, stdin, stdout, code in distribution_cases(amd64)]
    cases += [(name, ['/bin/sh', '-c', script], out if name == 'streams' else b'', out, err, code)
              for name, script, out, err, code in EXTRA]
    return root, cases


def amd64_probes(directory):
    binary = payload(directory, amd64=True, probe=True).read_bytes()
    root = sized(b'probe') + struct.pack('<QQQqQ', 0o755, 0, 0, 0, 1) + sized(binary)
    probes = [('kernel-read', 'r', 139), ('kernel-write', 'w', 139), ('kernel-exec', 'x', 139),
              ('unmapped', 'm', 139), ('ro', 'p', 139), ('nx', 'n', 139), ('ud2', 'i', 132),
              ('ud2-resume', 'u', 0), ('int3', 't', 133), ('divide', 'd', 136),
              ('preempt-fp', 's', 0)]
    return root, [(name, ['/probe', arg], b'', b'', b'', code) for name, arg, code in probes]


def debian(rootfs, probe, memfd):
    import arm_debian
    from arm_memfd import CASES as MEMFD
    programs = arm_debian.PROGRAMS
    files = {'usr/bin/probe': probe.read_bytes(), 'sample': arm_debian.SAMPLE}
    cases = [(name, ['/bin/' + program, *args], stdin, stdout, b'', code)
             for name, (program, *args), stdin, stdout, code in arm_debian.CASES]
    if memfd:
        files['usr/bin/memfd'] = memfd.read_bytes()
        cases += [('memfd-' + MEMFD[k], ['/bin/memfd', k], b'', b'', b'', 0)
                  for k in 'mf']
    data = arm_debian.userspace(rootfs, programs,
                                (arm_debian.LD, 'libc.so.6', 'libtinfo.so.6'), files)
    with tempfile.TemporaryDirectory() as tmp:
        source = Path(tmp) / 'debian.tar'
        source.write_bytes(data)
        return filesystem(source), cases


def suite(kernel, monitor, root, cases, selected):
    if selected and not set(selected) <= {item[0] for item in cases}:
        raise ValueError('unknown case')
    failed = []
    with tempfile.TemporaryDirectory() as directory:
        ram = Path(directory) / 'session.ram'
        for name, argv, stdin, stdout, stderr, code in cases:
            if selected and name not in selected:
                continue
            env = [f'{k}={v}' for k, v in ENV.items()]
            if name == 'abi':
                env.append('GLIBC_TUNABLES=glibc.pthread.rseq=0')
            ram.write_bytes(pack(kernel, launch(root, argv, env, stdin)))
            try:
                result = check(monitor, ram, (stdout, stderr, code))
                field = {'sleep': 'idle', 'preempt': 'preempt', 'preempt-fp': 'preempt'}.get(name)
                if field and not re.search(rf' {field}=[1-9][0-9]* ', result):
                    raise ValueError(f'missing {field} in {result}')
                print(name, result, flush=True)
            except (ValueError, subprocess.TimeoutExpired) as error:
                failed.append(name)
                print('FAIL', name, error, flush=True)
    if failed:
        raise SystemExit(f'failed: {failed}')


if __name__ == '__main__':
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument('rootfs', type=Path, nargs='?')
    parser.add_argument('--amd64-probes', action='store_true')
    parser.add_argument('--debian-probe', type=Path)
    parser.add_argument('--memfd', type=Path)
    parser.add_argument('--native', action='store_true')
    parser.add_argument('--kernel', type=Path)
    parser.add_argument('--monitor', type=Path)
    parser.add_argument('--case', action='append')
    args = parser.parse_args()
    if args.amd64_probes:
        if not args.kernel or not args.monitor or args.rootfs or args.native:
            parser.error('--amd64-probes needs only --kernel and --monitor')
        with tempfile.TemporaryDirectory() as directory:
            suite(args.kernel, args.monitor.resolve(), *amd64_probes(Path(directory)), args.case)
        raise SystemExit(0)
    if not args.rootfs:
        parser.error('provide a root filesystem')
    if args.native:
        with tempfile.TemporaryDirectory() as directory:
            temp = Path(directory)
            if args.debian_probe:
                import arm_debian
                import arm_memfd
                args.root = args.rootfs
                args.probe = args.debian_probe
                (temp / 'sample').write_bytes(arm_debian.SAMPLE)
                arm_debian.check(args, temp, None, arm_debian.CASES)
                if args.memfd:
                    args.probe = args.memfd
                    for k in 'mf':
                        arm_memfd.native(args, k)
            else:
                amd64 = platform.machine() == 'x86_64'
                interp = '/lib/ld-musl-x86_64.so.1' if amd64 else INTERP
                binaries, _, _ = files(args.rootfs, temp, interp)
                native(temp, binaries, amd64)
    if args.kernel and args.monitor:
        with args.kernel.open('rb') as f:
            amd64 = f.read(20)[18:20] == b'\x3e\x00'
        inputs = (debian(args.rootfs, args.debian_probe, args.memfd)
                  if args.debian_probe else alpine(args.rootfs, amd64))
        suite(args.kernel, args.monitor.resolve(), *inputs, args.case)
    elif not args.native:
        parser.error('provide --kernel and --monitor, or --native')
