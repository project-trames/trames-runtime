# SPDX-License-Identifier: GPL-3.0-or-later
"""Deterministic packetdrill scenarios with explicit syscall and wire assertions.

Each direction has its own sequence space. A final injected RST is used only
after the tested exchange, to keep teardown packets out of unrelated cases.
"""

AGAIN = "-1 EAGAIN (Resource temporarily unavailable)"
UDP = """0 socket(..., SOCK_DGRAM, IPPROTO_UDP) = 3
+0 bind(3, ..., ...) = 0
+.010 connect(3, ..., ...) = 0"""
CLOSE = "+.010 close(3) = 0"


def datagram(size):
    return f"""+.010 sendto(3, ..., {size}, 0, ..., ...) = {size}
+0 > udp ({size})
+.010 < udp ({size})"""


def receive(count, expected, flags=""):
    flags = "MSG_DONTWAIT" + ("|" + flags if flags else "")
    return f"+.010 recvfrom(3, ..., {count}, {flags}, ..., ...) = {expected}"


def udp_cases(ip_version):
    # Exercise subword, odd checksum, DNS, IPv6 minimum MTU and Ethernet edges.
    maximum = 1472 if ip_version == "ipv4" else 1452
    for size in (1, 2, 7, 511, 512, 513, 1232, maximum - 1, maximum):
        yield f"udp-echo-{size}", [
            UDP, datagram(size), receive(size, size), receive(1, AGAIN), CLOSE,
        ]
    for size, room in ((1, 0), (9, 4), (513, 512), (1232, 1)):
        for kind, flags, result in (("short", "", room), ("trunc", "MSG_TRUNC", size)):
            yield f"udp-{kind}-{size}-into-{room}", [
                UDP, datagram(size), receive(room, size, "MSG_PEEK|MSG_TRUNC"),
                receive(room, result, flags), receive(size, AGAIN), CLOSE,
            ]
    for first, second in ((0, 9), (7, 0), (513, 3), (1, 1232)):
        yield f"udp-order-{first}-{second}", [
            UDP, datagram(first), f"+.005 < udp ({second})",
            receive(first + second, first, "MSG_PEEK"),
            receive(first + second, first), receive(first + second, second),
            receive(1, AGAIN), CLOSE,
        ]
    for size in (1, 65, 1232):
        yield f"udp-connected-{size}", [
            UDP, datagram(3), receive(3, 3),
            f"+.010 write(3, ..., {size}) = {size}", f"+0 > udp ({size})",
            f"+.010 < udp ({size})", f"+.010 read(3, ..., {size + 1}) = {size}",
            receive(1, AGAIN), CLOSE,
        ]
    for left, right in ((0, 0), (0, 7), (9, 0), (513, 31)):
        total = left + right
        for mode in ("more", "cork"):
            # packetdrill's Linux symbol table lacks UDP_CORK (SOL_UDP, 1).
            cork = mode == "cork"
            yield f"udp-{mode}-{left}-{right}", [
                UDP,
                *(["+.010 setsockopt(3, SOL_UDP, 1, [1], 4) = 0"] if cork else []),
                f"+.010 send(3, ..., {left}, {'0' if cork else 'MSG_MORE'}) = {left}",
                f"+.010 send(3, ..., {right}, 0) = {right}",
                *(["+.010 setsockopt(3, SOL_UDP, 1, [0], 4) = 0"] if cork else []),
                f"+0 > udp ({total})", f"+.010 < udp ({total})",
                receive(total + 1, total), receive(1, AGAIN), CLOSE,
            ]
    for method in ("recv", "so-error"):
        error = ("+.010 getsockopt(3, SOL_SOCKET, SO_ERROR, [111], [4]) = 0"
                 if method == "so-error" else
                 "+.010 recv(3, ..., 1, MSG_DONTWAIT) = -1 ECONNREFUSED (Connection refused)")
        yield f"udp-unreachable-{method}", [
            UDP, "+.010 write(3, ..., 9) = 9", "+0 > udp (9)",
            "+.010 < icmp unreachable port_unreachable [udp (9)]", error,
            receive(1, AGAIN), datagram(7), receive(7, 7), CLOSE,
        ]


def opening(active, mss=None):
    options = f" <mss {mss}>" if mss else ""
    start = "0 socket(..., SOCK_STREAM, IPPROTO_TCP) = 3"
    if active:
        return 3, f"""{start}
+.010...0.030 connect(3, ..., ...) = 0
+0 > S 0:0(0) <...>
+.020 < S. 0:0(0) ack 1 win 32792{options}
+0 > . 1:1(0) ack 1"""
    return 4, f"""{start}
+0 bind(3, ..., ...) = 0
+0 listen(3, 1) = 0
+.010 < S 0:0(0) win 32792{options}
+0 > S. 0:0(0) ack 1 <...>
+.010 < . 1:1(0) ack 1 win 32792
+.010 accept(3, ..., ...) = 4"""


def incoming(start, end, ack=1, flags="P."):
    return f"+.010 < {flags} {start}:{end}({end-start}) ack {ack} win 32792"


def outgoing(start, end, ack=1, flags="P."):
    return f"+0 > {flags} {start}:{end}({end-start}) ack {ack}"


def reset(fd, remote, local):
    return [f"+.010 < R. {remote}:{remote}(0) ack {local} win 0", *closed(fd)]


def closed(fd):
    return (["+.010 close(4) = 0"] if fd == 4 else []) + [CLOSE]


def stream_cases(active, version):
    fd, start = opening(active)
    for size in (1, 7, 511, 512, 513, 1231):
        end = size + 1
        yield f"in-{size}", [
            start, incoming(1, end), outgoing(1, 1, end, "."),
            f"+.010 recv({fd}, ..., {size + 1}, MSG_PEEK|MSG_DONTWAIT) = {size}",
            f"+.010 read({fd}, ..., {size + 1}) = {size}",
            f"+.010 recv({fd}, ..., 1, MSG_DONTWAIT) = {AGAIN}", *reset(fd, end, 1),
        ]
    for first, end in ((1, 3), (16, 34), (511, 514), (1000, 1233)):
        yield f"split-{first}-of-{end-1}", [
            start, incoming(1, end), outgoing(1, 1, end, "."),
            f"+.010 read({fd}, ..., {first}) = {first}",
            f"+.010 recv({fd}, ..., {end - first - 1}, MSG_WAITALL) = {end-first-1}",
            *reset(fd, end, 1),
        ]
    for hole, length in ((1, 1), (8, 31), (63, 64), (256, 512)):
        mid, end = hole + 1, hole + length + 1
        yield f"reorder-{hole}-{length}", [
            start, incoming(mid, end), outgoing(1, 1, 1, "."),
            f"+.010 recv({fd}, ..., {length}, MSG_DONTWAIT) = {AGAIN}",
            incoming(1, mid), outgoing(1, 1, end, "."),
            f"+.010 read({fd}, ..., {end}) = {end-1}", *reset(fd, end, 1),
        ]
    for size in (1, 13, 513):
        end = size + 1
        yield f"duplicate-{size}", [
            start, incoming(1, end), outgoing(1, 1, end, "."),
            incoming(1, end), outgoing(1, 1, end, "."),
            f"+.010 read({fd}, ..., {size*2}) = {size}",
            f"+.010 recv({fd}, ..., 1, MSG_DONTWAIT) = {AGAIN}", *reset(fd, end, 1),
        ]
    for size in (1, 17, 512):
        end = size + 1
        yield f"peer-fin-{size}", [
            start, incoming(1, end, flags="FP."), outgoing(1, 1, end + 1, "."),
            f"+.010 read({fd}, ..., {end}) = {size}", f"+.010 read({fd}, ..., 1) = 0",
            f"+.010 write({fd}, ..., {size}) = {size}", outgoing(1, end, end + 1),
            incoming(end + 1, end + 1, end, "."), f"+.010 shutdown({fd}, SHUT_WR) = 0",
            outgoing(end, end, end + 1, "F."), incoming(end + 1, end + 1, end + 1, "."),
            *closed(fd),
        ]
        yield f"local-fin-{size}", [
            start, f"+.010 shutdown({fd}, SHUT_WR) = 0", outgoing(1, 1, flags="F."),
            incoming(1, end, 2, "FP."), outgoing(2, 2, end + 1, "."),
            f"+.010 read({fd}, ..., {end}) = {size}", f"+.010 read({fd}, ..., 1) = 0",
            *closed(fd),
        ]
    for size in (1, 13, 257):
        end = size + 1
        yield f"window-reopen-{size}", [
            start, "+.010 < . 1:1(0) ack 1 win 0",
            f"+.010 write({fd}, ..., {size}) = {size}",
            "+.040 < . 1:1(0) ack 1 win 32792", outgoing(1, end),
            incoming(1, 1, end, "."), *reset(fd, 1, end),
        ]
        yield f"nagle-{size}", [
            start, f"+.010 write({fd}, ..., 1) = 1", outgoing(1, 2),
            f"+.010 write({fd}, ..., {size}) = {size}", incoming(1, 1, 2, "."),
            outgoing(2, end + 1), incoming(1, 1, end + 1, "."), *reset(fd, 1, end + 1),
        ]
        yield f"coalesce-{size}", [
            start, f"+.010 send({fd}, ..., {size}, MSG_MORE) = {size}",
            f"+.010 send({fd}, ..., 1, 0) = 1", outgoing(1, end + 1),
            incoming(1, 1, end + 1, "."), *reset(fd, 1, end + 1),
        ]
    for method in ("uncork", "nodelay"):
        flush = "TCP_CORK, [0]" if method == "uncork" else "TCP_NODELAY, [1]"
        yield f"cork-{method}", [
            start, f"+.010 setsockopt({fd}, SOL_TCP, TCP_CORK, [1], 4) = 0",
            f"+.010 write({fd}, ..., 13) = 13", f"+.010 write({fd}, ..., 7) = 7",
            f"+.010 setsockopt({fd}, SOL_TCP, {flush}, 4) = 0", outgoing(1, 21),
            incoming(1, 1, 21, "."), *reset(fd, 1, 21),
        ]
    yield "window-probe", [
        start, "+.010 < . 1:1(0) ack 1 win 0",
        f"+.010 write({fd}, ..., 9) = 9", "+.215 > . 0:0(0) ack 1",
        "+.010 < . 1:1(0) ack 1 win 32792", outgoing(1, 10),
        incoming(1, 1, 10, "."), *reset(fd, 1, 10),
    ]
    _, sacks = opening(active, 1200)
    sacks = sacks.replace("<mss 1200>", "<mss 1200,sackOK,nop,nop>")
    yield "sack-hole", [
        sacks, incoming(9, 18), outgoing(1, 1, 1, ".") + " <nop,nop,sack 9:18>",
        f"+.010 recv({fd}, ..., 1, MSG_DONTWAIT) = {AGAIN}",
        incoming(1, 9), outgoing(1, 1, 18, "."),
        f"+.010 read({fd}, ..., 17) = 17", *reset(fd, 18, 1),
    ]
    _, large = opening(active, 1440)
    icmp = "unreachable frag_needed" if version == "ipv4" else "packet_too_big"
    split = 1 + (1240 if version == "ipv4" else 1220)
    yield "pmtu-resegment", [
        large, f"+.010 write({fd}, ..., 1400) = 1400", outgoing(1, 1401),
        f"+.010 < icmp {icmp} mtu 1280 [1:1401(1400)]",
        outgoing(1, split, flags="."), outgoing(split, 1401),
        incoming(1, 1, 1401, "."), *reset(fd, 1, 1401),
    ]
    # A missing first SYN or SYN-ACK must retransmit at the initial RTO.
    if active:
        retry = start.replace("...0.030", "...1.030").replace(
            "+0 > S 0:0(0) <...>", "+0 > S 0:0(0) <...>\n+1.000 > S 0:0(0) <...>")
    else:
        retry = start.replace("+0 > S. 0:0(0) ack 1 <...>",
                              "+0 > S. 0:0(0) ack 1 <...>\n+1.000 > S. 0:0(0) ack 1 <...>")
    yield "syn-retry", [retry, incoming(1, 5), outgoing(1, 1, 5, "."),
                        f"+.010 read({fd}, ..., 4) = 4", *reset(fd, 5, 1)]
    for mss in (256, 536, 1200, 1440):
        fd, opened = opening(active, mss)
        for size in (mss - 1, mss, mss + 1, mss * 2, mss * 2 + 17):
            # Disable Nagle so a short tail is eligible before the first ACK.
            # Linux may push the second full segment of a longer write,
            # depending on its GSO split. Make this a distinct two-write
            # case with a short tail sent while both full segments await ACK.
            first = min(size, 2 * mss)
            script = [opened, f"+.010 setsockopt({fd}, SOL_TCP, TCP_NODELAY, [1], 4) = 0",
                      f"+.010 write({fd}, ..., {first}) = {first}"]
            for offset in range(0, first, mss):
                right = min(offset + mss, first)
                script.append(outgoing(1 + offset, 1 + right, flags="P." if right == first else "."))
            if first < size:
                script.extend([f"+.010 write({fd}, ..., {size-first}) = {size-first}",
                               outgoing(1 + first, 1 + size)])
            script.extend([incoming(1, 1, 1 + size, "."), *reset(fd, 1, 1 + size)])
            yield f"mss-{mss}-out-{size}", script


def matrix():
    for version in ("ipv4", "ipv6"):
        suites = (("", udp_cases(version)), ("tcp-active-", stream_cases(True, version)),
                  ("tcp-passive-", stream_cases(False, version)))
        for prefix, scenarios in suites:
            for name, parts in scenarios:
                key = prefix + name + "-" + version
                script = "\n".join(parts) + "\n"
                yield dict(name=key, script=key + ".pkt", ip_version=version,
                           min_inject=script.count(" < "), min_observed=script.count(" > "),
                           quote_last=" < icmp " in script, kind="protocol"), script.encode("ascii")
