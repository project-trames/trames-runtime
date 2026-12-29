#!/usr/bin/env python3
# SPDX-License-Identifier: GPL-3.0-or-later
"""Check the two-source segment oracle in fresh Linux network namespaces."""
import os
from pathlib import Path
import select
import subprocess
import sys


CHILD = """
echo isolated
read -r go
test "$go" = start
ip link set lo up
ip link set eth0 addrgenmode none
ip link set eth0 up
ip addr add "10.0.0.$1/24" dev eth0
ip -6 addr add "fd00::$1/64" dev eth0 nodad
if test -n "${SUDO_UID:-}"; then
    exec setpriv --reuid="$SUDO_UID" --regid="$SUDO_GID" --init-groups "$2" "$3"
fi
exec "$2" "$3"
"""


def expect(child, line):
    if not select.select([child.stdout], [], [], 10)[0] or child.stdout.readline() != line:
        raise RuntimeError(f"expected {line.strip()} from {child.pid}")


def main(probe):
    def ip(*cmd):
        return subprocess.check_output(["ip", *cmd], timeout=5)

    if (os.readlink("/proc/self/ns/net") == os.readlink("/proc/1/ns/net")
            or len(ip("-o", "link", "show").splitlines()) != 1):
        raise SystemExit("run with sudo unshare -n in a fresh network namespace")
    ip("link", "add", "lab", "type", "bridge", "mcast_snooping", "0")
    ip("link", "set", "lab", "up")
    nodes = []
    try:
        for n, role in enumerate(("listen", "3", "4"), 2):
            child = subprocess.Popen(["unshare", "-n", "sh", "-ec", CHILD,
                                      "peer", str(n), probe, role],
                                     stdin=subprocess.PIPE, stdout=subprocess.PIPE, text=True)
            nodes.append(child)
            expect(child, "isolated\n")
            dev = f"v{n}"
            ip("link", "add", dev, "type", "veth", "peer", "name", "eth0", "netns", str(child.pid))
            ip("link", "set", dev, "master", "lab", "up")
            child.stdin.write("start\n")
            child.stdin.close()
            if n == 2:
                expect(child, "listeners ready\n")
        for node in reversed(nodes):
            if node.wait(timeout=20):
                raise RuntimeError(f"node {node.pid} failed")
        lines = nodes[0].stdout.read().splitlines()
        if len(lines) != 3 or lines[-1] != "segment multicast ok":
            raise RuntimeError(lines)
        print("Linux veth bridge matched 8 one-hop deliveries", *lines[:2], sep="\n")
    finally:
        for node in nodes:
            if node.poll() is None:
                node.kill()
            node.wait(timeout=5)


if __name__ == "__main__":
    main(Path(sys.argv[1]).resolve(strict=True))
