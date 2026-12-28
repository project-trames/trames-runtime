#!/usr/bin/env python3
"""Compare tests/ipv6_source.rs vectors with native Linux UDP source selection.

Run with unshare -n in a disposable network namespace. The unconnected
links have no peers and the sockets do not send any datagrams.
"""
import ipaddress
import os
from pathlib import Path
import socket
import subprocess

VECTORS = Path(__file__).resolve().parents[1] / "crates/trames-tcpip-core/tests/ipv6-sources.tsv"


def ip(*args):
    subprocess.run(["ip", *args], check=True)


def main():
    if os.stat("/proc/self/ns/net").st_ino == os.stat("/proc/1/ns/net").st_ino:
        raise RuntimeError("use unshare -n")
    if {name for _, name in socket.if_nameindex()} != {"lo"}:
        raise RuntimeError("expected a fresh network namespace")
    ip("link", "set", "lo", "up")
    for line in VECTORS.read_text(encoding="ascii").splitlines():
        if not line or line.startswith("#"):
            continue
        case, destination, expected, *addresses = line.split()
        ip("link", "add", "source0", "type", "dummy")
        try:
            ip("link", "set", "source0", "addrgenmode", "none")
            ip("link", "set", "source0", "up")
            for address in addresses:
                extra = ["preferred_lft", "0"] if address.startswith("!") else []
                ip("-6", "address", "add", address.lstrip("!") + "/64",
                   "dev", "source0", "nodad", *extra)
            ip("-6", "route", "add", "default", "dev", "source0")
            addr = ipaddress.IPv6Address(destination)
            scope = socket.if_nametoindex("source0") if addr.is_link_local or addr.is_multicast else 0
            with socket.socket(socket.AF_INET6, socket.SOCK_DGRAM) as probe:
                probe.connect((destination, 4242, 0, scope))
                got = probe.getsockname()[0]
            print(case, destination, got, sep="\t", flush=True)
            if got != expected:
                raise AssertionError((case, got, expected))
        finally:
            ip("link", "delete", "source0")


if __name__ == "__main__":
    main()
