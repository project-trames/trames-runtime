#!/usr/bin/env python3
# SPDX-License-Identifier: GPL-3.0-or-later
"""Run the ARM64 Linux 7.0 file-cache ABI matrix."""
from arm_debian import main

if __name__ == '__main__':
    main([(name, ['probe', name], b'', b'', 0) for name in
          ('range', 'devices', 'files', 'pipes', 'sharing')])
