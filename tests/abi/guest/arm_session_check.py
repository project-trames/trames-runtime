# SPDX-License-Identifier: GPL-3.0-or-later
"""Run the distribution through the production Session and a supplied VM monitor."""
import argparse
from pathlib import Path
import re
import subprocess
import tempfile

from arm_alpine import CASES, ENV, files, native
from arm_session import filesystem, launch, pack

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


def check(monitor, ram, expected):
    run = subprocess.run([monitor, ram, '--capture'], capture_output=True, timeout=25)
    header = re.search(rb'^CAPTURE (\d+) (\d+) (\d+)\n', run.stdout, re.M)
    if run.returncode or not header:
        raise ValueError((run.returncode, run.stdout[:600], run.stderr[:600]))
    code, out, err = map(int, header.groups())
    body = run.stdout[header.end():]
    if len(body) != out + err or (body[:out], body[out:], code) != expected:
        raise ValueError((code, out, err, body[:240], body[out:out+240], run.stderr[:320]))
    return run.stdout[:header.start()].decode().splitlines()[-1]


def alpine(rootfs):
    root = filesystem(rootfs)
    cases = [(name, argv, stdin, stdout, b'', code) for name, argv, stdin, stdout, code in CASES]
    cases += [(name, ['/bin/sh', '-c', script], out if name == 'streams' else b'', out, err, code)
              for name, script, out, err, code in EXTRA]
    return root, cases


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
                field = {'sleep': 'idle', 'preempt': 'preempt'}.get(name)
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
    parser.add_argument('rootfs', type=Path)
    parser.add_argument('--debian-probe', type=Path)
    parser.add_argument('--memfd', type=Path)
    parser.add_argument('--native', action='store_true')
    parser.add_argument('--kernel', type=Path)
    parser.add_argument('--monitor', type=Path)
    parser.add_argument('--case', action='append')
    args = parser.parse_args()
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
                binaries, _, _ = files(args.rootfs, temp)
                native(temp, binaries)
    if args.kernel and args.monitor:
        inputs = (debian(args.rootfs, args.debian_probe, args.memfd)
                  if args.debian_probe else alpine(args.rootfs))
        suite(args.kernel, args.monitor.resolve(), *inputs, args.case)
    elif not args.native:
        parser.error('provide --kernel and --monitor, or --native')
