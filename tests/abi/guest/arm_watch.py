#!/usr/bin/env python3
# SPDX-License-Identifier: GPL-3.0-or-later
"""Timer and signal descriptors, raw Linux waits and glibc wrappers."""
import string

import arm_debian

NAMES = (
    'realtime', 'monotonic', 'boottime', 'overruns', 'blocking-timer', 'reset',
    'nested', 'deadlines', 'timer-errors', 'set-ticks', 'signals', 'queued',
    'blocking-signal', 'epoll', 'ppoll', 'pselect', 'sigchld', 'reader',
    'retarget', 'signal-errors', 'select-bits', 'mask', 'mixed', 'libc',
    'ignored', 'vectors', 'empty-select', 'interrupt-timer', 'restart-timer', 'select-hup',
    'descriptor', 'timed-errors', 'timed-queue', 'timed-child', 'timed-infinite',
    'timed-interrupt', 'timed-timeout', 'suspend-pending', 'timed-libc',
)

if __name__ == '__main__':
    cases = [(name, ['probe', string.ascii_letters[i]], b'', b'', 0)
             for i, name in enumerate(NAMES)]
    arm_debian.main(cases)
