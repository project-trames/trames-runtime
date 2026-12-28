#!/usr/bin/env python3
"""Linux TCP/UDP against the Rust IP layer using a disposable TUN or TAP interface.

Build with cargo build --example ip_echo --release --locked. Run inside a
fresh network namespace, e.g. unshare -Urn python3 -I tests/linux-interop.py
target/release/examples/ip_echo. Only the Python fixture configures the interface. Build with --features ethernet for --tap.
"""
import argparse
from collections import deque
import concurrent.futures
import contextlib
import fcntl
import os
import select
import socket
import struct
import subprocess
import threading
import time

PAIRS = [(socket.AF_INET, "192.0.2.1", "192.0.2.2"),
         (socket.AF_INET6, "2001:db8:1::1", "2001:db8:1::2")]


def setup(tun, tap, autoconf, ipv6_only=False):
    if os.stat("/proc/self/ns/net").st_ino == os.stat("/proc/1/ns/net").st_ino:
        raise RuntimeError("run in a disposable network namespace")
    # TUNSETIFF, (IFF_TAP or IFF_TUN) | IFF_NO_PI. The final close removes the device.
    fcntl.ioctl(tun, 0x400454ca, struct.pack("16sH22x", b"echo0", 0x1002 if tap else 0x1001))
    # Give the router a usable link-local address before its global prefix.
    # Early RAs sent from a global source must be rejected by the host.
    router = ["link set dev echo0 addrgenmode none", "-6 addr add fe80::1/64 dev echo0 nodad"] if autoconf else []
    v4 = [] if ipv6_only else ["addr add 192.0.2.1/24 dev echo0"]
    for cmd in ["link set lo up", *router, "link set echo0 mtu 1500 up", *v4,
                "-6 addr add 2001:db8:1::1/64 dev echo0 nodad"]:
        subprocess.run(["ip", *cmd.split()], check=True)
    # When started with sudo in a private network namespace, run both
    # application endpoints with the original user's credentials.
    if os.geteuid() == 0 and "SUDO_UID" in os.environ:
        os.setgroups([])
        os.setgid(int(os.environ["SUDO_GID"]))
        os.setuid(int(os.environ["SUDO_UID"]))


def stream(s, size, offset=0):
    s.settimeout(8)
    pattern = bytes((i + offset) % 251 for i in range(251))
    payload = (pattern * (size // 251 + 1))[:size]
    s.sendall(payload)
    s.shutdown(socket.SHUT_WR)
    response = bytearray()
    while part := s.recv(16384):
        response.extend(part)
    if response != payload:
        raise AssertionError((size, len(response)))


def concurrent_streams():
    # Each wave must fit in the example's 32 slots. Across waves it must
    # release completed sockets while retaining both UDP associations.
    width = 24

    def exchange(index, ready):
        family, _, peer = PAIRS[index % len(PAIRS)]
        with socket.socket(family, socket.SOCK_STREAM) as conn:
            conn.settimeout(8)
            conn.connect((peer, 4200))
            ready.wait()
            stream(conn, 131072 + index, index)

    with concurrent.futures.ThreadPoolExecutor(width) as pool:
        for wave in range(8):
            ready = threading.Barrier(width, timeout=8)
            futures = [pool.submit(exchange, wave * width + i, ready) for i in range(width)]
            for future in futures:
                future.result()
    print(f"8 waves of {width} concurrent TCP streams passed", flush=True)


def udp_segmentation(family, peer):
    # Linux GSO crosses an ordinary TUN as independent datagrams. In the
    # other direction ask the echo endpoint to segment a fragmented request.
    data = bytes(i % 251 for i in range(3605))
    for port in [4200, 4202]:
        with socket.socket(family, socket.SOCK_DGRAM) as sock:
            sock.settimeout(3)
            sock.connect((peer, port))
            controls = [(17, 103, struct.pack("=H", 1200))] if port == 4200 else []
            if sock.sendmsg([data], controls) != len(data):
                raise AssertionError(("short UDP send", peer, port))
            for start in range(0, len(data), 1200):
                if sock.recv(65535) != data[start:start + 1200]:
                    raise AssertionError(("UDP segment", peer, port, start))
    print(f"{peer} Linux and Rust UDP segmentation, 1200/1200/1200/5 passed", flush=True)


def soak(seconds, pid):
    """Keep one TCP and UDP socket per IP family open while recycling short flows."""
    start = time.monotonic()
    report_at = start + 30
    rounds = short = total = 0
    block = (bytes(range(251)) * 523)[:131071]

    def report():
        with open(f"/proc/{pid}/status", encoding="ascii") as status:
            memory = {line.split(":")[0]: int(line.split()[1]) for line in status
                      if line.startswith(("VmRSS:", "VmHWM:"))}
        print(f"soak elapsed={time.monotonic() - start:.2f}s rounds={rounds} "
              f"TCP_bytes_each_direction_per_family={total} short_connections={short} "
              f"Rust_KiB={memory}", flush=True)

    with contextlib.ExitStack() as sockets:
        links = []
        for family, _, peer in PAIRS:
            tcp = sockets.enter_context(socket.create_connection((peer, 4200), timeout=10))
            udp = sockets.enter_context(socket.socket(family, socket.SOCK_DGRAM))
            udp.settimeout(5)
            udp.connect((peer, 4200))
            links.append((peer, tcp, udp))
        while time.monotonic() < start + seconds:
            for index, (peer, tcp, udp) in enumerate(links):
                # Include a position and family tag at both ends of each block.
                tag = struct.pack("!BQ", index, total)
                message = tag + block + tag
                tcp.sendall(message)
                received = bytearray()
                while len(received) < len(message):
                    part = tcp.recv(len(message) - len(received))
                    if not part:
                        raise AssertionError(("early EOF", peer, total + len(received)))
                    received.extend(part)
                if received != message:
                    raise AssertionError(("stream data", peer, total))
                if rounds % 16 == 0:
                    if udp.send(tag) != len(tag) or udp.recv(65535) != tag:
                        raise AssertionError(("datagram", peer, total))
                if rounds % 64 == 0:
                    with socket.create_connection((peer, 4200), timeout=5) as conn:
                        stream(conn, 4097, short)
                        short += 1
            total += len(message)
            rounds += 1
            if time.monotonic() >= report_at:
                report()
                report_at = time.monotonic() + 30
        if not rounds:
            raise AssertionError("no complete dual-stack exchanges")
        for peer, tcp, _ in links:
            tcp.shutdown(socket.SHUT_WR)
            if tcp.recv(1):
                raise AssertionError(("trailing data", peer))
        report()


def exercise(servers, run_concurrent, offload, seconds, pid):
    for family, _, peer in PAIRS:
        server = servers[family]
        conn, address = server.accept()
        with conn:
            if address[:2] != (peer, 4000):
                raise AssertionError(address)
            stream(conn, 65539)
        with socket.create_connection((peer, 4200), timeout=5) as conn:
            stream(conn, 524313)
        with socket.socket(family, socket.SOCK_DGRAM) as sock:
            sock.settimeout(3)
            sock.connect((peer, 4200))
            for n in [0, 13, 1400, 60000]:
                data = bytes(i % 251 for i in range(n))
                sock.send(data)
                if sock.recv(65535) != data:
                    raise AssertionError(("UDP", peer, n))
        try:
            with socket.create_connection((peer, 4201), timeout=3):
                raise AssertionError("unbound TCP destination accepted")
        except ConnectionRefusedError:
            pass
        with socket.socket(family, socket.SOCK_DGRAM) as sock:
            sock.settimeout(3)
            sock.connect((peer, 4201))
            sock.send(b"closed")
            try:
                sock.recv(1)
                raise AssertionError("unbound UDP destination accepted")
            except ConnectionRefusedError:
                pass
        if offload:
            udp_segmentation(family, peer)
        print(f"{peer} active and passive TCP, half-close, reset, UDP, ICMP passed", flush=True)
    if run_concurrent:
        concurrent_streams()
    if seconds:
        soak(seconds, pid)


def internet_checksum(data):
    if len(data) % 2:
        data += b"\0"
    value = sum(word for word, in struct.iter_unpack("!H", data))
    while value >> 16:
        value = (value >> 16) + (value & 65535)
    return struct.pack("!H", value ^ 65535)


def packet_too_big(p, mtu):
    # Simulated router on the Rust -> Linux direction. The opposite
    # direction retains a 1500-byte MTU and a real Linux TCP endpoint.
    v6 = p[0] >> 4 == 6
    size = 40 if v6 else 20
    addr = p[24:40] + p[8:24] if v6 else p[16:20] + p[12:16]
    msg = struct.pack("!BBHI", 2 if v6 else 3, 0 if v6 else 4, 0, mtu) + p[:size+8]
    pseudo = addr + struct.pack("!II", len(msg), 58) if v6 else b""
    msg = msg[:2] + internet_checksum(pseudo + msg) + msg[4:]
    if v6:
        return struct.pack("!IHBB", 6 << 28, len(msg), 58, 64) + addr + msg
    header = struct.pack("!BBHHHBBH", 0x45, 0, len(msg)+20, 0, 0, 64, 1, 0) + addr
    return header[:10] + internet_checksum(header) + addr + msg


def mark_congestion(p):
    if p[0] >> 4 == 6:
        return p[:1] + bytes([p[1] | 0x30]) + p[2:]
    header = bytearray(p[:20])
    header[1] |= 3
    header[10:12] = bytes(2)
    header[10:12] = internet_checksum(header)
    return bytes(header) + p[20:]


def main():
    global PAIRS
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("example")
    parser.add_argument("--ipv6-only", action="store_true")
    parser.add_argument("--dhcpv6", choices=("stateful", "stateless"))
    parser.add_argument("--autoconf", action="store_true",
                        help="use DHCPv4 and SLAAC from the companion isolated Linux DHCP fixture")
    parser.add_argument("--tap", action="store_true",
                        help="use a real Ethernet TAP and require Linux ARP and NDP resolution")
    parser.add_argument("--offload", action="store_true",
                        help="exercise UDP_SEGMENT in both directions over the ordinary wire path")
    parser.add_argument("--loss", action="store_true",
                        help="discard two adjacent TCP payloads per family")
    parser.add_argument("--concurrent", action="store_true",
                        help="reuse a bounded socket table across 192 dual-stack TCP streams")
    parser.add_argument("--soak-seconds", type=int, default=0,
                        help="sustain duplex echoes and short connections on the same IP stack")
    parser.add_argument("--ecn", action="store_true",
                        help="mark the first active ECT packet per family and check ECE/CWR")
    size = parser.add_mutually_exclusive_group()
    size.add_argument("--blackhole", action="store_true",
                      help="silently discard active TCP packets above 1320 bytes")
    size.add_argument("--pmtu", action="store_true",
                        help="constrain each active TCP open to 1280 bytes after the handshake")
    args = parser.parse_args()
    if args.soak_seconds < 0:
        parser.error("--soak-seconds must be nonnegative")
    if args.autoconf and not args.tap:
        parser.error("--autoconf requires --tap")
    if args.dhcpv6 and not args.autoconf:
        parser.error("--dhcpv6 requires --autoconf")
    if args.dhcpv6 == "stateful":
        PAIRS[1] = (socket.AF_INET6, "2001:db8:1::1", "2001:db8:1::a")
    if args.ipv6_only:
        PAIRS = PAIRS[1:]
    families = {6} if args.ipv6_only else {4, 6}
    with contextlib.ExitStack() as resources:
        tun = resources.enter_context(open("/dev/net/tun", "r+b", buffering=0))
        setup(tun, args.tap, args.autoconf, args.ipv6_only)
        parent, child = socket.socketpair(socket.AF_UNIX, socket.SOCK_DGRAM)
        resources.enter_context(parent)
        resources.enter_context(child)
        servers = {}
        for family, local, _ in PAIRS:
            server = resources.enter_context(socket.socket(family, socket.SOCK_STREAM))
            server.settimeout(25 if args.autoconf else 8)
            server.bind((local, 4100))
            server.listen(1)
            servers[family] = server
        seen = {4: 0, 6: 0}
        dropped = 0
        reports = {4: 0, 6: 0}
        resized = set()
        marked, echoed, reduced = set(), set(), set()
        args_env = os.environ.copy()
        args_env.pop("TRAMES_TAP", None)
        args_env.pop("TRAMES_AUTOCONF", None)
        args_env.pop("TRAMES_DHCPV6", None)
        args_env.pop("TRAMES_IPV6_ONLY", None)
        if args.dhcpv6:
            args_env["TRAMES_DHCPV6"] = args.dhcpv6
        if args.ipv6_only:
            args_env["TRAMES_IPV6_ONLY"] = "1"
        if args.autoconf:
            args_env["TRAMES_AUTOCONF"] = "1"
        resolution = set()
        if args.tap:
            args_env["TRAMES_TAP"] = "1"
        with subprocess.Popen([args.example], stdin=child, env=args_env) as stack:
            child.close()
            try:
                with concurrent.futures.ThreadPoolExecutor(1) as workers:
                    run = workers.submit(exercise, servers, args.concurrent, args.offload,
                                         args.soak_seconds, stack.pid)
                    end = time.monotonic() + 40 + args.soak_seconds
                    queue = deque()
                    parent.setblocking(False)
                    while not run.done():
                        if stack.poll() is not None or time.monotonic() > end:
                            raise RuntimeError(f"link stopped, status {stack.returncode}")
                        # Keep draining the child's output during a burst.
                        # Let the TUN queue apply backpressure on ingress.
                        readers = [parent, tun] if len(queue) < 64 else [parent]
                        ready, writable, _ = select.select(
                            readers, [parent] if queue else [], [], 0.05)
                        if writable:
                            parent.send(queue.popleft())
                        if parent in ready:
                            p = parent.recv(65536)
                            link = b""
                            if args.tap:
                                if p[12:14] == b"\x08\x06":
                                    if tun.write(p) != len(p):
                                        raise RuntimeError("partial ARP frame")
                                    continue
                                link, p = p[:14], p[14:]
                                if link[12:] == b"\x08\x00":
                                    p = p[:int.from_bytes(p[2:4], "big")]
                            version = p[0] >> 4
                            if version not in families:
                                raise AssertionError(("unexpected family", version))
                            offset = 20 if version == 4 else 40
                            proto = p[9] if version == 4 else p[6]
                            if (args.pmtu and proto == 6
                                    and p[offset:offset+2] == struct.pack("!H", 4000)):
                                if len(p) > 1280:
                                    if version in resized:
                                        raise AssertionError(("oversized after feedback", version))
                                    if reports[version] == 0:
                                        header = link[6:12] + link[:6] + link[12:]
                                        queue.append(header + packet_too_big(p, 1280))
                                    reports[version] += 1
                                    continue
                                if len(p) == 1280 and reports[version]:
                                    resized.add(version)
                            if proto == 6 and p[offset:offset+2] == struct.pack("!H", 4000):
                                if args.blackhole:
                                    if len(p) > 1320:
                                        reports[version] += 1
                                        continue
                                    if len(p) >= 1200 and reports[version]:
                                        resized.add(version)
                                if args.ecn:
                                    field = p[1] if version == 4 else p[1] >> 4
                                    if field & 3 == 2 and version not in marked:
                                        p = mark_congestion(p)
                                        marked.add(version)
                                    if p[offset+13] & 0x80 and not p[offset+13] & 2:
                                        if version in echoed:
                                            reduced.add(version)
                            if (args.loss and proto == 6 and len(p) > 1000
                                    and p[offset:offset + 2] == struct.pack("!H", 4200)):
                                seen[version] += 1
                                if seen[version] in (4, 5):
                                    dropped += 1
                                    continue
                            if link:
                                p = (link + p).ljust(60, b"\x00")
                            if tun.write(p) != len(p):
                                raise RuntimeError("partial IP packet")
                        if tun in ready:
                            incoming = tun.read(65536)
                            queue.append(incoming)
                            if args.tap:
                                if incoming[12:14] == b"\x08\x06":
                                    if incoming[20:22] == b"\x00\x02":
                                        resolution.add("ARP")
                                    continue
                                incoming = incoming[14:]
                                if args.autoconf:
                                    if incoming[0] >> 4 == 6 and incoming[6] == 17 and incoming[40:44] == struct.pack("!HH", 547, 546):
                                        resolution.add("DHCPv6")
                                    if incoming[0] >> 4 == 6 and incoming[6] == 58 and incoming[40] == 134:
                                        resolution.add("RA")
                                    if incoming[0] >> 4 == 4 and incoming[9] == 17 and incoming[20:24] == struct.pack("!HH", 67, 68):
                                        resolution.add("DHCP")
                                if incoming[0] >> 4 == 6 and incoming[6] == 58 and incoming[40] == 136:
                                    resolution.add("NDP")
                            if args.ecn:
                                v = incoming[0] >> 4
                                proto = incoming[9] if v == 4 else incoming[6]
                                off = 20 if v == 4 else 40
                                if (proto == 6 and v in marked and incoming[off+13] & 64
                                        and incoming[off+2:off+4] == struct.pack("!H", 4000)):
                                    echoed.add(v)
                    run.result()
                parent.settimeout(2)
                parent.send(b"")
                if stack.wait(2) != 0 or dropped != (2 * len(families) if args.loss else 0):
                    raise AssertionError((stack.returncode, dropped))
                if args.ecn:
                    if reduced != families:
                        raise AssertionError(("ECN", marked, echoed, reduced))
                    print(f"ECN negotiated, CE marked, Linux ECE and stack CWR observed for {families}")
                if args.blackhole:
                    if resized != families:
                        raise AssertionError((reports, resized))
                    print(f"Silent MTU 1500 -> 1320 recovered for {families}, discarded {reports}")
                if args.pmtu:
                    if resized != families:
                        raise AssertionError((reports, resized))
                    print(f"PMTU 1500 -> 1280 recovered for {families}, discarded {reports}")
                expected = {"ARP", "NDP", "RA", "DHCP"} if args.autoconf else {"ARP", "NDP"}
                if args.ipv6_only:
                    expected -= {"ARP", "DHCP"}
                if args.dhcpv6:
                    expected.add("DHCPv6")
                if args.tap and resolution != expected:
                    raise AssertionError(("missing Linux replies", resolution))
                kind = f"TAP with {sorted(resolution)}" if args.tap else "TUN"
                print(f"{kind} interop complete, dropped {dropped} TCP segments")
            finally:
                if stack.poll() is None:
                    stack.kill()


if __name__ == "__main__":
    main()
