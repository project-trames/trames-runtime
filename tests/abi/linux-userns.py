#!/usr/bin/env python3
# SPDX-License-Identifier: GPL-3.0-or-later
"""Probe user namespace map writes on Linux as root in a test VM.

Only write to namespaces created by this probe. Each child remains alive
until its parent finishes reading the new proc files.
"""
import ctypes
import os
import sys
from pathlib import Path

UID, GID, GROUPS = "uid_map", "gid_map", "setgroups"


def write(base, name, data):
    try:
        with (base / name).open("wb", buffering=0) as file:
            return file.write(data)
    except OSError as exc:
        return -exc.errno


def probe(label, operations, inside=False):
    ready, notify = os.pipe()
    wait, resume = os.pipe()
    pid = os.fork()
    if pid == 0:
        os.close(ready)
        os.close(resume)
        libc = ctypes.CDLL(None, use_errno=True)
        if libc.unshare(0x10000000):
            print("unshare:", os.strerror(ctypes.get_errno()), file=sys.stderr, flush=True)
            os._exit(1)
        if inside:
            results = [write(Path("/proc/self"), name, data) for name, data in operations]
            print(label, results, flush=True)
        os.write(notify, b"1")
        os.read(wait, 1)
        os._exit(0)
    os.close(notify)
    os.close(wait)
    try:
        if not os.read(ready, 1):
            raise SystemExit("cannot create a user namespace")
        if not inside:
            base = Path("/proc") / str(pid)
            results = [write(base, name, data) for name, data in operations]
            text = (base / operations[-1][0]).read_bytes().split()
            print(label, results, b" ".join(text[:18]), flush=True)
    finally:
        os.close(ready)
        os.close(resume)
        if os.waitpid(pid, 0)[1]:
            raise SystemExit("namespace child failed")


def main():
    if sys.platform != "linux" or any(os.getresuid() + os.getresgid()):
        raise SystemExit("run as root:root in a Linux test VM")
    for data in [
        b"0 0 1", b" +0 0 1", b"0 +0 1", b"0 0 +1", b"  0 00 01 \n",
        b"0 0 1\n\n", b"0 0 1\n ", b"0 0 1\r\n", b"0 0 1\x00ignore",
        b"0 0 1\n\x00ignore", b"0 0 1 x", b"0 0 1\n1 0 1", b"0 0 4294967295",
        b"0 0 4294967296", b"4294967296 0 1", b"1 4294967295 1",
        b"0 4294967297 1", b"0 0 4294967297", b"18446744073709551617 0 1",
        b"0 0 1\n1 1 1", b"1 8 1\n0 2 1",
    ]:
        probe(repr(data), [(UID, data)])
    for count in (5, 6, 340, 341):
        data = b"".join(f"{i} {i} 1\n".encode() for i in reversed(range(count)))
        probe(f"ranges-{count}", [(UID, data)])
    for data in (b"allow", b"deny", b"deny\n", b"deny\0", b" deny", b"deny   ", b"deny    "):
        probe(repr(data), [(GROUPS, data)])
    deny, allow = (GROUPS, b"deny"), (GROUPS, b"allow")
    gid = (GID, b"0 0 1")
    probe("deny-first", [deny, deny, allow, gid, deny, allow])
    probe("gid-first", [gid, deny, allow])
    probe("second-map", [gid, (GID, b"invalid"), gid])
    probe("self", [(UID, b"0 0 1"), gid, deny, gid, allow], True)


if __name__ == "__main__":
    main()
