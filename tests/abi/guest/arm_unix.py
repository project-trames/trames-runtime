#!/usr/bin/env python3
# SPDX-License-Identifier: GPL-3.0-or-later
"""AF_UNIX and event waiting. Run one identical glibc PIE per case."""
import string

import arm_debian

NAMES = ('basics', 'stream', 'seqpacket', 'backlog', 'addressed', 'datagram-pair',
         'packet-pair', 'rights', 'credentials', 'flow', 'timeouts', 'counter',
         'edges', 'lifetime', 'pressure', 'poll', 'interrupt', 'restart', 'errors',
         'pass-socket', 'signal-mask', 'glibc', 'mmsg', 'mmsg-wait',
         'wait-for-one', 'mmsg-errors', 'timed-interrupt', 'reset-pending',
         'socket-buffers', 'registry', 'pathname')

if __name__ == '__main__':
    cases = [(name, ['probe', string.ascii_letters[i]], b'', b'', 0)
             for i, name in enumerate(NAMES)]
    arm_debian.main(cases)
