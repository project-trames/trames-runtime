#!/usr/bin/env python3
# SPDX-License-Identifier: GPL-3.0-or-later
"""Native Linux reference for the VFS range and RLIMIT_FSIZE regressions."""
import errno
import os
import platform
import resource
import signal
import tempfile

BLOCK = 1024 * 1024


def probe(source, target):
    received = []
    signal.signal(signal.SIGXFSZ, lambda signum, frame: received.append(signum))
    os.ftruncate(source, BLOCK + 4096)
    _, hard = resource.getrlimit(resource.RLIMIT_FSIZE)
    resource.setrlimit(resource.RLIMIT_FSIZE, (BLOCK, hard))

    def check(name, operation, result, signals=0):
        received.clear()
        try:
            actual = operation()
        except OSError as exc:
            actual = -exc.errno
        observed = (actual, len(received))
        print(f"{name}: result={actual} SIGXFSZ={len(received)}")
        if actual != result or (signals is not None and signals != len(received)):
            raise AssertionError((name, observed, (result, signals)))

    check("read past signed range", lambda: len(os.pread(source, 8, 2**63 - 3)), -errno.EINVAL)
    check("copy across limit", lambda: os.copy_file_range(source, target, BLOCK + 4096), BLOCK)
    for fd in (source, target):
        if os.lseek(fd, 0, os.SEEK_CUR) != BLOCK:
            raise AssertionError("copy advanced past its accepted prefix")
    check("next copy", lambda: os.copy_file_range(source, target, 1), -errno.EFBIG, 1)
    for count in (0, 2):
        check(f"EOF at limit ({count})",
              lambda: os.copy_file_range(source, target, count, BLOCK + 4096, BLOCK),
              -errno.EFBIG, 1)
    check("same file after clipping",
          lambda: os.copy_file_range(source, source, 6, BLOCK - 6, BLOCK - 2), 2)
    check("same file still overlaps",
          lambda: os.copy_file_range(source, source, 6, BLOCK - 5, BLOCK - 3), -errno.EINVAL)
    # The number of internal splice operations depends on the kernel and filesystem.
    os.lseek(source, 0, os.SEEK_SET)
    os.lseek(target, 0, os.SEEK_SET)
    os.ftruncate(target, 0)
    check("sendfile across limit", lambda: os.sendfile(target, source, None, BLOCK + 4096),
          BLOCK, signals=None)


if __name__ == "__main__":
    print(platform.system(), platform.release(), platform.machine())
    with tempfile.TemporaryFile() as src, tempfile.TemporaryFile() as dst:
        probe(src.fileno(), dst.fileno())
