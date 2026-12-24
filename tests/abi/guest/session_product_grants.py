#!/usr/bin/env python3
# SPDX-License-Identifier: GPL-3.0-or-later
"""Exercise a stopped, disposable Alpine instance with two explicit directory grants.

The owner configures /qa-rw and /qa-ro and passes the two backing directories.
All listeners are local and ephemeral. No Internet or privileged ports required.
"""
import argparse
import http.server
import os
from pathlib import Path
import secrets
import socket
import subprocess
import threading
import time


def test(cli, name, rw, ro):
    base = [str(cli.resolve()), 'env', 'run', name, '--kernel', 'guest']

    def run(options, script, success=True):
        result = subprocess.run(base + options + ['--', '/bin/sh', '-ec', script],
                                input=b'', capture_output=True, timeout=90)
        if (result.returncode == 0) != success:
            raise RuntimeError((options, result.returncode, result.stdout[-512:], result.stderr[-512:]))
        return result.stdout

    small = ['--cpus', '1', '--memory-mib', '769']
    multi = ['--cpus', '3', '--memory-mib', '1536']
    for profile in (small, multi):
        output = run(profile + ['--offline'], 'grep -c "^processor" /proc/cpuinfo; grep MemTotal /proc/meminfo')
        print('topology', profile, output, flush=True)
        assert int(output.splitlines()[0]) == int(profile[1])
    token = secrets.token_hex(8)
    data = os.urandom(335921)
    (ro/token).write_bytes(data)
    check = f'''set -e
        test -r /qa-ro/{token}
        if (echo forbidden > /qa-ro/{token}) 2>/dev/null; then exit 11; fi
        mkdir /qa-rw/tmp-{token}
        cat /qa-ro/{token} > /qa-rw/tmp-{token}/data
        mv /qa-rw/tmp-{token}/data /qa-rw/{token}
        rmdir /qa-rw/tmp-{token}
        ls -a /qa-rw | grep -Fx {token}
        cmp /qa-ro/{token} /qa-rw/{token}
        if command -v python3 >/dev/null; then echo udp; fi'''
    run(small + ['--offline'], f'test ! -e /qa-ro/{token}')
    udp = b'udp' in run(multi + ['--shares', '--offline'], check).splitlines()
    assert (ro/token).read_bytes() == (rw/token).read_bytes() == data
    print('live mounts and readonly policy passed', flush=True)

    class Handler(http.server.BaseHTTPRequestHandler):
        def do_GET(self):
            self.send_response(200)
            self.end_headers()
            self.wfile.write(token.encode())

    with http.server.HTTPServer(('127.0.0.1', 0), Handler) as httpd:
        threading.Thread(target=httpd.serve_forever, daemon=True).start()
        with socket.socket() as free:
            free.bind(('127.0.0.1', 0))
            port = free.getsockname()[1]
        publish = ['--host', '--publish', f'tcp,127.0.0.1:{port},18080']
        datagram = ''
        if udp:
            with socket.socket(socket.AF_INET, socket.SOCK_DGRAM) as free:
                free.bind(('127.0.0.1', 0))
                udp_port = free.getsockname()[1]
            publish.extend(['--publish', f'udp,127.0.0.1:{udp_port},18081'])
            datagram = f"""python3 -c '
import socket
with socket.socket(socket.AF_INET, socket.SOCK_DGRAM) as server:
    server.bind(("0.0.0.0", 18081))
    server.settimeout(25)
    open("/qa-rw/ready-{token}", "w").close()
    payload, peer = server.recvfrom(512)
    server.sendto(payload[::-1], peer)
'"""
        conflict = publish + ['--publish', f'tcp,127.0.0.1:{httpd.server_port},18081']
        run(small + conflict, 'exit 0', success=False)
        script = f'''set -e
            nslookup -type=a host.trames
            test "$(wget -q -T 10 -O - http://192.0.2.2:{httpd.server_port}/)" = {token}
            busybox nc -l -p 18080 < /qa-rw/{token} > /qa-rw/received-{token} &
            pid=$!
            trap 'kill "$pid" 2>/dev/null || true' EXIT
            {datagram or f'echo ready > /qa-rw/ready-{token}'}
            for i in $(seq 1 35); do
                test -f /qa-rw/done-{token} && exit 0
                sleep 1
            done
            exit 12'''
        proc = subprocess.Popen(base + multi + publish + ['--shares', '--', '/bin/sh', '-ec', script],
                                stdin=subprocess.DEVNULL, stdout=subprocess.PIPE, stderr=subprocess.PIPE)
        try:
            deadline = time.monotonic() + 45
            while not (rw/f'ready-{token}').exists():
                if proc.poll() is not None or time.monotonic() > deadline:
                    raise RuntimeError('Guest service not ready')
                time.sleep(.1)
            if udp:
                with socket.socket(socket.AF_INET, socket.SOCK_DGRAM) as client:
                    client.settimeout(15)
                    client.sendto(token.encode(), ('127.0.0.1', udp_port))
                    payload, peer = client.recvfrom(512)
                    assert payload == token.encode()[::-1] and peer == ('127.0.0.1', udp_port)
                    print('published UDP reply from original port passed', flush=True)
            time.sleep(.5)
            with socket.create_connection(('127.0.0.1', port), timeout=15) as conn:
                conn.sendall(token.encode())
                received = bytearray()
                while len(received) < len(data):
                    part = conn.recv(65536)
                    if not part:
                        break
                    received.extend(part)
                assert received == data, len(received)
        finally:
            (rw/f'done-{token}').touch()
            stdout, stderr = proc.communicate(timeout=60)
            print('published TCP', proc.returncode, stdout[-400:], stderr[-400:], flush=True)
            httpd.shutdown()
        assert proc.returncode == 0
        assert (rw/f'received-{token}').read_text() == token
        (rw/f'received-{token}').unlink()
        run(small + publish, 'exit 0')
    run(small + ['--offline'], f'test ! -e /qa-rw/{token}')
    for f in (rw/token, ro/token, rw/f'done-{token}', rw/f'ready-{token}'):
        f.unlink()
    print('host endpoint, listener rollback, inbound TCP, teardown and remount passed')


if __name__ == '__main__':
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument('cli', type=Path)
    parser.add_argument('name')
    parser.add_argument('rw', type=Path)
    parser.add_argument('ro', type=Path)
    test(**vars(parser.parse_args()))
