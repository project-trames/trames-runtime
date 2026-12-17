#!/usr/bin/env python3
# SPDX-License-Identifier: GPL-3.0-or-later
"""Desktop Session regression for the Firefox workload used by arm_render.py."""
import argparse
import io
import os
from pathlib import Path
import subprocess
import tarfile
import time

from arm_firefox import APP, volume
from arm_render import verify


def fixture(root, fonts, tools, output):
    with tarfile.open(fileobj=io.BytesIO(volume(root))) as src, \
            tarfile.open(output, 'w:gz', compresslevel=1) as dst:
        for f in src:
            dst.addfile(f, src.extractfile(f) if f.isfile() else None)
        dst.add(fonts / 'etc/fonts', './etc/fonts')
        dst.add(root / 'usr/share/fontconfig', './usr/share/fontconfig')
        dst.add(Path(__file__).with_name('arm_render.html'), './render.html')
        for name in ('dash', 'base64', 'cat', 'env'):
            dst.add(tools / 'usr/bin' / name, './usr/bin/' + name)
        link = tarfile.TarInfo('./usr/bin/sh')
        link.type = tarfile.SYMTYPE
        link.linkname = 'dash'
        dst.addfile(link)
        for name, contents in [('etc/passwd', b'root:x:0:0:root:/tmp:/bin/sh\n'),
                               ('etc/group', b'root:x:0:\n')]:
            item = tarfile.TarInfo('./' + name)
            item.size = len(contents)
            dst.addfile(item, io.BytesIO(contents))


def test(args):
    cli = str(args.runner.resolve())
    name = args.environment
    guest = ['--kernel', 'guest', '--offline', '--cpus', str(args.cpus),
             '--memory-mib', str(args.memory_mib)]
    live = ([cli, 'env', 'exec', name, '-T'] if os.name == 'nt'
            else [cli, '-e', name, 'exec']) + ['--']
    path = '/tmp/render-' + os.urandom(12).hex() + '.png'
    browser = '/' + APP + '/firefox-esr'
    env = ['/usr/bin/env', '-i', 'HOME=/tmp', 'TMPDIR=/tmp', 'MOZ_HEADLESS=1',
           'PATH=/bin:/usr/bin', 'PWD=/tmp']
    cmd = live + env + [browser, '--no-remote', '--headless', '--window-size', '960,540',
                        '--screenshot', path, 'file:///render.html']

    def control(op, *options):
        subprocess.run([cli, 'env', op, name, *options], input=b'', check=True, timeout=45)

    control('start', *guest)
    try:
        version = subprocess.check_output(live + [browser, '--version'], input=b'', timeout=25)
        if not version.startswith(b'Mozilla Firefox ') or not version.strip().endswith(b'esr'):
            raise RuntimeError(version)
        print(version.decode().strip(), flush=True)
        start = time.monotonic()
        deadline = start + args.timeout
        with subprocess.Popen(cmd, stdin=subprocess.DEVNULL) as proc:
            try:
                # Rendering and shutdown are independent. Read the file while
                # Firefox is alive as well as after an early process exit.
                while True:
                    left = deadline - time.monotonic()
                    if left <= 0:
                        raise TimeoutError('no complete screenshot before deadline')
                    done = proc.poll() is not None
                    data = subprocess.run(live + ['/bin/sh', '-c',
                                          'test -s "$1" && exec /bin/cat "$1"', 'read', path],
                                          input=b'', capture_output=True, timeout=left)
                    if data.returncode == 0 and data.stdout.endswith(b'IEND\xaeB`\x82'):
                        verify(data.stdout)
                        args.output.write_bytes(data.stdout)
                        print('verified PNG', len(data.stdout), 'observed after',
                              round(time.monotonic() - start, 3), 's', flush=True)
                        break
                    if done:
                        raise RuntimeError(('missing screenshot', proc.returncode, data.stderr[-256:]))
                    try:
                        proc.wait(timeout=0.25)
                    except subprocess.TimeoutExpired:
                        pass
                try:
                    code = proc.wait(timeout=max(0, deadline - time.monotonic()))
                except subprocess.TimeoutExpired:
                    raise TimeoutError('screenshot verified but Firefox did not exit') from None
                if code:
                    raise RuntimeError(('Firefox exit', code))
                print('clean exit observed after', round(time.monotonic() - start, 3), 's')
            finally:
                if proc.poll() is None:
                    proc.kill()
    finally:
        control('stop')


if __name__ == '__main__':
    parser = argparse.ArgumentParser(description=__doc__)
    commands = parser.add_subparsers(dest='mode', required=True)
    build = commands.add_parser('fixture', help='use the ARM64 Debian trees from arm_render.py')
    for option in ('root', 'fonts', 'tools', 'output'):
        build.add_argument(option, type=Path)
    check = commands.add_parser('test', help='use an imported and stopped test instance')
    check.add_argument('runner', type=Path)
    check.add_argument('environment')
    check.add_argument('output', type=Path)
    check.add_argument('--cpus', type=int, default=4)
    check.add_argument('--memory-mib', type=int, default=1024)
    check.add_argument("--timeout", type=float, default=60)
    args = parser.parse_args()
    if args.mode == 'fixture':
        fixture(args.root, args.fonts, args.tools, args.output)
    else:
        test(args)
