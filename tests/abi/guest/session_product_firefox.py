#!/usr/bin/env python3
# SPDX-License-Identifier: GPL-3.0-or-later
"""Desktop Session regression for the Firefox workload used by arm_render.py."""
import argparse
from contextlib import contextmanager
import hashlib
import io
import json
import os
from pathlib import Path
import runpy
import shlex
import subprocess
import tarfile
import threading
import time

from arm_debian import executable_arch
from arm_firefox import APP, volume
from arm_render import verify

BROWSER = '/' + APP + '/firefox-esr'
ENV = ['HOME=/tmp', 'TMPDIR=/tmp', 'PATH=/bin:/usr/bin', 'MOZ_HEADLESS=1', 'PWD=/tmp']


def render(path):
    return [BROWSER, '--headless', '--no-remote', '--window-size', '960,540',
            '--screenshot', path, 'file:///render.html']


def version(line):
    if not line.startswith(b'Mozilla Firefox ') or not line.strip().endswith(b'esr'):
        raise RuntimeError(line)
    print(line.decode().strip(), flush=True)


def save(png, output):
    verify(png)
    output.write_bytes(png)
    print('SHA256', hashlib.sha256(png).hexdigest(), flush=True)


def image(args):
    """Use the same browser and page on monitors without a resident launcher."""
    from arm_session import filesystem, launch, pack
    memory = args.memory_mib << 20
    path = '/tmp/render.png'
    script = (f'cd /tmp && {BROWSER} --version >&2 && '
              f'{shlex.join(render(path))} && exec /bin/cat {path}')
    user = launch(filesystem(args.rootfs, memory), ['/bin/sh', '-ec', script], ENV, b'')
    args.output.write_bytes(pack(args.kernel, user, memory))


def read_capture(args):
    from arm_session_check import capture
    header, code, png, err = capture(args.capture.read_bytes())
    print(header.decode().strip())
    if code:
        raise RuntimeError(('Firefox guest command', code, err[-1024:]))
    first, _, diagnostics = err.partition(b'\n')
    version(first)
    print(diagnostics.decode(errors='replace').strip())
    save(png, args.output)


def fixture(root, fonts, tools, output, package=None):
    arch = executable_arch(root / APP / 'firefox-esr')
    programs = ('dash', 'base64', 'cat', 'env')
    for name in programs:
        if executable_arch(tools / 'usr/bin' / name) != arch:
            raise ValueError(f'{name} does not match {arch} Firefox')
    with tarfile.open(fileobj=io.BytesIO(volume(root))) as src, \
            tarfile.open(output, 'w:gz', compresslevel=1) as dst:
        for f in src:
            dst.addfile(f, src.extractfile(f) if f.isfile() else None)
        dst.add(fonts / 'etc/fonts', './etc/fonts')
        dst.add(root / 'usr/share/fontconfig', './usr/share/fontconfig')
        dst.add(Path(__file__).with_name('arm_render.html'), './render.html')
        if package:
            from arm_interactive import add_workload
            add_workload(dst, package, arch)
        for name in programs:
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


class ExecChannel:
    """Transport Marionette frames over the existing desktop binary exec pipes."""
    def __init__(self, process):
        self.process = process

    def __enter__(self):
        return self

    def __exit__(self, exc_type, exc, traceback):
        try:
            self.process.stdin.close()
        except BrokenPipeError:
            # A write during close can fail after the original Marionette
            # disconnect. Preserve that failure, but never hide a failed flush.
            if exc_type is None:
                raise

    def recv(self, size):
        return self.process.stdout.read1(size)

    def sendall(self, data):
        self.process.stdin.write(data)
        self.process.stdin.flush()


class MeasuredChannel(ExecChannel):
    """The synchronous client sends one command after reading each whole reply."""
    def __init__(self, process, start):
        super().__init__(process)
        self.start = start
        self.frames = [dict(command='greeting', sent=0, begin=0, received=0)]

    def now(self):
        return round((time.monotonic() - self.start) * 1e6)

    def sendall(self, data):
        _, serial, command, _ = json.loads(data.split(b':', 1)[1])
        if serial != len(self.frames):
            raise ValueError('out-of-order Marionette request')
        self.frames.append(dict(command=command, sent=len(data), received=0, begin=self.now()))
        super().sendall(data)

    def recv(self, size):
        data = super().recv(size)
        frame = self.frames[-1]
        frame['end'] = self.now()
        frame['received'] += len(data)
        return data


def interactive(args, live):
    from arm_interactive import exercise, verify_browser
    tests = Path(__file__).resolve().parents[2]
    marionette = runpy.run_path(str(tests / 'acceptance/release/guest.py'))['Marionette']
    output = args.output
    output.mkdir(parents=True, exist_ok=True)
    log = output / 'browser.log'
    command = live + ['/usr/bin/env', '-i'] + ENV + ['/usr/bin/node', '/server.js', '--stdio']
    phases = getattr(args, 'phases', False)
    if phases:
        # Use the same instrumented server on existing imported volumes.
        source = Path(__file__).with_name('arm_interactive.js').read_text()
        command[-2:] = ['-e', source, '--', '--stdio', '--phases']
    start = time.monotonic()
    if phases and hasattr(time, 'CLOCK_MONOTONIC'):
        # POSIX monitors use CLOCK_MONOTONIC. Python's monotonic clock on
        # macOS can have a different origin. Keep the offset uncertainty.
        anchor = time.clock_gettime_ns(time.CLOCK_MONOTONIC)
        bracket = round((time.monotonic() - start) * 1e9)
    with log.open('wb') as console, subprocess.Popen(command, stdin=subprocess.PIPE,
                                                    stdout=subprocess.PIPE, stderr=console) as proc:
        # A single deadline covers startup, pipe I/O and graceful browser exit.
        watchdog = threading.Timer(args.timeout, proc.kill)
        watchdog.start()
        try:
            channel = MeasuredChannel(proc, start) if phases else ExecChannel(proc)
            client = marionette(None, connection=channel)
            result = exercise(None, start, output, client=client, timeout=args.timeout,
                              correlate=bool(os.getenv('TRAMES_WHPX_SAMPLE_FILE')))
            if proc.wait():
                raise RuntimeError(('interactive Firefox', proc.returncode))
            result['exec_exit_s'] = time.monotonic() - start
        finally:
            watchdog.cancel()
            if proc.poll() is None:
                proc.kill()
    lines = log.read_text(errors='replace').splitlines()
    if phases:
        trace, = [line.split(' ', 1)[1] for line in lines if line.startswith('FIREFOX_PHASES ')]
        result['phases'] = dict(frames=channel.frames, server=json.loads(trace))
        if hasattr(time, 'CLOCK_MONOTONIC'):
            result['phases']['start_ns'] = [anchor - bracket, anchor]
    (output / 'result.json').write_text(json.dumps(result))
    verify_browser(result, output, lines)
    print('verified keyboard, wheel, both scroll passes, image burst and exit')


@contextmanager
def running(args):
    """Own the lifetime of an already imported, stopped test environment."""
    cli = str(args.runner.resolve())
    name = args.environment
    options = [] if args.hosted else [
        '--kernel', 'guest', '--offline',
        '--cpus', str(args.cpus if args.cpus is not None else 4),
        '--memory-mib', str(args.memory_mib if args.memory_mib is not None else 1024),
    ]
    live = ([cli, 'env', 'exec', name, '-T', '--cwd', '/tmp'] if os.name == 'nt'
            else [cli, '-e', name, 'exec']) + ['--']

    def control(op, *options):
        subprocess.run([cli, 'env', op, name, *options], input=b'', check=True, timeout=45)

    control('start', *options)
    try:
        yield live
    finally:
        control('stop')


def test(args):
    with running(args) as live:
        if args.interactive:
            return interactive(args, live)
        path = '/tmp/render-' + os.urandom(12).hex() + '.png'
        cmd = live + ['/usr/bin/env', '-i'] + ENV + render(path)
        version(subprocess.check_output(live + [BROWSER, '--version'], input=b'', timeout=25))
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
                        save(data.stdout, args.output)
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


if __name__ == '__main__':
    parser = argparse.ArgumentParser(description=__doc__)
    commands = parser.add_subparsers(dest='mode', required=True)
    build = commands.add_parser('fixture', help='use matching Debian arm64 or amd64 trees')
    for option in ('root', 'fonts', 'tools', 'output'):
        build.add_argument(option, type=Path)
    build.add_argument('--package', type=Path, help='include Node from a matching code-server release and the interactive pages')
    packer = commands.add_parser('image', help='build a standalone monitor image from the fixture')
    for option in ('kernel', 'rootfs', 'output'):
        packer.add_argument(option, type=Path)
    packer.add_argument('--memory-mib', type=int, default=2048)
    reader = commands.add_parser('verify', help='check binary monitor --capture output')
    reader.add_argument('capture', type=Path)
    reader.add_argument('output', type=Path)
    check = commands.add_parser('test', help='use an imported and stopped test instance')
    check.add_argument('runner', type=Path)
    check.add_argument('environment')
    check.add_argument('output', type=Path)
    check.add_argument('--hosted', action='store_true',
                       help='use the default Hosted launch with the environment preconfigured offline')
    check.add_argument('--cpus', type=int, help='Guest CPU count (default 4)')
    check.add_argument('--memory-mib', type=int, help='Guest memory grant (default 1024 MiB)')
    check.add_argument('--interactive', action='store_true', help='run the Node workload, output is a directory')
    check.add_argument('--timeout', type=float)
    args = parser.parse_args()
    if args.mode == 'fixture':
        fixture(args.root, args.fonts, args.tools, args.output, args.package)
    elif args.mode == 'image':
        image(args)
    elif args.mode == 'verify':
        read_capture(args)
    else:
        if args.hosted and (args.cpus is not None or args.memory_mib is not None):
            parser.error('configure Hosted resources on the test environment before starting')
        if args.timeout is None:
            args.timeout = 150 if args.interactive else 60
        test(args)
