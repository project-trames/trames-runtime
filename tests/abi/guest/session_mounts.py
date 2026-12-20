#!/usr/bin/env python3
# SPDX-License-Identifier: GPL-3.0-or-later
"""Boot Alpine, grow and retire sibling mounts, then reopen the same volume."""
import argparse
from pathlib import Path
import struct
import subprocess
import tempfile

# Use mountpoint lookups and /proc on both sides of a move. A retry that
# silently loses the last sibling or leaves a stale parent must fail.
MOUNTS = r'''
mkdir -p /tmp/mounts
cd /tmp/mounts
i=0
while [ "$i" -lt 80 ]; do
    mkdir "$i"
    mount -t tmpfs tmpfs "$i"
    echo "$i" >"$i/value"
    i=$((i+1))
done
test "$(grep -c ' /tmp/mounts/[0-9]* ' /proc/self/mountinfo)" -eq 80
mkdir moved
mount -o move 1 moved
test ! -e 1/value
test "$(cat moved/value)" = 1
umount moved
while [ "$i" -gt 0 ]; do
    i=$((i-1))
    if [ "$i" -ne 1 ]; then
        test "$(cat "$i/value")" = "$i"
        umount "$i"
        test ! -e "$i/value"
    fi
done
if grep -q ' /tmp/mounts/' /proc/self/mountinfo; then exit 1; fi
echo mounts-ok
'''


def prepare(folder, kernel, rootfs):
    from arm_session import filesystem, launch, pack, sized
    env = ['PATH=/bin:/usr/bin:/sbin:/usr/sbin']
    initial = launch(filesystem(rootfs), ['/bin/echo', 'installed'], env, b'')
    (folder / 'install.ram').write_bytes(pack(kernel, initial, 512 << 20))
    image = pack(kernel, b'', 512 << 20)
    (folder / 'boot.ram').write_bytes(image)
    cpus, = struct.unpack_from('<Q', image, 0x100000 + 16 * 8)
    login = b'TRAMESD3' + struct.pack('<3Q', 0, 0, 0) + sized(b'/')
    for name, args in [('before', ['/bin/echo', 'before']),
                       ('mounts-ok', ['/bin/sh', '-ec', MOUNTS]),
                       ('after', ['/bin/echo', 'after'])]:
        data = login + launch(b'', args, env, b'', reopen=True)[8:]
        (folder / name).write_bytes(struct.pack('<3Q', cpus, 512 << 20, len(data)) + data)


def run(folder, monitor, disk):
    for name in ('installed', 'before', 'mounts-ok', 'after'):
        if name == 'installed':
            args = [folder / 'install.ram', '--capture', '60', '--init-disk', disk]
            data = b''
        else:
            args = [folder / 'boot.ram', '--launch', '--disk', disk]
            data = (folder / name).read_bytes()
        result = subprocess.run([monitor, *args], input=data, capture_output=True, timeout=70)
        expected = (name + '\n').encode()
        if result.returncode or not result.stdout.endswith(
                b'\nCAPTURE 0 %d 0\n' % len(expected) + expected):
            raise RuntimeError((name, result.returncode, result.stdout[-400:], result.stderr[-400:]))
        print(name, 'passed', flush=True)


if __name__ == '__main__':
    parser = argparse.ArgumentParser(description=__doc__)
    for option in ('kernel', 'rootfs', 'monitor', 'images'):
        parser.add_argument('--' + option, type=Path)
    options = parser.parse_args()
    with tempfile.TemporaryDirectory() as tmp:
        images = options.images or Path(tmp)
        if options.kernel and options.rootfs:
            images.mkdir(exist_ok=True)
            prepare(images, options.kernel, options.rootfs)
        elif not options.images or not options.monitor or options.kernel or options.rootfs:
            parser.error('supply --kernel and --rootfs, or --images and --monitor')
        if options.monitor:
            run(images, options.monitor.resolve(), Path(tmp) / 'volume')
        elif not options.images:
            parser.error('supply --monitor or --images')
