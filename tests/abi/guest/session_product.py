#!/usr/bin/env python3
# SPDX-License-Identifier: GPL-3.0-or-later
"""Exercise a disposable, stopped Alpine environment via both desktop deployments."""
import argparse
import os
from pathlib import Path
import secrets
import subprocess


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument('runner', type=Path)
    parser.add_argument('environment', help='existing test environment with a writable home')
    parser.add_argument('--cpus', type=int, required=True)
    parser.add_argument('--memory-mib', type=int, required=True)
    args = parser.parse_args()
    base = [str(args.runner.resolve()), 'env', 'run', args.environment, '--kernel']
    guest = base + ['guest', '--offline', '--cpus', str(args.cpus),
                    '--memory-mib', str(args.memory_mib)]
    hosted = base + ['hosted'] + (['--no-pty'] if os.name == 'nt' else [])
    # The home directory is persistent, unlike a boot-local tmpfs.
    token = secrets.token_hex(16)
    name = '.trames-deployment-' + token

    def run(mode, script, stdin=b'', code=0):
        proc = subprocess.run(mode + ['--', '/bin/sh', '-ec', script, 'check', name, token],
                              input=stdin, capture_output=True, timeout=120)
        if proc.returncode != code:
            raise RuntimeError((mode, proc.returncode, proc.stdout[-512:], proc.stderr[-512:]))
        return proc

    data = bytes(range(256)) * 512 + b'\nCAPTURE 0 0 0\n'
    first = run(guest, 'set -C; echo "$2" >"$HOME/$1"; cat; echo diag >&2; exit 37', data, 37)
    if first.stdout != data or first.stderr != b'diag\n':
        raise RuntimeError(('foreground pipe mismatch', len(first.stdout), first.stderr[-512:]))
    run(hosted, 'f="$HOME/$1"; grep -qx "$2" "$f"; echo "host-$2" >"$f"')
    run(guest, 'f="$HOME/$1"; grep -qx "host-$2" "$f"; rm "$f"')
    print('Guest, Hosted and Guest again passed same-store recovery, exit status and binary I/O')


if __name__ == '__main__':
    main()
