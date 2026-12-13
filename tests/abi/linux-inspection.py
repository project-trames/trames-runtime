#!/usr/bin/env python3
# SPDX-License-Identifier: GPL-3.0-or-later
"""Compare access to an isolated child's /dev/null descriptor on Linux.

Run in a Linux test VM as a normal user. The proc link and pidfd refer only
to a child created here. No other process, descriptor or file is inspected.
"""
import ctypes
import os
import platform
import sys

libc = ctypes.CDLL(None, use_errno=True)


def restrict():
    # Handle only TRUNCATE so the descriptor queries themselves don't require
    # a filesystem access grant.
    policy = ctypes.c_uint64(1 << 14)
    rules = libc.syscall(444, ctypes.byref(policy), 8, 0)
    if rules < 0:
        raise OSError(ctypes.get_errno(), "create ruleset")
    try:
        if libc.prctl(38, 1, 0, 0, 0) or libc.syscall(446, rules, 0):
            raise OSError(ctypes.get_errno(), "restrict self")
    finally:
        os.close(rules)


def observe(pid, fd):
    try:
        assert os.readlink(f"/proc/{pid}/fd/{fd}") == "/dev/null"
        link = 0
    except OSError as exc:
        link = exc.errno
    handle = os.pidfd_open(pid)
    try:
        duplicate = libc.syscall(438, handle, fd, 0)
        if duplicate < 0:
            return link, ctypes.get_errno()
        os.close(duplicate)
        return link, 0
    finally:
        os.close(handle)


def scenario(shared, caller, target):
    if shared:
        restrict()
    ready, notify = os.pipe()
    wait, resume = os.pipe()
    fd = os.open("/dev/null", os.O_RDONLY)
    pid = os.fork()
    if pid == 0:
        os.close(resume)
        os.close(ready)
        if target:
            restrict()
        os.write(notify, b"1")
        os.read(wait, 1)
        os._exit(0)
    os.close(wait)
    os.close(notify)
    try:
        if not os.read(ready, 1):
            raise RuntimeError("target not ready")
        if caller:
            restrict()
        print(int(shared), int(caller), int(target), *observe(pid, fd), flush=True)
    finally:
        os.close(resume)
        os.close(ready)
        os.close(fd)
        if os.waitpid(pid, 0)[1]:
            raise RuntimeError("target failed")


if __name__ == "__main__":
    if sys.platform != "linux" or platform.machine() not in ("aarch64", "x86_64"):
        raise SystemExit("requires aarch64 or x86_64 Linux")
    for mask in range(8):
        worker = os.fork()
        if not worker:
            scenario(mask & 4 != 0, mask & 2 != 0, mask & 1 != 0)
            os._exit(0)
        if os.waitpid(worker, 0)[1]:
            raise SystemExit("probe failed")
