#!/usr/bin/env python3
# SPDX-License-Identifier: GPL-3.0-or-later
"""Check the common service protocol and legacy browser recovery reports."""
import re

from arm_code_service import TCP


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
    count = check_output(text, mode, transport)
    print(mode, calls, faults, stack, ns, 'extensions', count, flush=True)
    return count


def check_output(text, mode, transport):
    # The service can answer every HTTP request and exit cleanly while a
    # background extension or workspace operation has already failed.
    failure = re.search(r'^.*(?:rejected promise not handled|UnhandledPromiseRejection|\bFileSystemError\b).*$',
                        text, re.I | re.M)
    if failure:
        raise ValueError((mode, transport, failure[0]))
    reboot = mode == 'check-persistence'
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
    return count
