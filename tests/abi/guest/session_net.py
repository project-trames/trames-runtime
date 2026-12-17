#!/usr/bin/env python3
# SPDX-License-Identifier: GPL-3.0-or-later
"""Run Alpine against a Linux TAP peer inside an otherwise empty network namespace."""
import argparse
import fcntl
import hashlib
import os
from pathlib import Path
import socket
import socketserver
import struct
import subprocess
import tempfile
import threading
import time
from arm_session import filesystem, launch, pack
from arm_session_check import capture


class HTTP(socketserver.BaseRequestHandler):
    def handle(self):
        data = b''
        while b'\r\n\r\n' not in data:
            chunk = self.request.recv(4096)
            if not chunk or len(data) > 8192:
                return
            data += chunk
        method, path, _ = data.split(b' ', 2)
        assert method in (b'GET', b'POST')
        if method == b'POST':
            head, body = data.split(b'\r\n\r\n', 1)
            length = int(head.lower().split(b'content-length:')[1].splitlines()[0])
            print('POST length', length)
            if length != len(self.server.payload):
                return
            self.request.settimeout(6)
            while len(body) < len(self.server.payload):
                part = self.request.recv(65536)
                if not part:
                    return
                body += part
            if body != self.server.payload:
                return
            self.server.uploaded = True
        self.server.seen.append(path)
        if path == b'/disconnect':
            return
        # The guest has to park and receive an interrupt after the SYN/ACK.
        time.sleep(.08)
        if path == b'/callback':
            deadline = time.monotonic() + 3
            while True:
                try:
                    incoming = socket.create_connection(('10.0.0.2', 9000), timeout=3)
                except ConnectionRefusedError:
                    if time.monotonic() >= deadline:
                        raise
                    time.sleep(.05)
                    continue
                with incoming:
                    incoming.sendall(b'from-tap\n')
                break
        payload = self.server.payload if path == b'/bulk' else b'trames-link\n'
        self.request.sendall(b'HTTP/1.0 200 OK\r\nContent-Length: %d\r\n\r\n' % len(payload) + payload)


class DNS(socketserver.BaseRequestHandler):
    def handle(self):
        query, stream = self.request
        end = query.index(b'\0', 12) + 5
        if query[12:end-4].lower() != b'\x04peer\x04test\0':
            return
        qtype = query[end-4:end-2]
        if qtype not in (b'\0\1', b'\0\x1c'):
            return
        ip = socket.inet_aton('192.0.2.17') if qtype == b'\0\1' else socket.inet_pton(socket.AF_INET6, '2001:db8::17')
        self.server.seen.append(qtype)
        response = query[:2] + b'\x81\x80\0\1\0\1\0\0\0\0' + query[12:end]
        response += b'\xc0\x0c' + qtype + b'\0\1' + struct.pack('!IH', 20, len(ip)) + ip
        stream.sendto(response, self.client_address)


class TCP(socketserver.ThreadingTCPServer):
    allow_reuse_address = True
    daemon_threads = True


class TCP6(TCP):
    address_family = socket.AF_INET6


def run(args):
    if {name for _, name in socket.if_nameindex()} != {'lo'}:
        raise RuntimeError('run in a fresh unshare --net namespace')
    tap = os.open('/dev/net/tun', os.O_RDWR | os.O_CLOEXEC)
    try:
        fcntl.ioctl(tap, 0x400454ca, struct.pack('16sH22x', b'tm0', 0x1002))
        for command in ('link set lo up', 'link set tm0 up', 'addr add 10.0.0.1/24 dev tm0',
                        '-6 addr add fd00::1/64 dev tm0 nodad', 'addr add 192.0.2.17/32 dev lo',
                        '-6 addr add 2001:db8::17/128 dev lo nodad'):
            subprocess.run(['ip', *command.split()], check=True)
        with TCP(('0.0.0.0', 8080), HTTP) as http, TCP6(('::', 8080), HTTP, bind_and_activate=False) as v6, \
                socketserver.UDPServer(('10.0.0.1', 53), DNS) as dns, tempfile.TemporaryDirectory() as tmp:
            v6.socket.setsockopt(socket.IPPROTO_IPV6, socket.IPV6_V6ONLY, 1)
            v6.server_bind()
            v6.server_activate()
            http.uploaded = False
            payload = bytes(range(256)) * 4096
            for server in [http, v6, dns]:
                server.payload, server.seen = payload, []
                threading.Thread(target=server.serve_forever, daemon=True).start()
            script = r'''
set -ex
ip addr
ip route
wget -T 4 -qO- http://10.0.0.1:8080/first
wget -T 4 -qO- 'http://[fd00::1]:8080/v6'
echo nameserver 10.0.0.1 > /etc/resolv.conf
nslookup -type=a peer.test 10.0.0.1
wget -T 4 -qO- http://peer.test:8080/resolved
wget -T 4 -qO- 'http://[2001:db8::17]:8080/routed6'
if wget -T 4 -qO- http://10.0.0.1:8080/disconnect; then exit 6; fi
wget -T 4 -qO- http://10.0.0.1:8080/reconnected
wget -T 6 -qO /tmp/blob http://10.0.0.1:8080/bulk
sha256sum /tmp/blob
# BusyBox wget --post-file stops at the first NUL. Stream the original
# binary back to the peer with an explicit HTTP content length.
{ printf 'POST /upload HTTP/1.0\r\nContent-Length: %s\r\n\r\n' "$(wc -c < /tmp/blob)"; cat /tmp/blob; } | nc -w 6 10.0.0.1 8080
nc -l -p 9000 -w 5 > /tmp/reply &
listener=$!
wget -T 4 -qO- http://10.0.0.1:8080/callback
wait "$listener"
cat /tmp/reply
'''
            root = filesystem(args.rootfs)
            image = launch(root, ['/bin/sh', '-c', script], ['PATH=/bin:/usr/bin:/sbin:/usr/sbin'], b'')
            ram = Path(tmp) / 'guest.ram'
            ram.write_bytes(pack(args.kernel, image, 512 << 20))
            for depth in ('0', '3', '65536'):
                rejected = subprocess.run([args.monitor, ram, '--capture', '5', '--tap-fd', str(tap), depth],
                                          pass_fds=(tap,), timeout=6, capture_output=True)
                if rejected.returncode != 2 or rejected.stdout:
                    raise RuntimeError('monitor accepted invalid ring geometry')
            result = subprocess.run([args.monitor, ram, '--capture', '25', '--tap-fd', str(tap), str(args.depth)],
                                    pass_fds=(tap,), timeout=30, capture_output=True)
            print(result.stderr[:1024].decode(errors='replace'))
            print('requests', http.seen, v6.seen, dns.seen)
            subprocess.run(['ip', '-s', 'link', 'show', 'tm0'], check=True)
            if result.returncode:
                raise RuntimeError((result.returncode, result.stdout[:512]))
            header, code, out, err = capture(result.stdout)
            print((header + out + err).decode(errors='replace'))
            if (code or out.count(b'trames-link\n') != 7 or not http.uploaded or b'from-tap\n' not in out or
                    not dns.seen or b'/resolved' not in http.seen + v6.seen or b'/routed6' not in v6.seen or
                    b'/disconnect' not in http.seen or b'/reconnected' not in http.seen or
                    b'/v6' not in v6.seen or hashlib.sha256(payload).hexdigest().encode() not in out):
                raise RuntimeError('incomplete network exchange')
    finally:
        os.close(tap)


if __name__ == '__main__':
    parser = argparse.ArgumentParser(description=__doc__)
    for name in ('monitor', 'rootfs', 'kernel'):
        parser.add_argument('--' + name, type=Path, required=True)
    parser.add_argument('--depth', type=int, default=256)
    run(parser.parse_args())
