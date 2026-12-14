#!/usr/bin/env python3
# SPDX-License-Identifier: GPL-3.0-or-later
"""Exercise code-server's HTTP and durable session paths on HVF or KVM."""
import argparse
import os
from pathlib import Path
import re
import subprocess
import tempfile

from arm_code_service import TCP, boot, volume


def verify(report, mode, transport='unix'):
    # A successful host runner may still report a nonzero Guest exit.
    def field(key):
        rows = [line[len(key) + 1:] for line in report.splitlines() if line.startswith(key + ' ')]
        if len(rows) != 1:
            raise ValueError((mode, key, rows))
        return rows[0]

    text = bytes.fromhex(field('OUTPUT')).decode(errors='replace')
    status, calls, faults, stack, ns = (int(x, 0) for x in field('RESULT').split())
    if status != 0x4d350000 or not 0 < stack < 65536 or field('FAULT') != '0 0 0':
        raise ValueError((mode, hex(status), stack, text))
    # PID 1 can end the VM with the server's single I/O slot occupied.
    # arm.c drains the provider and checks every delivery before returning.
    # The standalone readback has no background server.
    queued, observed = map(int, field('IO').split()[:2])
    if (not queued or queued > int(field('STORE').split()[0])
            or not 0 <= queued - observed <= int(mode != 'check-persistence')):
        raise ValueError((mode, field('IO')))
    if field('ENOSYS') != '425' or re.search(r'uv_interface_addresses|SQLITE_|ENOSPC', text):
        raise ValueError((mode, field('ENOSYS'), text))
    reboot = mode == 'check-persistence'
    processes = [int(x) for x in field('PROCESS').split()]
    if processes[:4] != ([0, 0, 0, 0] if reboot else [2, 2, 0, 0]):
        raise ValueError((mode, processes))
    if reboot:
        for folder in ('.local/share/code-server/User/globalStorage', '.vscode-oss-shared/sharedStorage'):
            if not re.search(r'^integrity ok ' + re.escape(folder) + r' [1-9]\d*$', text, re.M):
                raise ValueError((mode, text))
    else:
        # The in-Guest client also compares the workbench bytes with the package.
        listener = '/tmp/editor.sock' if transport == 'unix' else 'http://'
        if transport in TCP:
            for action in ('authenticated', 'logged out'):
                if action + ' ' + TCP[transport] not in text.splitlines():
                    raise ValueError((mode, text))
        requests = re.findall(r'^HTTP (\S+) 200 ([1-9]\d*)$', text, re.M)
        if (len(requests) != 4 or [r[0] for r in requests[:2]] != ['/healthz', '/']
                or not requests[2][0].endswith('/workbench.js') or int(requests[2][1]) <= 1024**2
                or requests[3][0] != '/manifest.json' or 'Session server listening' not in text
                or 'HTTP server listening on ' + listener not in text):
            raise ValueError((mode, text))
    count = None
    if mode != 'client':
        action = 'recovered' if reboot else 'committed'
        match = re.search(r'^session ' + action + r' ([1-9]\d*)$', text, re.M)
        if not match:
            raise ValueError((mode, text))
        count = int(match[1])
    print(mode, calls, faults, stack, ns, 'extensions', count, flush=True)
    return count


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument('--transport', choices=['unix', *TCP], default='unix')
    parser.add_argument('package', type=Path)
    parser.add_argument('manifest', type=Path)
    parser.add_argument('root', type=Path)
    parser.add_argument('runner', type=Path)
    parser.add_argument('images', nargs='+', type=Path)
    args = parser.parse_args()
    data = volume(args.package, args.manifest, args.root)
    env = dict(os.environ, TRAMES_GUEST_SERVICE_TEST='1', TRAMES_GUEST_TIMEOUT_REPORT='1')
    for image in args.images:
        print(image, args.transport, flush=True)
        with tempfile.TemporaryDirectory() as tmp:
            folder = Path(tmp)
            ram = folder / 'boot.ram'
            counts = []
            for mode in ('client', 'persist', 'check-persistence'):
                disk = folder / ('plain' if mode == 'client' else 'session')
                ram.write_bytes(boot(image, data, mode, args.transport))
                result = subprocess.run([args.runner, ram, '--store', disk, str(8 << 20)],
                                        capture_output=True, env=env, timeout=35, check=True)
                counts.append(verify(result.stdout.decode(), mode, args.transport))
            if counts[1] != counts[2]:
                raise ValueError(('extension count changed after reboot', counts))


if __name__ == '__main__':
    main()
