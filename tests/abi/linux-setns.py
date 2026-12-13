#!/usr/bin/env python3
# SPDX-License-Identifier: GPL-3.0-or-later
"""Run as root in an isolated Linux test VM. All changes die with the workers."""
import ctypes
import os
import sys
import threading

libc = ctypes.CDLL(None, use_errno=True)
MOUNT, UTS, PID, USER = 0x20000, 0x4000000, 0x20000000, 0x10000000
VM, SIGHAND, THREAD, FS, FILES = 0x100, 0x800, 0x10000, 0x200, 0x400


def namespaces():
    return tuple(os.readlink("/proc/thread-self/ns/" + name) for name in ("mnt", "uts"))


def run(shared, kind, flags):
    os.chdir("/tmp")
    before = namespaces()
    if kind == "unshare":
        fd = None
    else:
        ready, notify = os.pipe()
        wait, resume = os.pipe()
        pid = os.fork()
        if not pid:
            os.close(ready)
            os.close(resume)
            if libc.unshare(MOUNT | UTS):
                raise OSError(ctypes.get_errno(), "unshare target")
            os.write(notify, b"1")
            os.read(wait, 1)
            os._exit(0)
        os.close(notify)
        os.close(wait)
        if not os.read(ready, 1):
            raise RuntimeError("target failed")
        fd = os.pidfd_open(pid) if kind == "pidfd" else os.open(
            f"/proc/{pid}/ns/mnt", os.O_RDONLY
        )
    finish = threading.Event()
    peer = []

    def observe():
        finish.wait()
        peer.append(os.getcwd())

    if shared:
        thread = threading.Thread(target=observe)
        thread.start()
    try:
        rc = libc.unshare(flags) if fd is None else libc.setns(fd, flags)
        error = ctypes.get_errno() if rc else 0
        changed = [int(a != b) for a, b in zip(before, namespaces())]
    finally:
        finish.set()
        if shared:
            thread.join()
        if fd is not None:
            os.close(fd)
            os.close(resume)
            if os.waitpid(pid, 0)[1]:
                raise RuntimeError("target failed")
    print(kind, hex(flags), int(shared), error, *changed, os.getcwd(), *peer, flush=True)


if __name__ == "__main__":
    if sys.platform != "linux" or os.geteuid():
        raise SystemExit("requires root in a Linux test VM")
    for kind, values in (
        ("mnt", [0, MOUNT, UTS, MOUNT | UTS]),
        ("pidfd", [0, MOUNT, UTS, MOUNT | UTS, MOUNT | PID, MOUNT | USER, MOUNT | FS]),
        ("unshare", [0, VM, SIGHAND, THREAD, FS, FILES, PID, UTS, VM | UTS, 1]),
    ):
        for flags in values:
            for shared in (False, True):
                worker = os.fork()
                if not worker:
                    run(shared, kind, flags)
                    os._exit(0)
                if os.waitpid(worker, 0)[1]:
                    raise SystemExit("probe failed")
