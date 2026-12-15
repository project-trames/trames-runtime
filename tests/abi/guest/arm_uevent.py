#!/usr/bin/env python3
# SPDX-License-Identifier: GPL-3.0-or-later
"""Netlink event sockets, receive filters, resource accounting and Guest sysfs."""
from arm_mount_cases import mount_cases

CASES = dict(p='ports', g='groups', f='filters', c='capacity', u='unicast',
             m='multicast', o='overflow', s='synthetic', i='injection')

if __name__ == '__main__':
    mount_cases(__doc__, CASES, 'pgfcumo', ('a',), private_net=True)
