#!/usr/bin/env python3
# SPDX-License-Identifier: GPL-3.0-or-later
"""Collect set*id return codes and resulting IDs in isolated Linux children.

Run as root in a disposable test VM with full filesystem capabilities. The
first 320 rows start unprivileged, with distinct real/effective/saved IDs.
The final 14 start privileged with a non-root filesystem ID.
"""
import ctypes
import itertools
import os
import sys

libc = ctypes.CDLL(None, use_errno=True)


def effective():
    with open("/proc/self/status", encoding="ascii") as status:
        return next(int(row.split()[1], 16) for row in status if row.startswith("CapEff:"))


def child(callback, *args):
    pid = os.fork()
    if not pid:
        try:
            callback(*args)
        except BaseException:
            import traceback
            traceback.print_exc()
            os._exit(1)
        os._exit(0)
    if os.waitpid(pid, 0)[1]:
        raise SystemExit("credential probe failed")


def unprivileged(group, fs, kind, call, args):
    os.setgroups([])
    os.setresgid(1101, 1102, 1103)
    os.setresuid(1101, 1102, 1103)
    if effective() or fs(1103) != 1102:
        raise RuntimeError("expected a clean unprivileged process")
    try:
        result = call(*args) or 0
    except OSError as error:
        result = -error.errno
    final = os.getresgid() if group else os.getresuid()
    print(int(group), kind, *args, result, *final, fs(-1), flush=True)


def privileged(group, fs, name, call, args):
    prior = effective()
    if fs(65534) != 0 or fs(-1) != 65534:
        raise RuntimeError("failed to change filesystem ID")
    before = effective()
    call(*args)
    print("group" if group else "user", name, 65534, fs(-1),
          hex(prior ^ before), hex(prior ^ effective()), flush=True)


def main():
    if sys.platform != "linux" or any(os.getresuid() + os.getresgid()):
        raise SystemExit("run as root:root in a Linux test VM")
    operations = [(os.setuid, os.setreuid, os.setresuid, libc.setfsuid),
                  (os.setgid, os.setregid, os.setresgid, libc.setfsgid)]
    for group, calls in enumerate(operations):
        for kind, (call, arity) in enumerate(zip(calls, (1, 2, 3, 1))):
            for args in itertools.product((-1, 1101, 1102, 1103, 1104), repeat=arity):
                child(unprivileged, group, calls[-1], kind, call, args)
    for group, (single, pair, triple, fs) in enumerate(operations):
        for name, call, args in [
            ("single", single, (0,)), ("pair", pair, (-1, -1)),
            ("omit", triple, (-1, -1, -1)), ("real", triple, (0, -1, -1)),
            ("effective", triple, (-1, 0, -1)), ("saved", triple, (-1, -1, 0)),
            ("resetfs", fs, (0,)),
        ]:
            child(privileged, group, fs, name, call, args)


if __name__ == "__main__":
    main()
