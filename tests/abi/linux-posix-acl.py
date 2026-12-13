#!/usr/bin/env python3
# SPDX-License-Identifier: GPL-3.0-or-later
"""Native POSIX ACL reference on Linux volumes with ACL and O_TMPFILE support."""
import errno
import os
import platform
import stat
import struct
import tempfile

ACCESS = "system.posix_acl_access"
DEFAULT = "system.posix_acl_default"
NONE = (1 << 32) - 1


def acl(*entries):
    return struct.pack("<I", 2) + b"".join(struct.pack("<HHI", *e) for e in entries)


def check(actual, expected):
    if actual != expected:
        raise AssertionError((actual, expected))


def probe(directory):
    def set_acl(path, name, data, flags, expected=0):
        try:
            os.setxattr(path, name, data, flags)
            result = 0
        except OSError as exc:
            result = exc.errno
        print(os.path.basename(path), name, len(data), flags, result)
        check(result, expected)

    # Distinct named users in descending order. chmod updates the mask
    # without changing the order, numeric IDs or raw named permissions.
    def extended(owner, mask, other):
        return acl((1, owner, NONE), (2, 7, 151), (2, 5, 150),
                   (4, 7, NONE), (16, mask, NONE), (32, other, NONE))

    parent = os.path.join(directory, "dir")
    os.mkdir(parent)
    default = extended(7, 5, 2)
    for flags in (2, 1, 3):
        set_acl(parent, DEFAULT, default, flags)
        check(os.getxattr(parent, DEFAULT), default)
    path = os.path.join(parent, "leaf")
    for target, create in ((path, os.O_CREAT), (parent, os.O_TMPFILE)):
        old = os.umask(0o077)
        try:
            fd = os.open(target, create | os.O_RDWR, 0o666)
        finally:
            os.umask(old)
        try:
            check(stat.S_IMODE(os.fstat(fd).st_mode), 0o642)
            check(os.getxattr(fd, ACCESS), extended(6, 4, 2))
            os.fchmod(fd, 0o601)
            check(os.getxattr(fd, ACCESS), extended(6, 0, 1))
            check(os.getxattr(parent, DEFAULT), default)
            print("named" if create == os.O_CREAT else "O_TMPFILE", "inheritance verified")
        finally:
            os.close(fd)
    os.removexattr(path, ACCESS)
    for flags in (2, 1, 3):
        set_acl(path, ACCESS, default, flags)
        check(os.getxattr(path, ACCESS), default)
    set_acl(path, ACCESS, b"\x02", 1, errno.EINVAL)
    set_acl(path, ACCESS, default, 4, errno.EINVAL)
    check(os.getxattr(path, ACCESS), default)
    set_acl(path, DEFAULT, default, 2, errno.EACCES)
    for name in (ACCESS, DEFAULT):
        for data in (b"", b"", acl()):
            set_acl(path, name, data, 2)
        check(name in os.listxattr(path), False)
    check(stat.S_IMODE(os.stat(path).st_mode), 0o752)
    print("mode, mask, named IDs, flags and removal verified")


if __name__ == "__main__":
    print(platform.system(), platform.release(), platform.machine())
    with tempfile.TemporaryDirectory() as root:
        probe(root)
