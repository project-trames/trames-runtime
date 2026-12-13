#!/usr/bin/env python3
# SPDX-License-Identifier: GPL-3.0-or-later
"""Native openat/openat2 reference on 64-bit Linux ARM and x86."""
import ctypes
import errno
import fcntl
import os
import platform
import tempfile

SYSCALL = ctypes.CDLL(None, use_errno=True).syscall
OPENAT = {"aarch64": 56, "x86_64": 257}[platform.machine()]
OPENAT2 = 437
CACHED = 32
IN_ROOT = 16
BENEATH = 8


def probe(dirfd):
    def check(operation, path, flags, expected, resolve=0):
        if operation == OPENAT2:
            how = (ctypes.c_uint64 * 3)(flags, 0, resolve)
            fd = SYSCALL(OPENAT2, dirfd, path, how, ctypes.sizeof(how))
        else:
            fd = SYSCALL(OPENAT, dirfd, path, ctypes.c_uint(flags), 0)
        if fd < 0:
            actual = -ctypes.get_errno()
        else:
            try:
                # The forced large-file bit differs by architecture.
                actual = fcntl.fcntl(fd, fcntl.F_GETFL) & (os.O_ASYNC | os.O_SYNC | os.O_PATH)
                if resolve == IN_ROOT and os.read(fd, 1) != b"a":
                    raise AssertionError("wrong lookup root")
            finally:
                os.close(fd)
        print(operation, path, hex(flags), resolve, actual)
        if actual != expected:
            raise AssertionError((expected, actual))

    for op in (OPENAT, OPENAT2):
        check(op, None, os.O_DIRECTORY | os.O_CREAT, -errno.EINVAL)
        check(op, None, os.O_TMPFILE, -errno.EINVAL)
        check(op, b"leaf", os.O_ASYNC, os.O_ASYNC)
        check(op, b"leaf", os.O_SYNC & ~os.O_DSYNC, os.O_SYNC)
    check(OPENAT, b"leaf", 0x80000000, 0)
    check(OPENAT, b"leaf", os.O_PATH | os.O_RDWR, os.O_PATH)
    check(OPENAT2, b"leaf", os.O_PATH | os.O_RDWR, -errno.EINVAL)
    check(OPENAT2, None, 0x80000000, -errno.EINVAL)
    check(OPENAT2, None, 0, -errno.EINVAL, BENEATH | IN_ROOT)
    check(OPENAT2, None, 0, -errno.EFAULT, CACHED)
    check(OPENAT2, b"leaf", 0x80000000, -errno.EINVAL, CACHED)
    for flags in (os.O_TRUNC, os.O_CREAT):
        check(OPENAT2, None, flags, -errno.EAGAIN, CACHED)
    check(OPENAT2, b"/leaf", 0, -errno.EXDEV, BENEATH)
    check(OPENAT2, b"/leaf", 0, 0, IN_ROOT)


if __name__ == "__main__":
    print(platform.system(), platform.release(), platform.machine())
    with tempfile.TemporaryDirectory() as directory:
        with open(os.path.join(directory, "leaf"), "wb") as leaf:
            leaf.write(b"a")
        root = os.open(directory, os.O_DIRECTORY)
        try:
            probe(root)
        finally:
            os.close(root)
