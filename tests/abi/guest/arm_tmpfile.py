#!/usr/bin/env python3
# SPDX-License-Identifier: GPL-3.0-or-later
"""Exercise unnamed tmpfs files and linkat publication. Native tests require CAP_SYS_ADMIN."""
from arm_mount_cases import mount_cases

CASES = {
    'b': 'basic', 'p': 'publish', 'l': 'lifetime', 'm': 'magic', 'x': 'exclusive',
    'e': 'errors', 'q': 'quota', 'a': 'mapping', 's': 'shared', 't': 'mounts',
    'f': 'filesystem', 'i': 'inherit', 'o': 'owner', 'c': 'metadata',
    'w': 'watch', 'd': 'directory', 'r': 'isolation', 'v': 'relative', 'k': 'pinned',
    'g': 'volume',
}
DIRS = ('a', 'b')
NATIVE = 'bplmxeqastfiocwdrvk'


if __name__ == '__main__':
    mount_cases(__doc__, CASES, NATIVE, DIRS)
