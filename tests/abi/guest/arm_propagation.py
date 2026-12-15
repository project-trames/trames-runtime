#!/usr/bin/env python3
# SPDX-License-Identifier: GPL-3.0-or-later
"""Check mount propagation and isolation across views. Native tests require CAP_SYS_ADMIN."""
from arm_mount_cases import mount_cases

CASES = {
    'U':'unshare', 'T':'task', 'E':'events', 'S':'snapshot',
    'x': 'isolated', 'y': 'credentials', 'z': 'split3', 'w': 'disposal',
    'j': 'rootspace', 'k': 'terminals',
    'p': 'peers', 'b': 'busy', 'd': 'direction', 'c': 'chain', 's': 'subtree',
    'u': 'prune', 'r': 'recursive', 'a': 'rollback', 'm': 'moves', 't': 'stack',
    'n': 'nested', 'e': 'errors', 'i': 'inherited', 'v': 'transfer',
    'l': 'retain', 'h': 'reparent', 'o': 'detached', 'g': 'root', 'f': 'capacity',
}
DIRS = ('a', 'b', 'c', 'd')
NATIVE = 'UTExyzkpbdcsuramtneivlho'


if __name__ == '__main__':
    mount_cases(__doc__, CASES, NATIVE, DIRS)
