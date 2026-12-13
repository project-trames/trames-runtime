#!/usr/bin/env python3
# SPDX-License-Identifier: GPL-3.0-or-later
"""Native reference for advisory record locks on 64-bit Linux."""
import errno
import fcntl
import os
import platform
import struct
import tempfile

MAX = (1 << 63) - 1
LOCK = struct.Struct("@hh4xqqi4x")


def probe(owner, peer):
    query = LOCK.pack(fcntl.F_WRLCK, os.SEEK_SET, 0, 0, 0)
    unlock = LOCK.pack(fcntl.F_UNLCK, os.SEEK_SET, 0, 0, 0)

    def check(base, start, length, expected):
        request = LOCK.pack(fcntl.F_WRLCK, base, start, length, 0)
        try:
            fcntl.fcntl(owner, fcntl.F_OFD_SETLK, request)
        except OSError as exc:
            actual = exc.errno
        else:
            actual = LOCK.unpack(fcntl.fcntl(peer, fcntl.F_GETLK, query))
            fcntl.fcntl(owner, fcntl.F_OFD_SETLK, unlock)
        print(f"base={base} start={start} length={length} -> {actual}")
        if actual != expected:
            raise AssertionError((actual, expected))

    os.ftruncate(owner, 10)
    check(os.SEEK_SET, -4, 1, errno.EINVAL)
    check(os.SEEK_END, MAX - 9, -1, errno.EOVERFLOW)
    check(os.SEEK_SET, MAX, 2, errno.EOVERFLOW)
    for start in (MAX, MAX - 1):
        check(os.SEEK_SET, start, MAX - start + 1, (fcntl.F_WRLCK, os.SEEK_SET, start, 0, -1))
    check(os.SEEK_SET, 1, -1, (fcntl.F_WRLCK, os.SEEK_SET, 0, 1, -1))


if __name__ == "__main__":
    print(platform.system(), platform.release(), platform.machine())
    with tempfile.NamedTemporaryFile() as fd, open(fd.name, "r+b") as other:
        probe(fd.fileno(), other.fileno())
