#!/usr/bin/env python3
# SPDX-License-Identifier: GPL-3.0-or-later
"""Trace an isolated Linux code-server and pack its service boot image."""
import argparse
import http.client
import json
import os
from pathlib import Path
import re
import signal
import socket
import subprocess
import tarfile
import tempfile
import time
from urllib.parse import urljoin

from arm_code_server import CONFIG, ENV, PREFIX, bundle, opened, volume as package_volume


def arguments(root, address, config):
    # No TCP listener. Both native sockets live inside the private temp tree.
    return [f'{root}/lib/node', str(root), '--socket', str(address), '--disable-telemetry',
            '--disable-update-check', '--auth', 'none', '--config', str(config)]


def request(address, url):
    with socket.socket(socket.AF_UNIX) as sock:
        sock.settimeout(10)
        sock.connect(str(address))
        sock.sendall(f'GET {url} HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\n\r\n'.encode())
        with http.client.HTTPResponse(sock) as response:
            response.begin()
            if response.status != 200:
                raise ValueError((url, response.status))
            data = response.read()
            print('native', url, response.status, len(data), flush=True)
            return data


def check(address):
    health = json.loads(request(address, '/healthz'))
    if health.get('status') not in ('alive', 'expired') or 'lastHeartbeat' not in health:
        raise ValueError(health)
    html = request(address, '/')
    match = re.search(rb'src="([a-zA-Z0-9._/-]+/workbench\.js)"', html)
    if not match:
        raise ValueError(('no workbench script', html[-340:]))
    script = request(address, urljoin('/', match[1].decode()))
    if len(script) < 1024 * 1024 or script.lstrip().startswith(b'<'):
        raise ValueError('invalid workbench script')
    if json.loads(request(address, '/manifest.json')).get('name') != 'code-server':
        raise ValueError('invalid web manifest')


def trace(package, folder):
    with tarfile.open(package) as archive:
        archive.extractall(folder, filter='data')
    root, = folder.iterdir()
    config = folder / 'config.yaml'
    config.write_bytes(CONFIG)
    address = folder / 'editor.sock'
    log = folder / 'server.log'
    command = ['strace', '-ff', '-s', '512', '-e', 'trace=openat', '-o', folder / 'opens',
               *arguments(root, address, config)]
    env = dict(ENV, HOME=str(folder), PWD=str(folder), TMPDIR=str(folder))
    with log.open('w') as out:
        child = subprocess.Popen(command, cwd=folder, env=env, start_new_session=True,
                                 stdout=out, stderr=subprocess.STDOUT)
        try:
            deadline = time.monotonic() + 20
            while not address.is_socket() or 'HTTP server listening' not in log.read_text():
                if child.poll() is not None or time.monotonic() >= deadline:
                    raise RuntimeError(log.read_text())
                time.sleep(0.05)
            check(address)
        finally:
            # Stop the whole isolated server tree, including the wrapper.
            try:
                os.killpg(child.pid, signal.SIGTERM)
                child.wait(timeout=3)
            except ProcessLookupError:
                child.wait()
            except subprocess.TimeoutExpired:
                os.killpg(child.pid, signal.SIGKILL)
                child.wait()
    paths = opened(root, folder)
    if not any(p.endswith('/workbench.js') for p in paths):
        raise ValueError('trace missed the workbench script')
    return paths


TCP = {'tcp4': '127.0.0.1', 'tcp6': '::1'}


def volume(package, manifest, root):
    # Native tracing visits the unauthenticated Unix endpoint. POST
    # decoding additionally loads iconv-lite's encodings at first use.
    return package_volume(package, manifest, root, ['src/browser/pages/login.html'],
                          ('node_modules/iconv-lite/encodings/',))


def command(mode, transport='unix', *, root='/' + PREFIX, home='/tmp', config='/etc/config.yaml'):
    argv = arguments(root, '/tmp/editor.sock', config)
    stdin = b''
    host = TCP.get(transport)
    if host:
        if mode not in ('client', 'persist', 'check-storage', 'check-persistence'):
            raise ValueError('TCP runs require the in-Guest client')
        argv[argv.index('--auth') + 1] = 'password'
        address = f'[{host}]' if ':' in host else host
        argv[2:4] = ['--bind-addr', f'{address}:8080']
    if mode in ('client', 'persist'):
        stdin = Path(__file__).with_name('arm_code_client.js').read_bytes()
        argv = [argv[0], '-e', "eval(require('node:fs').readFileSync(0, 'utf8'))", *argv[1:]]
    elif mode in ('check-storage', 'check-persistence'):
        check_db = Path(__file__).with_name('arm_code_storage.js').read_text()
        argv = [argv[0], '--no-warnings', '-e', check_db]
    env = dict(ENV, HOME=home, TMPDIR='/tmp')
    if host and mode in ('client', 'persist'):
        env['TEST_TCP'] = host
    if mode in ('persist', 'check-persistence'):
        env['CHECK_SESSION'] = '1'
    return argv, stdin, env


def boot(image, data, mode, transport='unix'):
    return bundle(image, data, *command(mode, transport))


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument('--native', action='store_true', help='trace trusted package on arm64 Linux')
    parser.add_argument('--transport', choices=['unix', *TCP], default='unix',
                        help='Guest listener only. Native tracing stays on a private Unix socket.')
    mode = parser.add_mutually_exclusive_group()
    mode.add_argument('--client', dest='mode', action='store_const', const='client',
                      help='also run the HTTP client inside the Guest')
    mode.add_argument('--persist', dest='mode', action='store_const', const='persist',
                      help='run the HTTP client and wait for the extension cache and session commit')
    mode.add_argument('--check-storage', dest='mode', action='store_const', const='check-storage',
                      help='inspect both SQLite databases after rebooting on the same service disk')
    mode.add_argument('--check-persistence', dest='mode', action='store_const', const='check-persistence',
                      help='require both session markers and the extension cache on reboot')
    parser.add_argument('package', type=Path)
    parser.add_argument('manifest', type=Path)
    parser.add_argument('root', type=Path)
    parser.add_argument('image', type=Path)
    parser.add_argument('output', type=Path, help='new image for the Guest --store runner')
    args = parser.parse_args()
    if args.native:
        with tempfile.TemporaryDirectory() as tmp:
            paths = trace(args.package, Path(tmp).resolve())
        args.manifest.write_text(''.join(f'{p}\n' for p in sorted(paths)))
        print('traced files', len(paths), flush=True)
    data = volume(args.package, args.manifest, args.root)
    ram = boot(args.image, data, args.mode, args.transport)
    with args.output.open('xb') as output:
        output.write(ram)
    print('packed archive', len(data), 'boot image', len(ram), flush=True)


if __name__ == '__main__':
    main()
