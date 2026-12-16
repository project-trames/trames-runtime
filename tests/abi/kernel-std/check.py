#!/usr/bin/env python3
# SPDX-License-Identifier: GPL-3.0-or-later
"""Compile actual kernel roots independently so device errors cannot mask VFS errors."""
import argparse
from pathlib import Path
import re
import subprocess
import sys

ROOT = Path(__file__).resolve().parents[3]
TARGETS = ('aarch64-unknown-none-softfloat', 'x86_64-unknown-none')
GROUPS = {'engine': ('engine',), 'accel': ('accel',), 'vulkan': ('vulkan',), 'media': ('audio', 'video', 'graphics'), 'linux': ('vfs', 'linux'), 'session': ('session',)}


def check(target, group, output):
    command = ['cargo', 'check', '--lib', '--locked', '--offline', '--keep-going',
               '--target', target, '--message-format=short']
    for name in GROUPS[group]:
        command.extend(['-p', 'trames-' + name])
    if target.startswith('x86_64') and group in ('linux', 'session','accel'):
        command.extend(['--features', f'trames-{group}/guest-amd64'])
    path = output / f'{target}-{group}.log'
    with path.open('w') as log:
        result = subprocess.run(command, cwd=ROOT, stdout=log, stderr=subprocess.STDOUT)
    status = 'ok'
    if result.returncode:
        failed = re.findall(r"^error: (?:could not compile|failed to run custom build command for) `([^ `]+)",
                            path.read_text(errors='replace'), re.MULTILINE)
        status = 'failed ' + ', '.join(sorted(set(failed)) or [str(result.returncode)])
    print(target, group, status, path, flush=True)
    return result.returncode


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument('--output', type=Path, default=ROOT / 'target/kernel-std')
    parser.add_argument('--target', action='append', choices=TARGETS)
    parser.add_argument('--group', action='append', choices=GROUPS)
    args = parser.parse_args()
    args.output.mkdir(parents=True, exist_ok=True)
    results = [check(t, g, args.output) for t in args.target or TARGETS for g in args.group or GROUPS]
    return int(any(results))


if __name__ == '__main__':
    sys.exit(main())
