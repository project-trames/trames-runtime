#!/usr/bin/env python3
# SPDX-License-Identifier: GPL-3.0-or-later
"""Linux arm64 NETLINK_ROUTE lifecycle, dumps, direct lookups and waits."""
import arm_debian

if __name__ == '__main__':
    cases = [(name, ['probe', name], b'', b'', 0) for name in
             ('ports', 'dumps', 'query', 'epoll', 'wake', 'batch', 'ancillary')]
    arm_debian.main(cases)
