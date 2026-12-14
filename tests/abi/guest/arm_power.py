#!/usr/bin/env python3
# SPDX-License-Identifier: GPL-3.0-or-later
"""Isolated Guest instance lifecycle. Never invoke the probe on a native kernel."""
import argparse
from pathlib import Path
import tempfile

from arm_debian import LD, bundle, run, userspace

EXIT = 0x4d350000
HALT, OFF, RESTART, RESTART2 = range(0x4d350100, 0x4d350104)
DEFAULT = (1, 1, b'')
CASES = {
    'p': ('policy', EXIT, None),
    'h': ('halt', HALT, DEFAULT),
    'o': ('child-poweroff', OFF, (2, 0, b'')),
    'r': ('restart', RESTART, (1, 0, b'')),
    'e': ('restart2', RESTART2, (1, 0, b'recovery')),
    'l': ('limit', RESTART2, (1, 1, b'x' * 255)),
    'n': ('empty', RESTART2, DEFAULT),
    'i': ('in-flight', OFF, (2, 1, b'')),
    'v': ('drain-readback', EXIT, None),
    'w': ('save', EXIT, None),
    'd': ('denied-cold', EXIT, None),
    'c': ('cold', RESTART2, (1, 1, b'payload')),
}


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument('runner', type=Path)
    parser.add_argument('root', type=Path)
    parser.add_argument('probe', type=Path)
    parser.add_argument('images', nargs='+', type=Path)
    args = parser.parse_args()
    archive = userspace(args.root, (), (LD, 'libc.so.6'), {'usr/bin/probe': args.probe.read_bytes()})
    for image in args.images:
        print(image, flush=True)
        for scenario in (*'phoreln', 'wdc', 'iv'):
            with tempfile.TemporaryDirectory() as tmp:
                path = Path(tmp)
                store = (path / 'disk', str(1024 * 1024))
                for k in scenario:
                    name, code, power = CASES[k]
                    print('running', name, flush=True)
                    ram = bundle(image, archive, ['/bin/probe', k], b'')
                    reads = [] if k in 'dc' else None
                    mode = '--store-audit' if reads is not None else '--store'
                    result = run(args.runner, path / 'launch.ram', ram, b'', code, store,
                                 '--store-delay' if k == 'i' else mode, reads=reads, power=power)
                    if k == 'i' and (result[4], *result[6:8]) != (2, 2, 1):
                        raise ValueError(f'expected one outstanding write at shutdown {result}')
                    if k in 'pholn' and result[4]:
                        raise ValueError(f'unexpected storage traffic {result}')
                    if reads is not None and sorted(off for _, off in reads) != ([0, 8192] if k == 'c' else []):
                        raise ValueError(f'unexpected reads {reads}')
                    print(name, *result, flush=True)
                    if k in 're':
                        # Only after the exact restart event. Bound the loop to one reboot.
                        result = run(args.runner, path / 'launch.ram', ram, b'', OFF, store, power=DEFAULT)
                        print(name + '-cold-boot', *result, flush=True)


if __name__ == '__main__':
    main()
