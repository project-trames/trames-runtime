#!/usr/bin/env python3
# SPDX-License-Identifier: GPL-3.0-or-later
"""Run code-server's unmodified Linux arm64 Node against Debian userland."""
import argparse
import hashlib
from pathlib import Path
import re
import subprocess
import tarfile
import tempfile

from arm_alpine import ENV, MAX_VOLUME
from arm_debian import LD, bundle, run, userspace

LIBS = (LD, 'libc.so.6', 'libm.so.6', 'libgcc_s.so.1', 'libstdc++.so.6',
        'libdl.so.2', 'libpthread.so.0')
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


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument('package', type=Path)
    parser.add_argument('root', type=Path)
    parser.add_argument('runner', type=Path)
    parser.add_argument('images', nargs='+', type=Path)
    parser.add_argument('--native', action='store_true', help='also check native arm64 Linux')
    mode = parser.add_mutually_exclusive_group()
    mode.add_argument('--case', action='append', choices=CASES)
    mode.add_argument('--sqlite', action='store_true',
                      help='test SQLite locking and persistence across two Guest boots')
    args = parser.parse_args()
    with tarfile.open(args.package) as package:
        entry, = [item for item in package if item.isfile() and item.name.endswith('/lib/node')]
        if not 0 < entry.size <= MAX_VOLUME:
            raise ValueError('invalid Node binary size')
        node = package.extractfile(entry).read()
    if node[:6] != b'\x7fELF\x02\x01' or node[16:20] != b'\x02\0\xb7\0':
        raise ValueError('expected fixed-address AArch64 Linux ELF')
    print(entry.name, len(node), hashlib.sha256(node).hexdigest(), flush=True)
    volume = userspace(args.root, (), LIBS, {'usr/bin/node': node})
    print('archive', len(volume), flush=True)
    with tempfile.TemporaryDirectory() as tmp:
        folder = Path(tmp)
        if args.sqlite:
            sqlite = Path(__file__).with_name('arm_sqlite.js').read_text()
            cases = {phase: (['--no-warnings', '-e', sqlite, phase, 'tmp/probe.db'], expected)
                     for phase, expected in [('seed', b'commit and rollback ok\n'),
                                             ('verify', b'readback ok\n')]}
            (folder / 'tmp').mkdir()
        else:
            cases = {name: CASES[name] for name in args.case or CASES}
        if args.native:
            path = folder / 'node'
            path.write_bytes(node)
            path.chmod(0o700)
            for name in cases:
                argv, expected = cases[name]
                result = subprocess.run([path, *argv], cwd=folder, env=ENV, timeout=15,
                                        capture_output=True, check=True)
                if (result.stdout, result.stderr) != (expected, b''):
                    raise ValueError(result)
                print('native', name, expected, flush=True)
        for index, image in enumerate(args.images):
            disk = (folder / f"disk-{index}", "1048576") if args.sqlite else (folder / "disk", "8192")
            print(image, flush=True)
            for name in cases:
                argv, expected = cases[name]
                ram = bundle(image, volume, ['/usr/bin/node', *argv], b'')
                # libuv probes io_uring_setup and falls back to epoll.
                # Require the exact probe result, including an empty set for --version.
                missing = () if name == 'version' else (425,)
                try:
                    result = run(args.runner, folder / 'boot.ram', ram, expected, 0x4d350000,
                                 disk, expected_missing=missing)
                except ValueError as error:
                    # Keep a failed V8 startup visible without dumping a hex stack trace.
                    report = error.args[0]
                    if isinstance(report, subprocess.CompletedProcess) and report.stdout:
                        out = re.sub(r'^OUTPUT ([0-9a-f]*)$', lambda m: bytes.fromhex(
                            m[1]).decode(errors='replace'), report.stdout, flags=re.M)
                        raise RuntimeError(f'{name} failed ({report.returncode})\n{out}') from None
                    raise
                print('guest', name, expected, *result, 'ENOSYS', *missing, flush=True)


if __name__ == '__main__':
    main()
