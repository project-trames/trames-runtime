#!/usr/bin/env python3
# SPDX-License-Identifier: GPL-3.0-or-later
"""Check mount propagation and isolation across views. Native tests require CAP_SYS_ADMIN."""
from arm_mount_cases import mount_cases

CASES = {
    'p': 'peers', 'b': 'busy', 'd': 'direction', 'c': 'chain', 's': 'subtree',
    'u': 'prune', 'r': 'recursive', 'a': 'rollback', 'm': 'moves', 't': 'stack',
    'n': 'nested', 'e': 'errors', 'i': 'inherited', 'v': 'transfer',
    'l': 'retain', 'h': 'reparent', 'o': 'detached', 'g': 'root', 'f': 'capacity',
}
DIRS = ('a', 'b', 'c', 'd')
NATIVE = 'pbdcsuramtneivlho'


if __name__ == '__main__':
    mount_cases(__doc__, CASES, NATIVE, DIRS)
