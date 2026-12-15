#!/usr/bin/env python3
# SPDX-License-Identifier: GPL-3.0-or-later
"""Process-control state, reparenting, saved ELF vectors and VMA labels."""
from arm_debian import main

if __name__ == '__main__':
    main([(name, ['probe', name], b'', b'', 0) for name in
          ('thread', 'shared', 'policy', 'exec', 'live', 'zombie', 'ignore', 'auxv',
           'dense', 'sparse', 'reserve', 'mixed', 'limits')])
