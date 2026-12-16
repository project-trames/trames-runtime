#!/usr/bin/env python3
# SPDX-License-Identifier: GPL-3.0-or-later
"""Run the same ARM64 execve syscall probe with a native loader or a Guest image."""
import argparse
from pathlib import Path
import struct
import tempfile

from arm_alpine import bundle, run
from arm_debian import LD, check, userspace


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument('runner', type=Path)
    parser.add_argument('root', type=Path)
    parser.add_argument('probe', type=Path)
    parser.add_argument('image', type=Path)
    parser.add_argument('--native', action='store_true')
    args = parser.parse_args()
    archive = userspace(args.root, (), (LD, 'libc.so.6'), {'usr/bin/probe': args.probe.read_bytes()})
    cases = [('execve', ['probe'], b'', b'', 0)]
    with tempfile.TemporaryDirectory() as tmp:
        folder = Path(tmp)
        if args.native:
            exe = folder / 'bin/probe'
            exe.parent.mkdir()
            exe.write_bytes(args.probe.read_bytes())
            exe.chmod(0o755)
            check(args, folder, archive, cases)
        check(args, folder, archive, cases, args.image)
        # Launch independently of execve with a multi-page argument block.
        ram = bundle(args.image, archive, ['/bin/probe', *(['hello' * 20] * 399)], b'')
        print('boot vectors', *run(args.runner, folder / 'vectors.ram', ram, b'', 0x4d350000))
        struct.pack_into('<Q', ram, 0x11f068, len(ram))
        run(args.runner, folder / 'bad.ram', ram, b'', 0xe011)
        print('truncated tail rejected')


if __name__ == '__main__':
    main()
