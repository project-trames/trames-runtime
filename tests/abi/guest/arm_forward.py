#!/usr/bin/env python3
# SPDX-License-Identifier: GPL-3.0-or-later
"""Access an unmodified Guest service through a parent-granted loopback listener."""
import argparse
from contextlib import ExitStack
from http.client import HTTPConnection
import io
import json
import os
from pathlib import Path
import re
import secrets
import select
import socket
import struct
import subprocess
import tarfile
import tempfile
import time
from urllib.parse import urljoin

from arm_code_ws import management
from arm_debian import LD, userspace
from arm_code_acceptance import verify
from arm_code_service import arguments, boot, bundle, ENV, PREFIX, volume

ENVIRONMENT = dict(os.environ, TRAMES_GUEST_SERVICE_TEST='1', TRAMES_GUEST_TIMEOUT_REPORT='1')


def exercise(address, password, expected):
    def request(path, status=200, cookie=None, body=None):
        conn = HTTPConnection(*address, timeout=20)
        headers = {'Connection': 'close'}
        if cookie:
            headers['Cookie'] = cookie
        if body:
            headers.update({'Content-Type': 'application/x-www-form-urlencoded',
                            'Origin': 'http://%s:%d' % address})
        try:
            conn.request('POST' if body else 'GET', path, body, headers)
            with conn.getresponse() as reply:
                data = reply.read()
                print(path, reply.status, len(data), flush=True)
                if path == '/healthz' and reply.status == 404:
                    return None
                if reply.status != status:
                    raise ValueError((path, reply.status))
                return reply.headers, data
        finally:
            conn.close()

    # Express installs routes after listen(). A queued first request can
    # reach its default 404 handler. Only retry that specific startup race.
    for attempt in range(10):
        response = request('/healthz')
        if response is not None:
            break
        time.sleep(0.025)
    else:
        raise ValueError('service never became ready')
    health = json.loads(response[1])
    if health['status'] not in ('alive', 'expired') or 'lastHeartbeat' not in health:
        raise ValueError('invalid heartbeat')
    if 'login' not in request('/', 302)[0]['Location']:
        raise ValueError('missing login redirect')
    if b'type="password"' not in request('/login')[1]:
        raise ValueError('missing login form')
    headers, _ = request('/login', 302, body='password=' + password)
    cookie = headers['Set-Cookie'].split(';')[0]
    if not cookie.partition('=')[2]:
        raise ValueError('missing session')
    html = request('/', cookie=cookie)[1].decode()
    src = re.search(r'src="([a-zA-Z0-9._/-]+/workbench\.js)"', html)[1]
    script = urljoin('/', src)
    if request(script, cookie=cookie)[1] != expected:
        raise ValueError('workbench mismatch')
    # Abort a second transfer, then fetch the entire file again.
    conn = HTTPConnection(*address, timeout=15)
    try:
        conn.request('GET', script, headers={'Cookie': cookie})
        with conn.getresponse() as reply:
            if reply.status != 200 or reply.read(4096) != expected[:4096]:
                raise ValueError('short transfer mismatch')
    finally:
        conn.close()
    if request(script, cookie=cookie)[1] != expected:
        raise ValueError('workbench mismatch after cancellation')
    if json.loads(request('/manifest.json', cookie=cookie)[1])['name'] != 'code-server':
        raise ValueError('invalid manifest')
    management(address, cookie)
    headers, _ = request('/logout', 302, cookie)
    if not headers['Set-Cookie'].startswith(cookie.split('=')[0] + '=;'):
        raise ValueError('session not cleared')
    if 'login' not in request('/', 302)[0]['Location']:
        raise ValueError('anonymous access')
    return 13 + attempt


def stress(address):
    def connect():
        return socket.create_connection(address, timeout=12)

    for i in range(4):
        with ExitStack() as stack:
            peers = [stack.enter_context(connect()) for _ in range(8)]
            for j, peer in enumerate(peers):
                peer.sendall(bytes([8*i+j]))
                peer.shutdown(socket.SHUT_WR)
            for j, peer in enumerate(peers):
                if peer.recv(1) != bytes([8*i+j]) or peer.recv(1):
                    raise ValueError(('echo', i, j))
    with connect() as peer:
        peer.setsockopt(socket.SOL_SOCKET, socket.SO_RCVBUF, 32768)
        block = bytes(range(256)) * 130
        for i in range(160):
            peer.sendall(block[i:i+32771])
        time.sleep(0.15)  # hold off reads until the provider hits backpressure
        with peer.makefile('rb') as stream:
            for i in range(160):
                if stream.read(32771) != (bytes(i ^ j for j in range(256)) * 129)[:32771]:
                    raise ValueError(('ring wrap', i))
            if stream.read(1):
                raise ValueError('missing half close')
        peer.sendall(b'!')
        peer.shutdown(socket.SHUT_WR)
    with connect() as peer:
        if peer.recv(1) != b'!':
            raise ValueError('missing reset handshake')
        peer.setsockopt(socket.SOL_SOCKET, socket.SO_LINGER, struct.pack('ii', 1, 0))
    with connect() as peer:
        try:
            peer.recv(1)
        except ConnectionResetError:
            pass
        else:
            raise ValueError('missing guest reset')
    with connect() as peer:
        peer.sendall(b'?')
        peer.shutdown(socket.SHUT_WR)
        if peer.recv(1) != b'.' or peer.recv(1):
            raise ValueError('reuse after reset')


def reject(runner, ram, disk):
    for kind, port in ((socket.SOCK_STREAM, '8080'), (socket.SOCK_DGRAM, '8080'),
                       (socket.SOCK_STREAM, '65536')):
        with socket.socket(type=kind) as sock:
            sock.bind(('127.0.0.1', 0))
            if port != '8080':
                sock.listen()
            fd = sock.fileno()
            result = subprocess.run([runner, ram, '--forward-store', disk, str(8 << 20), str(fd), port],
                                    pass_fds=(fd,), capture_output=True, timeout=5)
            if result.returncode != 2 or disk.exists():
                raise ValueError('accepted invalid grant')


def launch(runner, ram, disk, test, service=True, *, environment=ENVIRONMENT, reconnect=False,
           port=8080, capacity=8 << 20):
    with socket.socket() as listener:
        listener.bind(('127.0.0.1', 0))
        listener.listen()
        listener.setblocking(False)
        address = listener.getsockname()
        fd = listener.fileno()
        proc = subprocess.Popen([runner, ram, '--forward-store', disk, str(capacity), str(fd), str(port)],
                                pass_fds=(fd,), stdin=subprocess.PIPE, stdout=subprocess.PIPE,
                                stderr=subprocess.PIPE, env=environment)
    try:
        def disconnect():
            if not select.select([proc.stdout], [], [], 15)[0] or proc.stdout.readline() != b'EXTENSION\n':
                raise TimeoutError('extension host not ready before reset')
            print('extension host ready before reset', flush=True)
            proc.stdin.write(b'D')
            proc.stdin.flush()
            if not select.select([proc.stdout], [], [], 15)[0] or proc.stdout.readline() != b'RESUMING\n':
                raise TimeoutError('browser did not replace its transports')

        count = test(address, disconnect) if reconnect else test(address)
        if service and proc.poll() is not None:
            raise ValueError('service stopped before shutdown request')
        if not service:
            proc.wait(timeout=4)
    finally:
        try:
            output, errors = proc.communicate(timeout=8)
        except subprocess.TimeoutExpired:
            proc.kill()
            output, errors = proc.communicate()
        report = output.decode()
        print('runner', proc.returncode, errors.decode(errors='replace')[-500:], flush=True)
        for line in report.splitlines():
            if line.startswith('OUTPUT '):
                if service or proc.returncode:
                    print(bytes.fromhex(line[7:]).decode(errors='replace')[-1600:])
            elif line.split(' ')[0] in ('RESULT', 'LOG', 'DISCONNECTED', 'DRAINED', 'CHILD_FAULT', 'FORWARD', 'PROCESS', 'FAULT', 'ENOSYS', 'IO', 'STORE'):
                print(line, flush=True)
    if proc.returncode:
        raise ValueError(proc.returncode)
    fields = dict(line.partition(' ')[::2] for line in report.splitlines())
    status, calls, faults, stack, ns = (int(x, 0) for x in fields['RESULT'].split())
    if status != 0x4d350000 or not 0 < stack < 65536 or fields['FAULT'] != '0 0 0':
        raise ValueError((hex(status), stack, fields['FAULT']))
    opened, closed, rx, tx, bells, irq, stalls = map(int, fields['FORWARD'].split())
    if opened != closed or not bells or not irq or not rx or not tx:
        raise ValueError(fields['FORWARD'])
    requests, service_ns = map(int, fields['STORE'].split())
    if (not requests and service_ns) or (service and not (requests and service_ns)):
        raise ValueError(('invalid storage accounting', fields['STORE']))
    if 'CHILD_FAULT' in fields:
        raise ValueError(('fatal child signal', fields['CHILD_FAULT']))
    captured, discarded = map(int, fields['LOG'].split())
    if discarded or captured != len(bytes.fromhex(fields['OUTPUT'])):
        raise ValueError(('incomplete service log', fields['LOG']))
    return count, fields


def run(runner, ram, disk, test, service=True):
    count, fields = launch(runner, ram, disk, test, service)
    opened, _, rx, tx, _, _, stalls = map(int, fields["FORWARD"].split())
    if service:
        queued, observed = map(int, fields['IO'].split()[:2])
        text = bytes.fromhex(fields['OUTPUT']).decode(errors='replace')
        if (opened != count or fields['ENOSYS'] != '425' or not queued or queued - observed not in (0, 1)
                or fields['PROCESS'].split()[:2] != ['1', '1']
                or 'Session server listening' not in text or 'HTTP server listening on http://' not in text
                or 'a socket was left hanging' in text
                or re.search(r'uv_interface_addresses|SQLITE_|ENOSPC', text)):
            raise ValueError('service report')
        events = re.findall(r'\[([a-f0-9]{8})\]\[ManagementConnection\] (.*)', text)
        if (len(events) < 3 or len({key for key, _ in events}) != 1
                or not all(any(label in msg for _, msg in events)
                           for label in ('New connection established', 'has reconnected',
                                         'disconnected gracefully'))):
            raise ValueError('missing management session lifecycle')
    elif (opened != 36 or fields['ENOSYS'] or not stalls
          or bytes.fromhex(fields['OUTPUT']) != (bytes(range(256))*24)[:6000]
          or rx != 160*32771+34 or tx != 160*32771+34):
        raise ValueError(fields['FORWARD'])


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument('--probe', type=Path)
    for name in ('package', 'manifest', 'root', 'runner'):
        parser.add_argument(name, type=Path)
    parser.add_argument('images', nargs='+', type=Path)
    args = parser.parse_args()
    if args.probe:
        data = userspace(args.root, (), (LD, 'libc.so.6'), {'usr/bin/probe': args.probe.read_bytes()})
        for image in args.images:
            print(image, 'stream stress', flush=True)
            with tempfile.TemporaryDirectory() as tmp:
                ram = Path(tmp) / 'boot.ram'
                ram.write_bytes(bundle(image, data, ['/bin/probe'], b''))
                reject(args.runner, ram, Path(tmp) / 'invalid')
                run(args.runner, ram, Path(tmp) / 'disk', stress, service=False)
    data = volume(args.package, args.manifest, args.root)
    with tarfile.open(fileobj=io.BytesIO(data)) as archive:
        expected = archive.extractfile('./' + PREFIX + '/lib/vscode/out/vs/code/browser/workbench/workbench.js').read()
    argv = arguments('/' + PREFIX, '/tmp/editor.sock', '/etc/config.yaml')
    argv[argv.index('--auth') + 1] = 'password'
    argv[2:4] = ['--bind-addr', '127.0.0.1:8080']
    for image in args.images:
        print(image, flush=True)
        with tempfile.TemporaryDirectory() as tmp:
            ram, disk = Path(tmp) / 'boot.ram', Path(tmp) / 'disk'
            password = secrets.token_hex(18)
            env = dict(ENV, HOME='/tmp', TMPDIR='/tmp', PASSWORD=password)
            ram.write_bytes(bundle(image, data, argv, b'', env))
            run(args.runner, ram, disk, lambda addr: exercise(addr, password, expected))
            ram.write_bytes(boot(image, data, 'check-persistence'))
            result = subprocess.run([args.runner, ram, '--store', disk, str(8 << 20)],
                                    capture_output=True, env=ENVIRONMENT, timeout=35, check=True)
            verify(result.stdout.decode(), 'check-persistence')


if __name__ == '__main__':
    main()
