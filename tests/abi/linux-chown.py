#!/usr/bin/env python3
# SPDX-License-Identifier: GPL-3.0-or-later
"""Reference ownership and mode transitions on a Linux temporary filesystem."""
import errno
import os
import platform
import stat
import struct
import tempfile
from contextlib import contextmanager


def check(actual, expected):
    if actual != expected:
        raise AssertionError((actual, expected))


def basic(directory):
    for kind, create in (("file", lambda path: open(path, "xb").close()),
                         ("dir", os.mkdir), ("fifo", os.mkfifo)):
        path = os.path.join(directory, kind)
        create(path)
        for mode, stripped in ((0o6755, 0o755), (0o6745, 0o2745)):
            for uid, gid in ((-1, -1), (os.getuid(), -1), (-1, os.getgid())):
                os.chmod(path, mode)
                os.chown(path, uid, gid)
                after = stat.S_IMODE(os.stat(path).st_mode)
                print(kind, oct(mode), uid, gid, oct(after))
                check(after, mode if kind == "dir" else stripped)


@contextmanager
def unprivileged(gid):
    groups = os.getgroups()
    old_gid = os.getegid()
    try:
        os.setgroups([])
        os.setegid(gid)
        os.seteuid(65534)
        yield
    finally:
        os.seteuid(0)
        os.setegid(old_gid)
        os.setgroups(groups)


def check_fd(fd, mode, operation, expected_error=0):
    result = 0
    try:
        operation(fd)
    except OSError as error:
        result = error.errno
    check(result, expected_error)
    check(stat.S_IMODE(os.fstat(fd).st_mode), mode)


def identities(fd):
    # An empty file capability record is sufficient to detect removal.
    name = "security.capability"
    empty = struct.pack("<5I", 0x02000000, 0, 0, 0, 0)
    for owner in (0, 65534):
        for member in (False, True):
            for mode in (0o755, 0o4755, 0o2755, 0o2745, 0o6745, 0o6755):
                for record in (False, True):
                    os.fchown(fd, owner, 0)
                    os.fchmod(fd, mode)
                    if record:
                        os.setxattr(fd, name, empty)
                    after = mode & 0o777
                    if member and not mode & 0o010:
                        after |= mode & 0o2000
                    denied = owner == 0 and after != mode
                    with unprivileged(0 if member else 65534):
                        check_fd(fd, mode if denied else after,
                                 lambda f: os.fchown(f, -1, -1),
                                 errno.EPERM if denied else 0)
                    check(name in os.listxattr(fd), record and denied)
                    if record and denied:
                        check(os.getxattr(fd, name), empty)
                        os.removexattr(fd, name)
    print("48 omitted-ID mode and file capability checks passed")
    for group in (0, 65534):
        for change in (lambda f: os.fchown(f, -1, 65534),
                       lambda f: os.write(f, b"x"),
                       lambda f: os.ftruncate(f, 0)):
            os.fchown(fd, 65534, group)
            os.fchmod(fd, 0o6745)
            with unprivileged(65534):
                check_fd(fd, 0o2745 if group == 65534 else 0o745, change)
    print("6 original-group checks passed")


if __name__ == "__main__":
    print(platform.system(), platform.release(), platform.machine())
    with tempfile.TemporaryDirectory() as tmp:
        basic(tmp)
        if os.geteuid() == 0:
            with tempfile.TemporaryFile(dir=tmp) as file:
                identities(file.fileno())
        else:
            print("Skipped identity changes (require root and file xattr support)")
