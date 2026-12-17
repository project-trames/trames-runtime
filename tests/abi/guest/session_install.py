#!/usr/bin/env python3
# SPDX-License-Identifier: GPL-3.0-or-later
"""Exercise first-boot publication with real monitor loss, then cold reopen."""
import argparse
import os
from pathlib import Path
import subprocess
import tempfile


def prepare(kernel, rootfs, directory):
    from arm_session import filesystem, launch, pack

    root = filesystem(rootfs)
    env = ['PATH=/bin:/usr/bin:/sbin:/usr/sbin']
    for name, archive, command in (
        ('truncated', root[:-1], ['/bin/sh']),
        ('missing', root, ['/missing-executable']),
        ('install', root, ['/bin/sh', '-c', 'echo started >/ran || exit 1; exit 37']),
        ('read', None, ['/bin/sh', '-c', 'if test -f /ran; then cat /ran; else echo ready; fi']),
    ):
        image = launch(archive or b'', command, env, b'', reopen=archive is None)
        (directory / (name + '.ram')).write_bytes(pack(kernel, image, 512 << 20))


def run(monitor, images, directory):
    def boot(name, disk, create, cut=''):
        return subprocess.run(
            [monitor, images / (name + '.ram'), '--capture', '90',
             '--init-disk' if create else '--disk', disk],
            env=dict(os.environ, TRAMES_TEST_INSTALL_CUT=cut),
            capture_output=True, timeout=98)

    def refused(disk, create):
        p = boot('install' if create else 'read', disk, create)
        if p.returncode != 2 or b'disk grant failed' not in p.stderr:
            raise RuntimeError(('unexpected grant', disk, create, p))

    for case in ('truncated', 'missing', 'before', 'after', 'normal'):
        disk = directory / case
        invalid = case in ('truncated', 'missing')
        p = boot(case if invalid else 'install', disk, True,
                 case if case in ('before', 'after') else '')
        if invalid:
            # Only an explicit launch error counts. Never accept a timeout,
            # a CPU fault, an early monitor rejection or a kernel panic.
            arm = p.returncode == 2 and b'CPU0 failed 0xbad6 ' in p.stderr
            amd = p.returncode == 1 and b'CPU 0 stopped 0xbad6 ' in p.stderr
            if not (arm or amd):
                raise RuntimeError((case, p))
        elif case == 'normal':
            if p.returncode or not p.stdout.endswith(b'CAPTURE 37 0 0\n'):
                raise RuntimeError((case, p))
        elif p.returncode != (81 if case == 'before' else 82):
            raise RuntimeError((case, p))
        committed = case in ('after', 'normal')
        if ((disk / 'manifest').is_file() != committed or
                (disk / 'manifest.install').is_file() == committed):
            raise RuntimeError(('publication', case, list(disk.iterdir())))
        refused(disk, True)
        if committed:
            p = boot('read', disk, False)
            expected = b'ready\n' if case == 'after' else b'started\n'
            if p.returncode or not p.stdout.endswith(
                    b'CAPTURE 0 %d 0\n' % len(expected) + expected):
                raise RuntimeError(('reopen', case, p))
        else:
            refused(disk, False)
        print('first boot', case, 'committed' if committed else 'unpublished', flush=True)


if __name__ == '__main__':
    parser = argparse.ArgumentParser(description=__doc__)
    for field in ('kernel', 'rootfs', 'monitor', 'images'):
        parser.add_argument('--' + field, type=Path)
    args = parser.parse_args()
    with tempfile.TemporaryDirectory() as tmp:
        images = args.images or Path(tmp)
        if args.kernel and args.rootfs:
            prepare(args.kernel, args.rootfs, images)
        elif not args.images:
            parser.error('supply --kernel and --rootfs or --images')
        if args.monitor:
            run(args.monitor.resolve(), images, Path(tmp))
        elif not args.images:
            parser.error('supply --monitor to execute or --images to save images')
