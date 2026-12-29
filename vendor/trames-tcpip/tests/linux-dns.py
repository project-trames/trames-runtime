#!/usr/bin/env python3
"""Native Linux DNS and DNS-SD peer for the caller-driven Rust example.

cargo build --locked --example dns --features ethernet,mdns
sudo unshare -n python3 -I tests/linux-dns.py target/debug/examples/dns
"""
import collections
import contextlib
import fcntl
import ipaddress
import os
import select
import socket
import struct
import subprocess
import sys
import time


V4, V6 = socket.AF_INET, socket.AF_INET6
HOSTS = {V4: "192.0.2.1", V6: "fd00::1"}
GROUPS = {V4: "224.0.0.251", V6: "ff02::fb"}
HTTP = (b"_http", b"_tcp", b"local")
DEMO = (b"_demo", b"_udp", b"local")
INSTANCE = (b"Demo.Peer",) + DEMO
LINUX = (b"linux", b"local")
RUST = (b"rust", b"local")
WEB = (b"Rust.Dev",) + HTTP
A, CNAME, SOA, PTR, TXT, AAAA, SRV = 1, 5, 6, 12, 16, 28, 33


def setup(tap):
    if os.stat("/proc/self/ns/net").st_ino == os.stat("/proc/1/ns/net").st_ino:
        raise RuntimeError("use an isolated network namespace")
    if any(n != "lo" for _, n in socket.if_nameindex()):
        raise RuntimeError("use a fresh namespace with only loopback")
    fcntl.ioctl(tap, 0x400454ca, struct.pack("16sH22x", b"dns0", 0x1002))
    for command in ("link set lo up", "link set dns0 addrgenmode none",
                    "link set dns0 address 02:00:00:00:00:01 up",
                    "addr add 192.0.2.1/24 dev dns0", "-6 addr add fe80::1/64 dev dns0 nodad",
                    "-6 addr add fd00::1/64 dev dns0 nodad"):
        subprocess.run(["ip", *command.split()], check=True)
    if os.geteuid() == 0 and "SUDO_UID" in os.environ:
        os.setgroups([])
        os.setgid(int(os.environ["SUDO_GID"]))
        os.setuid(int(os.environ["SUDO_UID"]))
    return socket.if_nametoindex("dns0")


def packed(addr):
    return ipaddress.ip_address(addr).packed


def label(data):
    return bytes([len(data)]) + data


def name(parts):
    return b"".join(map(label, parts)) + b"\0"


def read_name(data, pos):
    parts = []
    while data[pos]:
        n = data[pos]
        if n >= 192:
            ref = struct.unpack_from("!H", data, pos)[0] & 16383
            assert 12 <= ref < pos
            return tuple(parts) + read_name(data, ref)[0], pos + 2
        assert n <= 63
        parts.append(data[pos + 1:pos + n + 1])
        pos += 1 + n
    return tuple(parts), pos + 1


def record(owner, kind, value, ttl=120, cls=1):
    return owner + struct.pack("!HHIH", kind, cls, ttl, len(value)) + value


def parse(data):
    tid, flags, qd, an, ns, ar = struct.unpack_from("!6H", data)
    pos = 12
    questions, records = [], []
    for _ in range(qd):
        owner, pos = read_name(data, pos)
        questions.append((owner, *struct.unpack_from("!HH", data, pos)))
        pos += 4
    for _ in range(an + ns + ar):
        owner, pos = read_name(data, pos)
        kind, cls, ttl, size = struct.unpack_from("!HHIH", data, pos)
        pos += 10
        end = pos + size
        if kind == PTR:
            value, pos = read_name(data, pos)
        elif kind == SRV:
            target, pos2 = read_name(data, pos + 6)
            value = (*struct.unpack_from("!HHH", data, pos), target)
            pos = pos2
        else:
            value = data[pos:end]
            pos = end
        assert pos == end
        records.append((owner, kind, cls, ttl, value))
    assert pos == len(data)
    return tid, flags, questions, records


def answer(query, af, tcp, seen):
    tid, flags, questions, records = parse(query)
    assert flags == 0x100 and not records and len(questions) == 1
    parts, kind, cls = questions[0]
    assert cls == 1
    n = b".".join(parts)
    seen[n, kind, af, tcp] += 1
    owner = b"\xc0\x0c"
    flags = 0x8180
    rr, authority = [], []
    if n == b"failover.example" and af == V6:
        return None
    if n == b"large.example":
        if not tcp:
            flags |= 0x200
        else:
            rr.append(record(owner, TXT, label(b"*" * 250) * 80))
    elif n == b"absent.example":
        assert kind == A
        flags |= 3
        zone = name((b"example",))
        soa = label(b"ns") + zone + label(b"mail") + zone + struct.pack("!5I", 1, 60, 30, 600, 30)
        authority.append(record(zone, SOA, soa))
    elif n == b"alias.example":
        edge = name((b"edge", b"example"))
        rr.extend([record(owner, CNAME, edge, 60), record(edge, A, packed(HOSTS[V4]))])
    elif kind == PTR:
        rr.append(record(owner, PTR, name((b"rust", b"example"))))
    else:
        assert n in (b"failover.example", b"v6.example", b"v4.example")
        addr = HOSTS[V4] if kind == A else ("fd00::99" if n == b"v4.example" else HOSTS[V6])
        rr.append(record(owner, kind, packed(addr)))
    head = struct.pack("!6H", tid, flags, 1, len(rr), len(authority), 0)
    return head + query[12:] + b"".join(rr + authority)


def mdns(stack, af, index):
    s = stack.enter_context(socket.socket(af, socket.SOCK_DGRAM))
    group = packed(GROUPS[af])
    if af == V4:
        s.setsockopt(0, socket.IP_MULTICAST_IF, packed(HOSTS[af]))
        s.setsockopt(0, socket.IP_MULTICAST_TTL, 255)
        s.setsockopt(0, socket.IP_MULTICAST_LOOP, 0)
        s.setsockopt(0, 12, 1)  # IP_RECVTTL
        s.setsockopt(0, 8, 1)   # IP_PKTINFO
        s.bind(("", 5353))
        s.setsockopt(0, socket.IP_ADD_MEMBERSHIP, group + packed(HOSTS[af]))
    else:
        s.setsockopt(41, socket.IPV6_V6ONLY, 1)
        s.setsockopt(41, socket.IPV6_MULTICAST_IF, index)
        s.setsockopt(41, socket.IPV6_MULTICAST_HOPS, 255)
        s.setsockopt(41, socket.IPV6_MULTICAST_LOOP, 0)
        s.setsockopt(41, socket.IPV6_RECVHOPLIMIT, 1)
        s.setsockopt(41, socket.IPV6_RECVPKTINFO, 1)
        s.bind(("::", 5353))
        s.setsockopt(41, socket.IPV6_JOIN_GROUP, group + struct.pack("I", index))
    return s


def send_group(s, index, data):
    dst = (GROUPS[s.family], 5353)
    s.sendto(data, dst if s.family == V4 else (*dst, 0, index))


def advertise(s, index, owner, kind, ttl=120):
    # Split the dependency chain across packets and IP versions.
    af, value = {
        (DEMO, PTR): (V4, name(INSTANCE)),
        (INSTANCE, SRV): (V6, struct.pack("!3H", 0, 0, 9050) + name(LINUX)),
        (INSTANCE, TXT): (V4, label(b"key=\0\xff")),
        (LINUX, A): (V4, packed(HOSTS[V4])),
        (LINUX, AAAA): (V6, packed(HOSTS[V6])),
    }[owner, kind]
    if s.family == af:
        data = record(name(owner), kind, value, ttl, 1 if kind == PTR else 0x8001)
        send_group(s, index, struct.pack("!6H", 0, 0x8400, 0, 1, 0, 0) + data)


def discovery(s, index, counts, withdrawing):
    data, control, _, peer = s.recvmsg(9000, 256)
    assert peer[1] == 5353
    meta = {key: v for level, key, v in control}
    if s.family == V4:
        ttl, dest = meta[socket.IP_TTL], meta[8][8:12]
    else:
        ttl, dest = meta[socket.IPV6_HOPLIMIT], meta[socket.IPV6_PKTINFO][:16]
    assert struct.unpack("i", ttl)[0] == 255
    multicast = dest == packed(GROUPS[s.family])
    tid, flags, questions, answers = parse(data)
    assert tid == 0
    if flags == 0:
        assert multicast
        for owner, kind, cls in questions:
            if kind == 255:
                assert cls == 0x8001 and owner in (WEB, RUST)
                counts["probe", s.family, owner] += 1
            elif not withdrawing:
                assert cls == 1
                advertise(s, index, owner, kind)
        return
    assert flags == 0x8400 and not questions
    records = {(n, k): (cls, ttl, value) for n, k, cls, ttl, value in answers}
    ttl = records[HTTP, PTR][1]
    assert records[HTTP, PTR] == (1, ttl, WEB)
    assert records[WEB, SRV] == (0x8001, 120 if ttl else 0, (0, 0, 8080, RUST))
    assert records[WEB, TXT][2] == label(b"path=/hello")
    assert records[RUST, A][2] == packed("192.0.2.2")
    assert records[RUST, AAAA][2] == packed("fd00::2")
    if multicast:
        counts["announce" if ttl else "goodbye", s.family] += 1
        if not ttl:
            assert all(t == 0 for _, _, _, t, _ in answers)
        elif counts["announce", s.family] == 2:
            qu = name(HTTP) + struct.pack("!HH", PTR, 0x8001)
            send_group(s, index, struct.pack("!6H", 0, 0, 1, 0, 0, 0) + qu)
    else:
        counts["unicast", s.family] += 1
def exercise(stack, tap, pipe, proc, index):
    listeners, streams, servers = {}, {}, {}
    groups = {af: mdns(stack, af, index) for af in HOSTS}
    for af, addr in HOSTS.items():
        server = stack.enter_context(socket.socket(af, socket.SOCK_DGRAM))
        server.bind((addr, 1053))
        servers[server] = af
        for port in (1053, 18080):
            listener = stack.enter_context(socket.socket(af, socket.SOCK_STREAM))
            listener.bind((addr, port))
            listener.listen()
            listeners[listener] = port
    counts, seen = collections.Counter(), collections.Counter()
    ready, leaving = False, None
    deadline = time.monotonic() + 12
    while time.monotonic() < deadline:
        readers = [tap, pipe, *listeners, *streams, *servers, *groups.values()]
        for s in select.select(readers, [], [], 0.05)[0]:
            if s is tap:
                pipe.send(os.read(tap.fileno(), 2048))
            elif s is pipe:
                packet = pipe.recv(2048)
                if packet == b"Y":
                    ready = True
                else:
                    assert tap.write(packet) == len(packet)
            elif s in listeners:
                conn, _ = s.accept()
                streams[stack.enter_context(conn)] = (listeners[s], bytearray())
            elif s in streams:
                port, buf = streams[s]
                data = s.recv(4096)
                assert data
                buf.extend(data)
                if port == 1053:
                    if len(buf) < 2 or len(buf) < 2 + int.from_bytes(buf[:2], "big"):
                        continue
                    body = answer(buf[2:], s.family, True, seen)
                    s.setsockopt(socket.IPPROTO_TCP, socket.TCP_NODELAY, 1)
                    size = struct.pack("!H", len(body))
                    s.sendall(size[:1])
                    s.sendall(size[1:] + body)
                else:
                    family = 4 if s.family == V4 else 6
                    assert buf == bytes([family])
                    s.sendall(bytes([family + 1]))
                    counts["echo", s.family] += 1
                s.shutdown(socket.SHUT_WR)
                del streams[s]
            elif s in servers:
                request, source = s.recvfrom(4096)
                body = answer(request, s.family, False, seen)
                if body:
                    s.sendto(body, source)
            else:
                discovery(s, index, counts, leaving is not None)
        assert proc.poll() is None, proc.returncode
        if ready and leaving is None and all(counts["unicast", af] for af in HOSTS):
            assert seen[b"alias.example", A, V6, False] == seen[b"absent.example", A, V6, False] == 1
            assert seen[b"failover.example", AAAA, V6, False] == seen[b"failover.example", AAAA, V4, False] == 1
            assert seen[b"large.example", TXT, V6, False] == seen[b"large.example", TXT, V6, True] == 1
            print("DNS UDP/TCP, split 20 KiB TXT, CNAME, PTR, negative caching and IPv6 to IPv4 failover")
            assert all(counts["echo", af] == 1 for af in HOSTS)
            print("Happy Eyeballs reached native IPv6 and native IPv4 after unanswered IPv6 neighbor discovery")
            assert all(counts["probe", af, n] == 3 for af in HOSTS for n in (RUST, WEB))
            print("mDNS probes, announcements, QU and split PTR/SRV/TXT/A/AAAA discovery on both families")
            advertise(groups[V4], index, DEMO, PTR, 0)
            pipe.send(b"W")
            leaving = time.monotonic()
        if leaving is not None and time.monotonic() - leaving > 1.2 and all(
                counts["goodbye", af] == 1 for af in HOSTS):
            pipe.send(b"Q")
            assert proc.wait(timeout=3) == 0
            print("DNS-SD withdrew both publications after the one-second goodbye grace period")
            return
    raise AssertionError((ready, counts, seen))


def main():
    if not __debug__:
        raise RuntimeError("assertions must be enabled")
    with contextlib.ExitStack() as stack:
        tap = stack.enter_context(open("/dev/net/tun", "r+b", buffering=0))
        index = setup(tap)
        parent, child = socket.socketpair(socket.AF_UNIX, socket.SOCK_DGRAM)
        with parent, child, subprocess.Popen([sys.argv[1]], stdin=child) as proc:
            try:
                exercise(stack, tap, parent, proc, index)
            finally:
                if proc.poll() is None:
                    proc.terminate()


if __name__ == "__main__":
    main()
