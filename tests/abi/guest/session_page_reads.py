#!/usr/bin/env python3
# SPDX-License-Identifier: GPL-3.0-or-later
"""Verify real page completions on a cold Session disk with the console event loop."""
import argparse
from pathlib import Path
import re
import socket
import subprocess
import tempfile

from arm_session import filesystem, launch, pack


def run(monitor, kernel, archive, directory):
    disk = directory / 'volume'
    image = directory / 'boot.ram'
    for reopen in (False, True):
        root = b'' if reopen else filesystem(archive)
        script = ('set -e; ' + ('' if reopen else 'dd if=/bin/busybox of=/root/busybox bs=16381 conv=fsync; chmod 755 /root/busybox; sync; ') +
                  'cmp /bin/busybox /root/busybox; /root/busybox sh -c "echo pages-ok"; exit 37')
        user = launch(root, ['/bin/sh', '-c', script], ['PATH=/bin:/usr/bin'], b'', reopen=reopen)
        image.write_bytes(pack(kernel, user, 512 << 20))
        with socket.socket() as listener:
            listener.bind(('127.0.0.1', 0))
            listener.listen(1)
            listener.settimeout(15)
            cmd = [monitor.resolve(), image, '--capture', '45',
                   '--disk' if reopen else '--init-disk', disk,
                   '--console', str(listener.getsockname()[1]), '24', '80', '4096']
            with subprocess.Popen(cmd, stdout=subprocess.PIPE) as proc:
                try:
                    with listener.accept()[0] as conn:
                        conn.settimeout(50)
                        output = bytearray()
                        while data := conn.recv(4096):
                            output.extend(data)
                    report = proc.communicate(timeout=5)[0]
                finally:
                    if proc.poll() is None:
                        proc.kill()
                print(report.decode(errors='replace'), flush=True)
                if proc.returncode or b'CAPTURE 37 0 0' not in report or b'pages-ok' not in output:
                    raise RuntimeError(output[-512:])
                match = re.search(rb'DISK_PAGES completed=(\d+) errors=0 barriers=(\d+)\b', report)
                if not match or not int(match[1]) or (not reopen and not int(match[2])):
                    raise RuntimeError('expected successful asynchronous reads and initial fsync with SESSION_DISK_STATS')


if __name__ == '__main__':
    parser = argparse.ArgumentParser()
    for name in ('monitor', 'kernel', 'archive'):
        parser.add_argument(name, type=Path)
    args = parser.parse_args()
    with tempfile.TemporaryDirectory() as work:
        run(args.monitor, args.kernel, args.archive, Path(work))
