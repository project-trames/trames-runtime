#!/usr/bin/env python3
# SPDX-License-Identifier: GPL-3.0-or-later
"""Exercise Wayland SCM_RIGHTS while another task writes the exported memfd."""
from array import array
import os
import socket
import struct
import threading


def request(obj, opcode, words=()):
    return struct.pack(f"=II{len(words)}I", obj, ((8 + len(words) * 4) << 16) | opcode, *words)


def read_exact(peer, size):
    data = bytearray()
    while len(data) < size:
        part = peer.recv(size - len(data))
        if not part:
            raise EOFError("Wayland connection closed before sync")
        data.extend(part)
    return data


def sync(peer, callback):
    peer.sendall(request(1, 0, [callback]))
    shm = None
    while True:
        obj, header = struct.unpack("=II", read_exact(peer, 8))
        opcode, length = header & 65535, header >> 16
        assert length >= 8 and length % 4 == 0
        body = read_exact(peer, length - 8)
        if obj == 1 and opcode == 0:
            raise RuntimeError(f"Wayland display error {body!r}")
        if obj == 2 and opcode == 0:
            name, n = struct.unpack_from("=II", body)
            if body[8:8 + n] == b"wl_shm\0":
                shm = name
        if obj == callback and opcode == 0:
            return shm


def main(rounds=48):
    with socket.socket(socket.AF_UNIX, socket.SOCK_STREAM) as peer:
        peer.settimeout(10)
        peer.connect(os.path.join(os.environ['XDG_RUNTIME_DIR'], os.environ['WAYLAND_DISPLAY']))
        peer.sendall(request(1, 1, [2]))
        shm = sync(peer, 3)
        assert shm is not None
        interface = struct.unpack("=II", b"wl_shm\0\0")
        peer.sendall(request(2, 0, [shm, 7, *interface, 1, 4]))
        done = threading.Event()
        ready = threading.Event()
        writes = 0
        attempted = 0
        errors = []
        size = 1024 * 1024
        with os.fdopen(os.memfd_create("stable"), "wb") as first, \
                os.fdopen(os.memfd_create("busy"), "wb") as second:
            first.truncate(4096)
            second.truncate(size)
            # Distinct extents make an FD substitution visible. Never attach
            # either pool to a surface, so no displayed pixels are raced.
            def writer():
                nonlocal writes
                try:
                    data = bytes(size)
                    while not done.is_set():
                        if os.pwrite(second.fileno(), data, 0) != size:
                            raise RuntimeError("short write to memfd")
                        writes += 1
                        ready.set()
                except Exception as exc:
                    errors.append(exc)
                    ready.set()

            worker = threading.Thread(target=writer)
            worker.start()
            try:
                assert ready.wait(10)
                if errors:
                    raise errors[0]
                for i in range(rounds):
                    attempted += 1
                    base = 5 + i * 3
                    payload = (request(4, 0, [base, 4096]) + request(4, 0, [base + 1, size])
                               + request(base, 1) + request(base + 1, 1))
                    rights = array("i", [first.fileno(), second.fileno()])
                    n = peer.sendmsg([payload], [(socket.SOL_SOCKET, socket.SCM_RIGHTS, rights)])
                    assert n > 0
                    if n < len(payload):
                        peer.sendall(payload[n:])
                    sync(peer, base + 2)
            finally:
                done.set()
                worker.join(10)
                print("rounds attempted", attempted, "writes", writes, flush=True)
            assert not worker.is_alive()
            if errors:
                raise errors[0]
            assert writes > 1
            sync(peer, 5 + rounds * 3)
            print("Wayland concurrent SHM export passed", rounds, flush=True)


if __name__ == '__main__':
    main()
