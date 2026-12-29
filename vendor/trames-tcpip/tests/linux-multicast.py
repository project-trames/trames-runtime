#!/usr/bin/env python3
"""Exercise IGMP and MLD host behavior between Linux and a Rust Ethernet port.

cargo build --locked --example multicast --features ethernet,multicast
sudo unshare -n python3 -I tests/linux-multicast.py target/debug/examples/multicast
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

GROUPS = {"224.0.0.251": 5353, "ff02::fb": 5353, "239.255.255.250": 1900,
          "ff02::c": 1900, "232.1.2.3": 5001, "ff32::123": 5001}
V4 = socket.AF_INET
V6 = socket.AF_INET6
MEMBERS = {V4: ("192.0.2.1", "192.0.2.3"), V6: ("fe80::1", "fe80::3")}
PEER = {V4: "192.0.2.2", V6: "fe80::2"}


def packed(addr):
    return ipaddress.ip_address(addr).packed


def csum(body):
    if len(body) % 2:
        body += b"\0"
    value = sum(struct.unpack("!%dH" % (len(body) // 2), body))
    while value >> 16:
        value = (value >> 16) + (value & 65535)
    return struct.pack("!H", 65535 - value)


def family(g):
    return V6 if ":" in g else V4


def setup(tap):
    if os.stat("/proc/self/ns/net").st_ino == os.stat("/proc/1/ns/net").st_ino:
        raise RuntimeError("use an isolated network namespace")
    if any(name != "lo" for _, name in socket.if_nameindex()):
        raise RuntimeError("use a fresh namespace without other interfaces")
    fcntl.ioctl(tap, 0x400454ca, struct.pack("16sH22x", b"groups0", 0x1002))
    for command in ("link set lo up", "link set groups0 addrgenmode none",
                    "link set groups0 address 02:00:00:00:00:01 up",
                    "addr add 192.0.2.1/24 dev groups0", "addr add 192.0.2.3/24 dev groups0",
                    "-6 addr add fe80::1/64 dev groups0 nodad",
                    "-6 addr add fe80::3/64 dev groups0 nodad"):
        subprocess.run(["ip", *command.split()], check=True)
    index = socket.if_nametoindex("groups0")
    if os.geteuid() == 0 and "SUDO_UID" in os.environ:
        os.setgroups([])
        os.setgid(int(os.environ["SUDO_GID"]))
        os.setuid(int(os.environ["SUDO_UID"]))
    return index


def udp(stack, af, index, group=None, source=None):
    sock = stack.enter_context(socket.socket(af, socket.SOCK_DGRAM))
    if af == V4:
        sock.setsockopt(0, socket.IP_MULTICAST_IF, packed(source or MEMBERS[af][0]))
        sock.setsockopt(0, socket.IP_MULTICAST_LOOP, 0)
        sock.setsockopt(0, socket.IP_MULTICAST_TTL, 7)
        sock.setsockopt(0, 12, 1)  # IP_RECVTTL
        sock.setsockopt(0, 8, 1)   # IP_PKTINFO
        sock.bind((source or "", GROUPS[group] if group else 0))
        if group:
            sock.setsockopt(0, socket.IP_ADD_MEMBERSHIP, packed(group) + packed(MEMBERS[V4][0]))
    else:
        sock.setsockopt(41, socket.IPV6_V6ONLY, 1)
        sock.setsockopt(41, socket.IPV6_MULTICAST_IF, index)
        sock.setsockopt(41, socket.IPV6_MULTICAST_LOOP, 0)
        sock.setsockopt(41, socket.IPV6_MULTICAST_HOPS, 7)
        sock.setsockopt(41, socket.IPV6_RECVHOPLIMIT, 1)
        sock.setsockopt(41, socket.IPV6_RECVPKTINFO, 1)
        sock.bind((source or "::", GROUPS[group] if group else 0, 0, index if source else 0))
        if group:
            sock.setsockopt(41, socket.IPV6_JOIN_GROUP, packed(group) + struct.pack("I", index))
    return sock


def query(af, version):
    """A general query on this private link. Use the Linux peer's source."""
    src = packed(MEMBERS[af][0])
    if af == V4:
        dst = packed("224.0.0.1")
        alert = bytes.fromhex("94040000") if version > 1 else b""
        h = struct.pack("!BBHHHBBH4s4s", 0x46 if alert else 0x45, 0,
                        28 + len(alert) + (4 if version == 3 else 0), 0, 0, 1, 2, 0, src, dst) + alert
        h = h[:10] + csum(h) + h[12:]
        body = bytes([17, 1 if version > 1 else 0]) + bytes(6)
        if version == 3:
            body += bytes([2, 125, 0, 0])
        pseudo = b""
        eth = "01005e0000010200000000010800"
    else:
        dst = packed("ff02::1")
        body = bytes.fromhex("8200000000640000") + bytes(16)
        if version == 2:
            body += bytes([2, 125, 0, 0])
        h = struct.pack("!IHBB16s16s", 6 << 28, len(body) + 8, 0, 1, src, dst)
        h += bytes.fromhex("3a00050200000100")
        pseudo = src + dst + struct.pack("!II", len(body), 58)
        eth = "33330000000102000000000186dd"
    return bytes.fromhex(eth) + h + body[:2] + csum(pseudo + body) + body[4:]


def report(frame):
    """Independently check Rust reports before reflecting them to Linux."""
    ip = frame[14:]
    if frame[12:14] == b"\x08\x00" and ip[9] == 2:
        assert ip[0] == 0x46 and ip[8] == 1 and ip[20:24] == bytes.fromhex("94040000")
        assert csum(ip[:24]) == bytes(2)
        body = ip[24:int.from_bytes(ip[2:4], "big")]
        assert csum(body) == bytes(2) and ip[12:16] == packed(PEER[V4])
        w = 4
        dst = ip[16:20]
        if body[0] == 0x22:
            assert dst == packed("224.0.0.22") and frame[:6] == bytes.fromhex("01005e000016")
    elif frame[12:14] == b"\x86\xdd" and ip[6] == 0:
        assert ip[7] == 1 and ip[40:46] == bytes.fromhex("3a0005020000")
        body = ip[48:40 + int.from_bytes(ip[4:6], "big")]
        assert csum(ip[8:40] + struct.pack("!II", len(body), 58) + body) == bytes(2)
        assert ip[8:24] == packed(PEER[V6])
        w = 16
        dst = ip[24:40]
        if body[0] == 143:
            assert dst == packed("ff02::16") and frame[:6] == bytes.fromhex("333300000016")
    else:
        return None
    if body[0] in (0x22, 143):
        assert body[6:8] == b"\0\1"
        n = int.from_bytes(body[10:12], "big")
        assert len(body) == 12 + (1 + n) * w
        group = str(ipaddress.ip_address(body[12:12 + w]))
        sources = body[12 + w:]
        if GROUPS.get(group) == 5001 and body[8] in (1, 5, 6):
            assert sources == packed(MEMBERS[family(group)][0])
        return group, body[8]
    assert body[0] in (18, 22, 131) and body[-w:] == dst
    return str(ipaddress.ip_address(dst)), body[0]


def check_reply(sock, group, index, replies):
    data, cmsg, flags, addr = sock.recvmsg(65536, 256)
    af = sock.family
    assert not flags and addr[0] == PEER[af] and addr[1] == GROUPS[group], addr
    anc = {kind: info for _, kind, info in cmsg}
    hop = 2 if af == V4 else socket.IPV6_HOPLIMIT
    info = anc[8 if af == V4 else socket.IPV6_PKTINFO]
    assert struct.unpack("i", anc[hop])[0] == 9
    if af == V4:
        assert info[-4:] == packed(group) and struct.unpack_from("I", info)[0] == index
    else:
        assert info[:16] == packed(group) and struct.unpack_from("I", info, 16)[0] == index
    replies[group, data] += 1
def exercise(tap, pipe, proc, index, receivers, senders):
    reports = collections.Counter()
    replies = collections.Counter()
    expected = collections.Counter()
    dropped = set()

    def pump(done, timeout=4):
        until = time.monotonic() + timeout
        while not done():
            left = until - time.monotonic()
            if left <= 0 or proc.poll() is not None:
                raise AssertionError((reports, list(expected - replies), list(replies - expected), proc.poll()))
            for fd in select.select([tap, pipe, *receivers], [], [], min(left, .5))[0]:
                if fd == tap:
                    pipe.send(tap.read(2048))
                elif fd == pipe:
                    frame = pipe.recv(2048)
                    msg = report(frame)
                    if msg and msg[0] in GROUPS:
                        reports[msg] += 1
                        if msg[0] not in dropped:
                            dropped.add(msg[0])
                            continue
                    tap.write(frame)
                else:
                    check_reply(fd, receivers[fd], index, replies)

    def all_reports(asm, ssm, count=1):
        return all(reports[g, ssm if port == 5001 else asm] >= count for g, port in GROUPS.items())

    pump(lambda: all_reports(4, 5, 2))
    assert dropped == set(GROUPS)
    print("recovered all six lost joins")
    for af, v in ((V4, 3), (V6, 2)):
        pipe.send(query(af, v))
    pump(lambda: all_reports(2, 1))
    print("IGMPv3 and MLDv2 current state with matching source lists")
    for g, port in GROUPS.items():
        af = family(g)
        target = (g, port) if af == V4 else (g, port, 0, index)
        for n, source in enumerate(MEMBERS[af]):
            data = f"{g} from {source}".encode()
            if n == 0 and port == 1900:
                data += bytes(range(251)) * 14   # exercise both fragmentation paths
            if port != 5001:
                expected[g, b"\0" + data] += 1
            if n == 0:
                expected[g, b"\1" + data] += 1
            senders[source].sendto(data, target)
    pump(lambda: replies == expected)
    pipe.send(b"L")
    pump(lambda: all_reports(3, 6))
    print("IPv4 + IPv6 mDNS/SSDP transport, source filtering, fragments and leave")
    pipe.send(b"J")
    pump(lambda: all_reports(4, 5, 3))
    for af, v in ((V4, 2), (V6, 1)):
        pipe.send(query(af, v))
    pump(lambda: all(reports[g, 22 if family(g) == V4 else 131] for g, port in GROUPS.items()
                     if port != 5001))
    pipe.send(query(V4, 1))
    pump(lambda: all(reports[g, 18] for g in ("224.0.0.251", "239.255.255.250")), 12)
    assert replies == expected
    pipe.send(b"Q")
    assert proc.wait(timeout=3) == 0
    print(f"IGMPv1/v2 + MLDv1 fallback, {sum(replies.values())} exact UDP deliveries, no duplicates")


def main():
    if not __debug__:
        raise RuntimeError("assertions must be enabled")
    with contextlib.ExitStack() as stack:
        tap = stack.enter_context(open("/dev/net/tun", "r+b", buffering=0))
        index = setup(tap)
        receivers = {udp(stack, family(g), index, group=g): g for g in GROUPS}
        senders = {src: udp(stack, af, index, source=src) for af, pair in MEMBERS.items() for src in pair}
        parent, child = socket.socketpair(socket.AF_UNIX, socket.SOCK_DGRAM)
        with parent, child, subprocess.Popen([sys.argv[1]], stdin=child) as proc:
            try:
                exercise(tap, parent, proc, index, receivers, senders)
            finally:
                if proc.poll() is None:
                    proc.terminate()


if __name__ == "__main__":
    main()
