#!/usr/bin/env python3
# SPDX-License-Identifier: GPL-3.0-or-later
"""Boot an intact standalone code-server release on a fresh production Session disk."""
import argparse
from pathlib import Path
import re
import statistics
import struct
import subprocess
import tempfile

from arm_code_acceptance import check_output
from arm_code_server import CONFIG, ENV, LIBS, VERSION
from arm_code_service import TCP, command
from arm_debian import userspace
from arm_session import HERE, filesystem, launch, pack
from arm_session_check import capture

CASES = {
    'version': (['--version'], b'v24.21.0\n'),
    'javascript': (['-p', "process.arch+' '+(6*7)"], b'arm64 42\n'),
    'compute': (['-e', "function sum(n){let s=0;for(let i=0;i<n;i++)s+=i;return s}"
                   "let s=0;for(let j=0;j<5000;j++)s+=sum(1000);console.log(s)"], b'2497500000\n'),
    'event-loop': (['-e', "setTimeout(()=>console.log('tick'),1)"], b'tick\n'),
    'interfaces': (['-e', "const os=require('node:os');for(let i=0;i<4;i++){"
                     "const lo=os.networkInterfaces().lo;"
                     "for(const cidr of ['127.0.0.1/8','::1/128'])"
                     "if(!lo.some(a=>a.internal&&a.cidr===cidr&&a.mac==='00:00:00:00:00:00'))"
                     "throw Error(JSON.stringify(lo))}console.log('loopback ok')"], b'loopback ok\n'),
    'worker': (['-e', "require('fs').stat('/tmp',(e,b)=>{if(e)throw e;console.log(b.isDirectory())})"],
               b'true\n'),
    'spawn': (['-e', "const c=require('node:child_process').spawnSync(process.execPath,['--version']);"
               "if(c.error)throw c.error;if(c.status!==0||c.stderr.length)throw Error(c.stderr);"
               "process.stdout.write(c.stdout)"], b'v24.21.0\n'),
    'thread': (['-e', "const {Worker}=require('worker_threads');"
                "const w=new Worker(\"require('worker_threads').parentPort.postMessage(42)\",{eval:true});"
                "w.on('message',m=>console.log(m))"], b'42\n'),
}

HOME = '/root'


def installation(folder, debian, package, amd64):
    base = folder / 'debian.tar'
    base.write_bytes(userspace(debian, ('dash',), (*LIBS, 'libutil.so.1'), {
        'etc/config.yaml': CONFIG,
        'etc/passwd': b'root:x:0:0:root:/root:/bin/sh\n',
        'etc/group': b'root:x:0:\n',
        'etc/hosts': b'127.0.0.1 localhost\n::1 localhost\n',
    }, directories=('root', 'root/workspace'), amd64=amd64))
    return filesystem(base) + filesystem(package)


def cases(amd64, *, prefix='', home=HOME, config='/etc/config.yaml'):
    workspace = home + '/workspace'
    arch = 'amd64' if amd64 else 'arm64'
    root = prefix + '/code-server-' + VERSION.split()[0].decode() + '-linux-' + arch
    node = root + '/lib/node'
    env = dict(ENV, HOME=home, TMPDIR='/tmp', SHELL='/bin/dash')
    yield 'version', [node, root, '--version', '--config', config], env, b'', VERSION
    for name, (args, expected) in CASES.items():
        if amd64 and name == 'javascript':
            expected = b'x64 42\n'
        yield 'node-' + name, [node, *args], env, b'', expected
    yield 'concurrent-open', [node, '-e', (HERE / 'session_open.js').read_text()], env, b'', (
        b'independent concurrent opens 512\n')
    sqlite = (HERE / 'arm_sqlite.js').read_text()
    for phase, expected in [('seed', b'commit and rollback ok\n'), ('verify', b'readback ok\n')]:
        args = [node, '--no-warnings', '-e', sqlite, phase, workspace + '/probe.db']
        yield 'sqlite-' + phase, args, env, b'', expected
    terminal = (HERE / 'arm_terminal.js').read_text()
    yield 'terminal', [node, '-e', terminal, root, workspace], env, b'', b'terminal and watch ok\n'
    for transport in ('unix', *TCP):
        argv, stdin, service = command('persist', transport, root=root, home=home, config=config)
        yield transport, argv, dict(service, CHECK_SHUTDOWN='1', TEST_READY_MS='120000', TEST_STAGES='1'), stdin, None
        argv, stdin, check = command('check-persistence', transport, root=root, home=home, config=config)
        argv[-1] += """
assert.equal(require('node:fs').readFileSync(process.env.HOME + '/workspace/editor.txt', 'utf8'), '41\\n');
const profile = process.env.HOME + '/.local/share/code-server/extensions/extensions.json';
assert.ok(Array.isArray(JSON.parse(require('node:fs').readFileSync(profile, 'utf8'))));
console.log('workspace and extensions recovered');
"""
        yield transport + '-reopen', argv, check, stdin, None


def verify(name, data, expected, committed):
    header, code, out, err = capture(data)
    return verify_output(name, code, out, err, expected, committed, header)


def verify_output(name, code, out, err, expected, committed, header=b''):
    if code or (expected is not None and (out != expected or err)):
        raise ValueError((name, code, out[-1600:], err[-1600:]))
    text = (out + b'\n' + err).decode(errors='replace')
    if expected is None:
        transport, _, reopen = name.partition('-')
        mode = 'check-persistence' if reopen else 'persist'
        marker = 'workspace and extensions recovered' if reopen else 'server stopped'
        errors = r'uv_interface_addresses|SQLITE_|ENOSPC|Failed to create default profile'
        if marker not in text.splitlines() or re.search(errors, text):
            raise ValueError((name, text))
        count = check_output(text, mode, transport)
        if reopen and count != committed:
            raise ValueError((name, 'extension count changed', committed, count))
        committed = count
    for line in header.splitlines():
        if line.startswith((b'SCHEDULE ', b'DISK ')):
            print(name, line.decode(), flush=True)
    print(name, header.decode().splitlines()[-1] if header else '', text.strip(), flush=True)
    return committed


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument('kernel', type=Path)
    parser.add_argument('monitor', type=Path)
    parser.add_argument('debian', type=Path)
    parser.add_argument('package', type=Path)
    parser.add_argument('--amd64', action='store_true')
    parser.add_argument('--memory', type=int, default=3072, help='RAM grant in MiB')
    parser.add_argument('--timeout', type=int, default=240, help='seconds per boot')
    parser.add_argument('--compare', type=Path, action='append',
                        help='compare IPv4 boots with another kernel on the initialized disk, repeatable')
    parser.add_argument('--cycles', type=int,
                        help='repeat IPv4 boots on the same volume, rotating any comparison kernels')
    args = parser.parse_args()
    if args.cycles is not None and args.cycles < 1:
        parser.error('use a positive number of cycles')
    with tempfile.TemporaryDirectory() as tmp:
        folder = Path(tmp)
        ram = folder / 'boot.ram'
        workloads = {name: (argv, env, stdin, expected)
                     for name, argv, env, stdin, expected in cases(args.amd64)}

        def boot(kernel, name, committed):
            argv, env, stdin, expected = workloads[name]
            fresh = name == 'version'
            image = installation(folder, args.debian, args.package, args.amd64) if fresh else b''
            payload = launch(image, argv, [f'{k}={v}' for k, v in env.items()], stdin, reopen=not fresh)
            del image
            ram.write_bytes(pack(kernel, payload, args.memory << 20))
            del payload
            run = subprocess.run([args.monitor, ram, '--capture', str(args.timeout),
                                  '--init-disk' if fresh else '--disk', folder / 'store'],
                                 timeout=args.timeout + 15, capture_output=True)
            if run.returncode:
                raise ValueError((name, run.returncode, run.stdout[-500:], run.stderr))
            return verify(name, run.stdout, expected, committed), capture(run.stdout)[0]

        committed = None
        if not args.compare and args.cycles is None:
            for name in workloads:
                committed, _ = boot(args.kernel, name, committed)
            return

        kernels = [*(args.compare or []), args.kernel]
        if len(set(k.resolve() for k in kernels)) != len(kernels):
            parser.error('provide distinct kernels')
        for name in ('version', 'terminal', 'tcp4'):
            committed, _ = boot(args.kernel, name, committed)
        with ram.open('rb') as f:
            f.seek(0x100000 + 128)
            cpus, = struct.unpack('<Q', f.read(8))
        samples = {k: [] for k in kernels}
        for i in range(len(kernels) * (args.cycles or 1)):
            offset = i % len(kernels)
            for kernel in kernels[offset:] + kernels[:offset]:
                print('round', i + 1, kernel, flush=True)
                committed, header = boot(kernel, 'tcp4', committed)
                if len(re.findall(rb'^CPU [0-9]+ entries=', header, re.M)) != (cpus if cpus > 1 else 0):
                    raise ValueError('different CPU counts or missing CPU reports')
                line = header.splitlines()[-1]
                samples[kernel].append(tuple(int(re.search(rb'\b' + field + rb'=(\d+)', line)[1])
                                             for field in (b'ns', b'faults', b'preempt')))
        boot(args.kernel, 'tcp4-reopen', committed)
        for kernel, rows in samples.items():
            ns, faults, preempt = map(statistics.median, zip(*rows))
            print(kernel, 'samples', len(rows), 'median_ms', ns / 1e6,
                  'median_faults', faults, 'median_preempt', preempt)


if __name__ == '__main__':
    main()
