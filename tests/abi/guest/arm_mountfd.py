#!/usr/bin/env python3
# SPDX-License-Identifier: GPL-3.0-or-later
"""Exercise descriptor mounts and detached filesystems. Native tests require CAP_SYS_ADMIN."""
from arm_mount_cases import mount_cases

CASES = {
    'l': 'lifecycle', 'm': 'moves', 'a': 'attributes', 'r': 'recursive',
    'p': 'pick', 'e': 'exhaustion', 'i': 'invalid', 'c': 'clone', 'f': 'fork',
    't': 'devpts', 'd': 'release',
    'v': 'aliases', 's': 'subtree', 'b': 'reconfigure',
}
DIRS = ('a', 'b')
NATIVE = 'larpeiftvsb'


if __name__ == '__main__':
    mount_cases(__doc__, CASES, NATIVE, DIRS)
