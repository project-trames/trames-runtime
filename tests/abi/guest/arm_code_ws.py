# SPDX-License-Identifier: GPL-3.0-or-later
"""Minimal client for a code-server 4.141 management connection."""
import base64
import hashlib
from http.client import parse_headers
import json
import secrets
import socket
import struct
import uuid


def masked(payload, opcode=2):
    key = secrets.token_bytes(4)
    size = len(payload)
    header = bytes([128 | opcode, 128 | min(size, 126)])
    if size >= 126:
        header += struct.pack('!H', size)
    return header + key + bytes(b ^ key[i % 4] for i, b in enumerate(payload))


def control(sock, stream, request, expected):
    data = json.dumps(request).encode()
    # VS Code persistent protocol control messages have no sequence or ACK.
    sock.sendall(masked(struct.pack('!BIII', 2, 0, 0, len(data)) + data))
    buf = bytearray()
    while len(buf) < 13 or len(buf) < 13 + int.from_bytes(buf[9:13], 'big'):
        flags, size = stream.read(2)
        if flags not in (0x82, 0x80, 0x02) or size >= 127:
            raise ValueError(('unexpected WebSocket frame', flags, size))
        if size == 126:
            size, = struct.unpack('!H', stream.read(2))
        buf.extend(stream.read(size))
        if len(buf) > 65536:
            raise ValueError('oversized control response')
    kind, _, _, size = struct.unpack('!BIII', buf[:13])
    reply = json.loads(buf[13:13+size])
    if kind != 2 or reply['type'] != expected:
        raise ValueError(('management handshake', kind, reply['type'], expected))
    return reply


def management(address, cookie):
    authority = '%s:%d' % address
    token = uuid.uuid4()
    for reconnect in ('false', 'true'):
        path = f'/?reconnectionToken={token}&reconnection={reconnect}&skipWebSocketFrames=false'
        nonce = base64.b64encode(secrets.token_bytes(16)).decode()
        with socket.create_connection(address, timeout=10) as sock, sock.makefile('rb') as stream:
            sock.sendall((f'GET {path} HTTP/1.1\r\nHost: {authority}\r\n'
                          f'Origin: http://{authority}\r\nCookie: {cookie}\r\n'
                          'Upgrade: websocket\r\nConnection: Upgrade\r\n'
                          f'Sec-WebSocket-Version: 13\r\nSec-WebSocket-Key: {nonce}\r\n\r\n').encode())
            status = stream.readline(512)
            if not status.startswith(b'HTTP/1.1 101 '):
                raise ValueError(('WebSocket upgrade', status))
            headers = parse_headers(stream)
            guid = '258EAFA5-E914-47DA-95CA-C5AB0DC85B11'
            accept = base64.b64encode(hashlib.sha1((nonce + guid).encode()).digest()).decode()
            if headers['Sec-WebSocket-Accept'] != accept:
                raise ValueError('WebSocket nonce mismatch')
            # code-server delegates authentication to its session cookie.
            challenge = control(sock, stream, dict(type='auth', auth='', data=str(uuid.uuid4())), 'sign')
            control(sock, stream, dict(type='connectionType', desiredConnectionType=1,
                                      signedData=challenge['data']), 'ok')
            print('management', 'reconnected' if reconnect == 'true' else 'connected', flush=True)
            # Abrupt transport loss on the first socket. The second handshake
            # only succeeds if the original management session still exists.
            if reconnect == 'true':
                # End the persistent protocol, then drain to EOF. A WebSocket
                # close alone requests another reconnection grace period.
                sock.sendall(masked(struct.pack('!BIII', 5, 0, 0, 0)))
                if len(stream.read(65536)) == 65536:
                    raise ValueError('management connection did not drain')
