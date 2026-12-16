#!/usr/bin/env python3
# SPDX-License-Identifier: GPL-3.0-or-later
"""Native reference for advisory record locks on 64-bit Linux."""
import errno
import fcntl
import os
import platform
import struct
import tempfile
import threading
import time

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


def reuse(ofd, restore=False):
    # Preserve another reference to the old file description so we can
    # distinguish an OFD grant from an orphaned process lock after dup2.
    with tempfile.TemporaryFile() as owner, tempfile.TemporaryFile() as replacement:
        old = os.open(f"/proc/self/fd/{owner.fileno()}", os.O_RDWR)
        fd = os.dup(old)
        lock = LOCK.pack(fcntl.F_WRLCK, 0, 0, 1, 0)
        unlock = LOCK.pack(fcntl.F_UNLCK, 0, 0, 1, 0)
        outcome = []
        def wait():
            try:
                fcntl.fcntl(fd, fcntl.F_OFD_SETLKW if ofd else fcntl.F_SETLKW, lock)
                outcome.append(0)
            except OSError as exc:
                outcome.append(exc.errno)
        fcntl.fcntl(owner, fcntl.F_OFD_SETLK, lock)
        worker = threading.Thread(target=wait)
        worker.start()
        try:
            inode = os.fstat(fd).st_ino
            deadline = time.monotonic() + 5
            while True:
                with open("/proc/locks") as locks:
                    if any("->" in row and f":{inode} " in row for row in locks):
                        break
                if outcome or time.monotonic() >= deadline:
                    raise AssertionError(("not blocked", outcome))
                time.sleep(0.001)
            os.dup2(replacement.fileno(), fd)
            if restore:
                os.dup2(old, fd)
        finally:
            fcntl.fcntl(owner, fcntl.F_OFD_SETLK, unlock)
            worker.join()
        try:
            query = LOCK.unpack(fcntl.fcntl(owner, fcntl.F_OFD_GETLK, lock))
            print("OFD" if ofd else "POSIX", "restore" if restore else "replace", outcome, query)
            expected = ([0], fcntl.F_WRLCK, -1) if ofd else ([errno.EBADF], fcntl.F_UNLCK, 0)
            if restore:
                expected = ([0], fcntl.F_WRLCK, os.getpid())
            if (outcome, query[0], query[4]) != expected:
                raise AssertionError((outcome, query, expected))
        finally:
            os.close(fd)
            os.close(old)


def growth():
    with tempfile.TemporaryFile() as file:
        for i in range(4096):
            fcntl.fcntl(file, fcntl.F_SETLK, LOCK.pack(fcntl.F_WRLCK, 0, 4*i, 3, 0))
        fcntl.fcntl(file, fcntl.F_SETLK, LOCK.pack(fcntl.F_UNLCK, 0, 1, 1, 0))
        print("split beyond 4096 locks")


if __name__ == "__main__":
    print(platform.system(), platform.release(), platform.machine())
    with tempfile.NamedTemporaryFile() as fd, open(fd.name, "r+b") as other:
        probe(fd.fileno(), other.fileno())
    growth()
    reuse(False)
    reuse(True)
    reuse(False, restore=True)
