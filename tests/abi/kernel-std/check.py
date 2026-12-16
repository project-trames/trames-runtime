#!/usr/bin/env python3
# SPDX-License-Identifier: GPL-3.0-or-later
"""Compile actual kernel roots independently so device errors cannot mask VFS errors."""
import argparse
from pathlib import Path
import csv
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


def diagnostics(paths, destination):
    """Merge repeated diagnostics without dropping target-specific failures."""
    rows = {}
    located = re.compile(r'^(.+?):(\d+):(\d+): error(?:\[(\w+)\])?: (.*)$')
    for target, group, path in paths:
        for line in path.read_text(errors='replace').splitlines():
            match = located.match(line)
            if match:
                source, number, column, code, message = match.groups()
                key = source, int(number), int(column), code or '', message
            elif line.startswith(('error:', 'error[')) and not line.startswith('error: could not compile '):
                key = '', 0, 0, '', line
            else:
                continue
            rows.setdefault(key, set()).add(f'{target}/{group}')
    with destination.open('w', newline='') as report:
        writer = csv.writer(report, delimiter='\t', lineterminator='\n')
        writer.writerow(('source', 'line', 'column', 'code', 'diagnostic', 'checks'))
        for key, checks in sorted(rows.items()):
            writer.writerow((*key, ','.join(sorted(checks))))
    if rows:
        print(f'{len(rows)} distinct errors, grouped by file in {destination}')


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument('--output', type=Path, default=ROOT / 'target/kernel-std')
    parser.add_argument('--target', action='append', choices=TARGETS)
    parser.add_argument('--group', action='append', choices=GROUPS)
    args = parser.parse_args()
    args.output.mkdir(parents=True, exist_ok=True)
    selected = [(t, g) for t in args.target or TARGETS for g in args.group or GROUPS]
    results = [check(t, g, args.output) for t, g in selected]
    diagnostics(((t, g, args.output / f'{t}-{g}.log') for t, g in selected),
                args.output / 'diagnostics.tsv')
    return int(any(results))


if __name__ == '__main__':
    sys.exit(main())
