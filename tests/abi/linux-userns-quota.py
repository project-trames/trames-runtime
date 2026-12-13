#!/usr/bin/env python3
# SPDX-License-Identifier: GPL-3.0-or-later
"""Check ancestor accounting and retained namespace handles in a Linux VM.

The probe first creates a private user namespace. Only that namespace's
max_user_namespaces is changed. The outer sysctl is never opened for write.
"""
import ctypes
import errno
import os
from pathlib import Path
import socket
import sys
import time

PROC = Path("/proc/self")
MAX = Path("/proc/sys/user/max_user_namespaces")
LIB = ctypes.CDLL(None, use_errno=True)


def enter():
    if LIB.unshare(0x10000000):
        raise OSError(ctypes.get_errno(), "unshare user")
    (PROC / "uid_map").write_text("0 0 1")
    (PROC / "setgroups").write_text("deny")
    (PROC / "gid_map").write_text("0 0 1")


def reserve(depth):
    parent, child = socket.socketpair()
    pid = os.fork()
    if not pid:
        parent.close()
        try:
            for _ in range(depth):
                enter()
        except OSError as exc:
            if exc.errno != errno.ENOSPC:
                raise
            child.send(b"full")
        else:
            fd = os.open(PROC / "ns/user", os.O_RDONLY)
            socket.send_fds(child, [b"ok"], [fd])
        os._exit(0)
    child.close()
    message, fds, _, _ = socket.recv_fds(parent, 8, 1)
    parent.close()
    if os.waitpid(pid, 0)[1]:
        raise RuntimeError("worker failed")
    if message == b"full":
        return None
    return fds[0]


def acquire(depth):
    # Linux may queue namespace destruction after the last close.
    for _ in range(200):
        fd = reserve(depth)
        if fd is not None:
            return fd
        time.sleep(0.01)
    raise RuntimeError("quota not returned")


def expect_full(depth):
    if reserve(depth) is not None:
        raise RuntimeError("unexpected admission")


def main():
    if sys.platform != "linux" or any(os.getresuid() + os.getresgid()):
        raise SystemExit("run as root:root in a disposable Linux test VM")
    original = os.readlink(PROC / "ns/user")
    enter()
    if original == os.readlink(PROC / "ns/user") or MAX.read_text().strip() != "2147483647":
        raise SystemExit("private namespace not ready")
    MAX.write_text("2")
    first = acquire(1)
    second = acquire(1)
    expect_full(1)
    print("two retained siblings exhaust quota", flush=True)
    MAX.write_text("1")
    os.close(second)
    expect_full(1)
    os.close(first)
    first = acquire(1)
    print("lowered limit keeps the live charge until final close", flush=True)
    MAX.write_text("2")
    expect_full(2)
    os.close(first)
    nested = acquire(2)
    expect_full(1)
    os.close(nested)
    print("two nested namespaces exhaust the same ancestor", flush=True)
    os.close(acquire(2))
    print("closing the nested handle releases both charges", flush=True)


if __name__ == "__main__":
    main()
