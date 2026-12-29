#!/usr/bin/env python3
"""Exercise both Fast Open roles with a real Linux peer.

Build with cargo build --release --locked --example fast_open, then run
sudo unshare -n python3 -IB tests/linux-fast-open.py target/release/examples/fast_open
in a fresh private network namespace. The TUN setup drops sudo privileges.
"""
import argparse
from concurrent.futures import Future
import os
from pathlib import Path
import runpy
import select
import socket
import subprocess
import threading
import time

REQUEST = b"read-only echo"
TCP_FASTOPEN = 23
TCPI_OPT_SYN_DATA = 32


def native(listener, family, peer, result):
    try:
        for warm in (False, True):
            if listener:
                conn, _ = listener.accept()
            else:
                conn = socket.socket(family, socket.SOCK_STREAM)
            with conn:
                if not listener:
                    sent = conn.sendto(REQUEST, socket.MSG_FASTOPEN, (peer, 4200))
                    assert sent == len(REQUEST)
                data = conn.recv(len(REQUEST), socket.MSG_WAITALL)
                assert data == REQUEST, data
                if listener:
                    conn.sendall(data)
                info = conn.getsockopt(socket.IPPROTO_TCP, socket.TCP_INFO, 8)
                assert bool(info[5] & TCPI_OPT_SYN_DATA) == warm, (warm, info)
                assert conn.recv(1) == b"", "duplicate data"
        result.set_result(None)
    except BaseException as error:
        result.set_exception(error)


def observe(packet, trace):
    # The fixture uses base IP headers with no extensions.
    v4 = packet[0] >> 4 == 4
    if packet[9 if v4 else 6] != socket.IPPROTO_TCP:
        return
    tcp = packet[4 * (packet[0] & 15) if v4 else 40:]
    if tcp[13] & 2:
        trace[bool(tcp[13] & 16)].append(tcp[4 * (tcp[12] >> 4):])


def check(tun, binary, family, host, peer, role, server):
    listener = None
    if role == "client":
        listener = server
        listener.setsockopt(socket.IPPROTO_TCP, TCP_FASTOPEN, 4)
        listener.bind((host, 4100))
        listener.listen(4)
    result = Future()
    trace = [[], []]
    parent, child = socket.socketpair(socket.AF_UNIX, socket.SOCK_DGRAM)
    with parent, child, subprocess.Popen([binary, role, peer, host], stdin=child) as stack:
        threading.Thread(target=native, args=(listener, family, peer, result), daemon=True).start()
        deadline = time.monotonic() + 8
        try:
            while stack.poll() is None or not result.done():
                if stack.poll() not in (None, 0):
                    raise RuntimeError((role, stack.returncode, trace))
                if time.monotonic() > deadline:
                    raise TimeoutError((role, trace))
                if result.done():
                    result.result()
                for source in select.select([parent, tun], [], [], 0.05)[0]:
                    if source is parent:
                        packet = parent.recv(65536)
                        observe(packet, trace)
                        written = tun.write(packet)
                        assert written == len(packet)
                    elif stack.poll() is None:
                        packet = tun.read(65536)
                        observe(packet, trace)
                        written = parent.send(packet)
                        assert written == len(packet)
                    else:
                        tun.read(65536)
            result.result()
            assert stack.returncode == 0
        finally:
            if stack.poll() is None:
                stack.kill()
    syn, syn_ack = trace
    assert syn == [b"", REQUEST], trace
    assert syn_ack == [b"", REQUEST if role == "server" else b""], trace
    print(f"{family.name} Rust {role} cold + warm   SYN {list(map(len, syn))}   "
          f"SYN-ACK {list(map(len, syn_ack))}   TCP_INFO ok", flush=True)


def main():
    parser = argparse.ArgumentParser()
    parser.add_argument("binary")
    args = parser.parse_args()
    if not __debug__:
        raise RuntimeError("assertions must be enabled")
    if os.stat("/proc/self/ns/net").st_ino == os.stat("/proc/1/ns/net").st_ino:
        raise RuntimeError("use a fresh network namespace")
    fixture = runpy.run_path(str(Path(__file__).with_name("linux-interop.py")))
    Path("/proc/sys/net/ipv4/tcp_fastopen").write_text("3\n", encoding="ascii")
    with open("/dev/net/tun", "r+b", buffering=0) as tun:
        fixture["setup"](tun, False, False)
        for family, host, peer in fixture["PAIRS"]:
            for role in ("client", "server"):
                with socket.socket(family, socket.SOCK_STREAM) as server:
                    check(tun, args.binary, family, host, peer, role, server)


if __name__ == "__main__":
    main()
