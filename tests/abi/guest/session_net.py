#!/usr/bin/env python3
# SPDX-License-Identifier: GPL-3.0-or-later
"""Run Alpine against a Linux TAP peer inside an otherwise empty network namespace."""
import argparse
import hashlib
import os
from pathlib import Path
import select
import socket
import socketserver
import struct
import subprocess
import sys
import tempfile
import threading
import time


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
        if path.startswith(b'/callback'):
            suffix = path[len(b'/callback'):]
            if suffix and (not suffix.isdigit() or len(suffix) > 5 or int(suffix) > 65535 - 9000):
                return
            port = 9000 + int(suffix or b'0')
            deadline = time.monotonic() + 3
            while True:
                try:
                    incoming = socket.create_connection(('10.0.0.2', port), timeout=3)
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


PAYLOAD = bytes(range(256)) * 4096


def prepare(args, ram):
    from arm_session import filesystem, launch, pack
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
i=0
while [ "$i" -lt "$1" ]; do
    nc -l -p "$((9000 + i))" -w 5 > /tmp/reply &
    listener=$!
    wget -T 4 -qO- "http://10.0.0.1:8080/callback$i"
    wait "$listener"
    cat /tmp/reply
    i=$((i + 1))
done
'''
    argv = ['/bin/sh', '-c', script, 'callbacks', str(args.callbacks)]
    root = filesystem(args.rootfs)
    image = launch(root, argv, ['PATH=/bin:/usr/bin:/sbin:/usr/sbin'], b'')
    ram.write_bytes(pack(args.kernel, image, 512 << 20))


def check_guest(data, callbacks):
    from arm_session_check import capture
    header, code, out, err = capture(data)
    print((header + out + err).decode(errors='replace'))
    if (code or out.count(b'trames-link\n') != 6 + callbacks or
            out.count(b'from-tap\n') != callbacks or
            hashlib.sha256(PAYLOAD).hexdigest().encode() not in out):
        raise RuntimeError('incomplete guest network exchange')


def run_vhost(args, tap, ram):
    prepare(args, ram)
    for depth in ('0', '3', '65536'):
        rejected = subprocess.run([args.monitor, ram, '--capture', '5', '--tap-fd', str(tap), depth],
                                  pass_fds=(tap,), timeout=6, capture_output=True)
        if rejected.returncode != 2 or rejected.stdout:
            raise RuntimeError('monitor accepted invalid ring geometry')
    seconds = 25 + (args.callbacks - 1)
    result = subprocess.run([args.monitor, ram, '--capture', str(seconds), '--tap-fd', str(tap), str(args.depth)],
                            pass_fds=(tap,), timeout=seconds + 5, capture_output=True)
    print(result.stderr[:1024].decode(errors='replace'))
    if result.returncode:
        raise RuntimeError((result.returncode, result.stdout[:512]))
    check_guest(result.stdout, args.callbacks)


def relay(tap, fd):
    # The listener belongs to the original loopback namespace. Only raw
    # frames cross into the isolated namespace. No IP forwarding or NAT.
    with socket.socket(fileno=fd) as listener:
        listener.settimeout(30)
        print('ready', listener.getsockname()[1], flush=True)
        peer, _ = listener.accept()
    with peer:
        peer.settimeout(8)
        peer.setsockopt(socket.IPPROTO_TCP, socket.TCP_NODELAY, 1)
        pending = bytearray()
        while True:
            ready, _, _ = select.select([peer, tap], [], [], 30)
            if not ready:
                raise TimeoutError('no Ethernet traffic')
            if peer in ready:
                part = peer.recv(65536)
                if not part:
                    if pending:
                        raise RuntimeError('short frame')
                    break
                pending.extend(part)
                while len(pending) >= 4:
                    n, = struct.unpack_from('!I', pending)
                    if not 14 <= n <= 2038:
                        raise RuntimeError('invalid Ethernet length')
                    if len(pending) < 4 + n:
                        break
                    if os.write(tap, pending[4:4+n]) != n:
                        raise RuntimeError('short TAP write')
                    del pending[:4+n]
            if tap in ready:
                packet = os.read(tap, 65536)
                peer.sendall(struct.pack('!I', len(packet)) + packet)


def start_peer(port):
    with socket.socket() as listener:
        listener.bind(('127.0.0.1', port))
        listener.listen(1)
        listener.set_inheritable(True)
        os.execlp('unshare', 'unshare', '--net', sys.executable, '-B', __file__,
                  '--peer-fd', str(listener.fileno()))


def run(args):
    import fcntl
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
            for server in [http, v6, dns]:
                server.payload, server.seen = PAYLOAD, []
                threading.Thread(target=server.serve_forever, daemon=True).start()
            if args.peer_fd is None:
                run_vhost(args, tap, Path(tmp) / 'guest.ram')
            else:
                relay(tap, args.peer_fd)
            print('requests', http.seen, v6.seen, dns.seen)
            subprocess.run(['ip', '-s', 'link', 'show', 'tm0'], check=True)
            if (not http.uploaded or not dns.seen or b'/resolved' not in http.seen + v6.seen or
                    b'/routed6' not in v6.seen or b'/disconnect' not in http.seen or
                    b'/reconnected' not in http.seen or b'/v6' not in v6.seen):
                raise RuntimeError('incomplete peer network exchange')
    finally:
        os.close(tap)


if __name__ == '__main__':
    parser = argparse.ArgumentParser(description=__doc__)
    for name in ('monitor', 'rootfs', 'kernel'):
        parser.add_argument('--' + name, type=Path)
    parser.add_argument('--depth', type=int, default=256)
    parser.add_argument('--callbacks', type=int, default=1, help='number of independent inbound listeners')
    modes = parser.add_mutually_exclusive_group()
    modes.add_argument('--pack', type=Path, help='prepare a RAM prefix for a separate monitor')
    modes.add_argument('--check', type=Path, help='validate binary monitor output')
    modes.add_argument('--peer', type=int, help='Linux only, bind loopback port before unshare (0 for auto)')
    modes.add_argument('--peer-fd', type=int, help=argparse.SUPPRESS)
    args = parser.parse_args()
    if not 1 <= args.callbacks <= 65536 - 9000:
        parser.error('listener ports must fit between 9000 and 65535')
    if args.peer is not None:
        start_peer(args.peer)
    elif args.check:
        check_guest(args.check.read_bytes(), args.callbacks)
    elif args.peer_fd is not None:
        run(args)
    elif not args.kernel or not args.rootfs or not (args.pack or args.monitor):
        parser.error('provide --kernel, --rootfs and either --pack or --monitor')
    elif args.pack:
        prepare(args, args.pack)
    else:
        run(args)
