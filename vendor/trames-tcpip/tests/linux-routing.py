#!/usr/bin/env python3
"""Two isolated Linux IP stacks connected only by the Rust router example.

Requires Linux, Python 3.12+, iproute2 and TUN/TAP.
cargo build --locked --features routing,ethernet --example routing
sudo unshare -n python3 -I tests/linux-routing.py target/debug/examples/routing
"""
import contextlib
import errno
import fcntl
import os
import select
import socket
import struct
import subprocess
import sys
import threading


V4, V6 = socket.AF_INET, socket.AF_INET6
UDP, TCP = socket.SOCK_DGRAM, socket.SOCK_STREAM
ALIAS = {V4: "192.0.2.77", V6: "2001:db8:55::77"}
# Linux socket options not exposed by every Python build.
RECVERR = {V4: 11, V6: 25}
DISCOVER = {V4: 10, V6: 23}
MTU = {V4: 14, V6: 24}
LEVEL = {V4: socket.IPPROTO_IP, V6: socket.IPPROTO_IPV6}
SEND_HOPS = {V4: socket.IP_TTL, V6: socket.IPV6_UNICAST_HOPS}
RECV_HOPS = {V4: 12, V6: socket.IPV6_RECVHOPLIMIT}
HOPS = {V4: socket.IP_TTL, V6: socket.IPV6_HOPLIMIT}


def address(family, side, host=2):
    return f"10.{side}.0.{host}" if family == V4 else f"fd00:{side}::{host}"


def isolated():
    if os.stat("/proc/self/ns/net").st_ino == os.stat("/proc/1/ns/net").st_ino:
        raise RuntimeError("use unshare -n outside the host namespace")
    if [name for _, name in socket.if_nameindex()] != ["lo"]:
        raise RuntimeError("the test needs a fresh network namespace")


class Peer:
    def __init__(self, stack, side):
        isolated()
        self.side = side
        self.tap = stack.enter_context(open("/dev/net/tun", "r+b", buffering=0))
        fcntl.ioctl(self.tap, 0x400454ca, struct.pack("16sH22x", b"edge0", 0x1002))
        for command in (
            "link set lo up", "link set edge0 addrgenmode none",
            f"link set edge0 address 02:00:00:00:0{side}:02 mtu {1500 if side == 1 else 1280} up",
            f"addr add {address(V4, side)}/24 dev edge0",
            "-6 addr add fe80::2/64 dev edge0 nodad",
            f"-6 addr add {address(V6, side)}/64 dev edge0 nodad",
            f"route add default via {address(V4, side, 1)} dev edge0",
            "-6 route add default via fe80::1 dev edge0",
        ):
            subprocess.run(["ip", *command.split()], check=True)
        if side == 2:
            for command in (f"addr add {ALIAS[V4]}/32 dev lo",
                            f"-6 addr add {ALIAS[V6]}/128 dev lo nodad"):
                subprocess.run(["ip", *command.split()], check=True)
        self.index = socket.if_nametoindex("edge0")
        self.sockets = {}
        # A socket retains the namespace it was created in. Open every
        # descriptor before moving the caller to the second namespace.
        for af in (V4, V6):
            for name in ("local", "udp", "alias", "ttl", "large", "unreachable",
                         "fragments", "connector", "listener"):
                kind = TCP if name in ("connector", "listener") else UDP
                s = stack.enter_context(socket.socket(af, kind))
                s.settimeout(4)
                if af == V6:
                    s.setsockopt(LEVEL[af], socket.IPV6_V6ONLY, 1)
                if name == "local" and af == V6:
                    s.bind(("fe80::2", 7100, 0, self.index))
                else:
                    host = ALIAS[af] if name == "alias" and side == 2 else address(af, side)
                    s.bind((host, 0))
                if name == "listener":
                    s.listen()
                self.sockets[af, name] = s

    def __getitem__(self, key):
        return self.sockets[key]


def bridge(stop, pipe, peers, errors):
    taps = {p.tap: p.side for p in peers}
    try:
        while not stop.is_set():
            for fd in select.select([*taps, pipe], [], [], 0.05)[0]:
                if fd is pipe:
                    frame = pipe.recv(2048)
                    assert len(frame) >= 15 and frame[0] in (1, 2)
                    tap = peers[frame[0] - 1].tap
                    assert tap.write(frame[1:]) == len(frame) - 1
                else:
                    frame = bytes([taps[fd]]) + fd.read(2048)
                    assert pipe.send(frame) == len(frame)
    except BaseException as exc:
        errors.append(exc)


def local(af, p):
    s = p[af, "local"]
    router = (address(af, p.side, 1), 7000) if af == V4 else ("fe80::1", 7000, 0, p.index)
    s.sendto(b"local", router)
    data, src = s.recvfrom(100)
    assert data == bytes([p.side]) + b"local" and src[:2] == router[:2], (data, src)
    if af == V6:
        assert src[3] == p.index


def datagram(af, left, right, name, payload):
    src, dst = left[af, name], right[af, name]
    if name == "fragments":
        src.setsockopt(LEVEL[af], DISCOVER[af], 0)  # IP_PMTUDISC_DONT
    src.setsockopt(LEVEL[af], SEND_HOPS[af], 37)
    dst.setsockopt(LEVEL[af], RECV_HOPS[af], 1)
    src.sendto(payload, dst.getsockname())
    data, anc, _, peer = dst.recvmsg(4096, 256)
    assert data == payload and peer[:2] == src.getsockname()[:2]
    assert any(level == LEVEL[af] and kind == HOPS[af] and struct.unpack("i", v)[0] == 36
               for level, kind, v in anc), anc
    dst.sendto(b"response", peer)
    data, peer = src.recvfrom(64)
    assert data == b"response" and peer[:2] == dst.getsockname()[:2]


def read_exact(s, length):
    data = bytearray()
    while len(data) < length:
        block = s.recv(length - len(data))
        assert block
        data.extend(block)
    return bytes(data)


def stream(af, left, right):
    c, listener = left[af, "connector"], right[af, "listener"]
    c.connect(listener.getsockname())
    s, peer = listener.accept()
    with s:
        s.settimeout(4)
        assert peer[:2] == c.getsockname()[:2]
        data = bytes(range(256)) * 128
        c.sendall(data)
        assert read_exact(s, len(data)) == data
        s.sendall(data[::-1])
        assert read_exact(c, len(data)) == data[::-1]
        c.shutdown(socket.SHUT_WR)
        assert s.recv(1) == b""
        s.shutdown(socket.SHUT_WR)
        assert c.recv(1) == b""


def diagnostic(af, left, name):
    s = left[af, name]
    target = address(af, 2)
    s.setsockopt(LEVEL[af], RECVERR[af], 1)
    if name == "ttl":
        s.setsockopt(LEVEL[af], SEND_HOPS[af], 1)
        expected = (11, 0) if af == V4 else (3, 0)
    elif name == "unreachable":
        target = "198.51.100.10" if af == V4 else "2001:db8:99::1"
        expected = (3, 0) if af == V4 else (1, 0)
    else:
        s.setsockopt(LEVEL[af], DISCOVER[af], 2)  # IP_PMTUDISC_DO
        expected = (3, 4) if af == V4 else (2, 0)
    s.connect((target, 7900))
    payload = b"x" * (1330 if name == "large" else 32)
    s.send(payload)
    poll = select.poll()
    poll.register(s, select.POLLERR)
    assert poll.poll(4000), name
    s.setblocking(False)
    data, anc, _, peer = s.recvmsg(1600, 512, socket.MSG_ERRQUEUE)
    assert peer[:2] == (target, 7900) and data and payload.startswith(data)
    report = next(v for level, kind, v in anc if (level, kind) == (LEVEL[af], RECVERR[af]))
    err, origin, kind, code, _, info, _ = struct.unpack_from("=IBBBBII", report)
    assert origin == (2 if af == V4 else 3) and (kind, code) == expected, (name, origin, kind, code)
    if name == "large":
        assert err == errno.EMSGSIZE and info == 1280, (err, info)
        assert s.getsockopt(LEVEL[af], MTU[af]) == 1280


def run(left, right):
    for af in (V4, V6):
        family = "IPv4" if af == V4 else "IPv6"
        for p in (left, right):
            local(af, p)
        datagram(af, left, right, "udp", b"direct")
        datagram(af, left, right, "alias", b"via gateway")
        print(f"{family} local sockets, UDP, next hop and hop count passed")
        if af == V4:
            datagram(af, left, right, "fragments", b"fragment" * 180)
            print("Linux reassembled the IPv4 datagram over the 1280-byte link")
        stream(af, left, right)
        stream(af, right, left)
        print(f"{family} TCP in both directions with 32 KiB each way and FIN passed")
        for name in ("ttl", "unreachable", "large"):
            diagnostic(af, left, name)
        print(f"{family} Linux error queue and PMTU 1280 passed")


def main():
    if not __debug__:
        raise RuntimeError("run with assertions enabled")
    with contextlib.ExitStack() as stack:
        # Keep the first network alive even after the thread changes namespaces.
        stack.enter_context(open("/proc/self/ns/net", "rb"))
        left = Peer(stack, 1)
        os.unshare(os.CLONE_NEWNET)
        right = Peer(stack, 2)
        if os.geteuid() == 0 and "SUDO_UID" in os.environ:
            os.setgroups([])
            os.setgid(int(os.environ["SUDO_GID"]))
            os.setuid(int(os.environ["SUDO_UID"]))
        pipe, child = socket.socketpair(socket.AF_UNIX, socket.SOCK_DGRAM)
        with pipe, child, subprocess.Popen([sys.argv[1]], stdin=child) as proc:
            stop = threading.Event()
            errors = []
            pump = threading.Thread(target=bridge, args=(stop, pipe, [left, right], errors))
            pump.start()
            try:
                run(left, right)
            finally:
                stop.set()
                pump.join(2)
                if pump.is_alive() or proc.poll() is not None:
                    proc.kill()
                else:
                    pipe.send(b"\0")
                try:
                    proc.wait(timeout=2)
                except subprocess.TimeoutExpired:
                    proc.kill()
                    proc.wait()
                if errors:
                    raise errors[0]
            assert proc.returncode == 0


if __name__ == "__main__":
    main()
