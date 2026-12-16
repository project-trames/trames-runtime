#!/usr/bin/env python3
# SPDX-License-Identifier: GPL-3.0-or-later
"""Exercise Firefox, code-server and the integrated shell in a single ARM Guest."""
import argparse
import contextlib
import io
import os
from pathlib import Path
import secrets
import subprocess
import tarfile
import tempfile
import time

from arm_alpine import RAM, archive_capacity, boot_header, run
from arm_browser import Marionette, archive, exercise, check_service
from arm_code_acceptance import verify
from arm_code_server import ENV, PREFIX
from arm_code_service import arguments
from arm_firefox import volume
from arm_forward import ENVIRONMENT, launch

CAPACITY = 128 << 20
# PID 1 mounts devpts and execs the server wrapper. The browser only
# receives its password at login. Do not give it the service environment.
START = """(unset PASSWORD; export MOZ_HEADLESS=1;
            exec /usr/lib/firefox-esr/firefox-esr --headless --no-remote --marionette about:blank) &
           exec "$@" """
SETUP = """const fs = require('node:fs');
           fs.mkdirSync('/tmp/work');
           fs.writeFileSync('/tmp/work/note.txt', 'seed');"""


def stage_archive(args, ram):
    # Firefox's Debian tree includes Node's glibc dependencies. Keep the
    # tar streams scoped here, even when TarInfo objects retain the archive.
    with io.BytesIO(volume(args.firefox)) as data, io.BytesIO(archive(args)) as extra:
        with tarfile.open(fileobj=data, mode='a', format=tarfile.USTAR_FORMAT) as dest:
            dest.add(args.fonts / 'etc/fonts', './etc/fonts')
            dest.add(args.firefox / 'usr/share/fontconfig', './usr/share/fontconfig')
            with tarfile.open(fileobj=extra) as src:
                for entry in src:
                    if entry.name.startswith('./usr/bin/') or entry.name == './etc/config.yaml':
                        dest.addfile(entry, src.extractfile(entry) if entry.isfile() else None)
        # Write the immutable volume once. The three boots and all images
        # only replace the launch prefix. Leave trailing padding sparse.
        with ram.open('xb') as stream, data.getbuffer() as buffer:
            stream.seek(RAM)
            stream.write(buffer)
            stream.truncate(RAM + archive_capacity(len(buffer)))
            return len(buffer)


class DiagnosticClient(Marionette):
    """Measure WebDriver round trips without recording keys or credentials."""

    def command(self, name, parameters):
        if name != 'WebDriver:PerformActions':
            return super().command(name, parameters)
        event = parameters['actions'][0]
        start = time.monotonic()
        try:
            return super().command(name, parameters)
        finally:
            print('actions', event['type'], len(event['actions']),
                  round(time.monotonic() - start, 3), flush=True)


def check(args, image, ram, length, folder):
    disk = folder / 'disk'

    def boot(argv, environ):
        # The previous runner has exited and no mapping survives. Rewrite
        # the prefix and optional argument tail, preserving the archive.
        with ram.open('r+b') as stream:
            prefix, tail = boot_header(image, length, argv, b'', environ)
            stream.write(prefix)
            stream.seek(RAM + length)
            stream.write(tail)
            stream.truncate(RAM + archive_capacity(length + len(tail)))

    env = dict(ENV, HOME='/tmp', TMPDIR='/tmp', SHELL='/bin/dash')
    password = secrets.token_hex(18)
    argv = arguments('/' + PREFIX, '/tmp/editor.sock', '/etc/config.yaml')
    argv[argv.index('--auth') + 1] = 'password'
    argv[2:4] = ['--bind-addr', '127.0.0.1:8080']
    node = argv[0]
    boot([node, '-e', SETUP], env)
    run(args.runner, ram, None, b'', 0x4d350000, (disk, str(CAPACITY)), expected_missing=(425,))
    # Linux DONTNEED can leave dirty pages behind. Finish writing only
    # this temporary archive before starting the timed browser launch.
    reclaim = hasattr(os, 'posix_fadvise') and hasattr(os, 'POSIX_FADV_DONTNEED')
    if reclaim:
        with ram.open('r+b') as stream:
            os.fsync(stream.fileno())
    boot(['/usr/bin/init', '/bin/dash', '-c', START, 'init', *argv], dict(env, PASSWORD=password))
    start = time.monotonic()

    def visit(address):
        client = (DiagnosticClient(address[1], start + 280) if args.diagnostic else
                  Marionette(address[1], start + 76))
        with client.socket:
            session = client.command('WebDriver:NewSession', {})['capabilities']
            # A live browser proves that the runner has closed boot.ram
            # and is using its own snapshot. Let Linux reclaim the extra
            # copy until the cold boot. Some filesystems ignore advice.
            if reclaim:
                with ram.open('rb') as stream, contextlib.suppress(OSError):
                    os.posix_fadvise(stream.fileno(), RAM, 0, os.POSIX_FADV_DONTNEED)
            if (session['browserName'], session['platformName']) != ('firefox', 'linux'):
                raise ValueError('unexpected browser')
            print('session', session['browserVersion'], time.monotonic() - start, flush=True)
            failure = None
            try:
                exercise(client, ('127.0.0.1', 8080), password)
            except TimeoutError as error:
                # Preserve a post-save failure and independently check the
                # edit on disk. A terminal timeout still fails acceptance.
                if not error.args or not isinstance(error.args[0], tuple) or error.args[0][0] != 'terminal':
                    raise
                failure = error
                print('terminal timeout', error, flush=True)
                client.command('WebDriver:Navigate', {'url': 'about:blank'})
                time.sleep(2)
            shutdown = client.command('Marionette:Quit', {'flags': ['eAttemptQuit']})
            if shutdown['forced'] or not shutdown['in_app']:
                raise ValueError(shutdown)
        time.sleep(2)
        return failure

    failure, fields = launch(args.runner, ram, disk, visit, port=2828, capacity=CAPACITY,
                             environment=dict(ENVIRONMENT, TRAMES_GUEST_SERVICE_TEST=(
                                 'browser-diagnostic' if args.diagnostic else 'browser')))
    script = Path(__file__).with_name('arm_code_storage.js').read_text() + """
        const read = name => require('node:fs').readFileSync('/tmp/work/' + name, 'utf8');
        assert.equal(read('note.txt'), 'seeddraft');
    """
    if failure is None:
        script += r"""assert.equal(read('result.txt'), '42\n');"""
    boot([node, '--no-warnings', '-e', script], dict(env, CHECK_SESSION='1'))
    result = subprocess.run([args.runner, ram, '--store', disk, str(CAPACITY)], capture_output=True,
                            env=ENVIRONMENT, timeout=35, check=True)
    if b'CHILD_FAULT' in result.stdout or verify(result.stdout.decode(), 'check-persistence') != 95:
        raise ValueError('unexpected cold boot state')
    print('cold boot verified saved edit and both databases', flush=True)
    if failure is not None:
        raise failure
    check_service(fields, False)
    print('verified Guest Firefox, editor, shell, watcher and persisted terminal output', flush=True)


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument('--diagnostic', action='store_true',
                        help='trace slow nested guests beyond the normal 76 s deadline')
    for name in ('package', 'manifest', 'root', 'debian', 'runner', 'init', 'firefox', 'fonts'):
        parser.add_argument(name, type=Path)
    parser.add_argument('images', type=Path, nargs='+')
    args = parser.parse_args()
    if args.diagnostic:
        print('diagnostic only, 280 s browser deadline', flush=True)
    with tempfile.TemporaryDirectory() as tmp:
        ram = Path(tmp) / 'boot.ram'
        length = stage_archive(args, ram)
        for image in args.images:
            print(image, 'archive', length, flush=True)
            with tempfile.TemporaryDirectory(dir=tmp) as folder:
                check(args, image, ram, length, Path(folder))


if __name__ == '__main__':
    main()
