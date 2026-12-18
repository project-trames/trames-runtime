#!/usr/bin/env python3
# SPDX-License-Identifier: GPL-3.0-or-later
"""Run socket and mount namespace probes in fresh, isolated production Sessions."""
import argparse
from pathlib import Path
import subprocess
import tempfile

from arm_session import launch, pack
from arm_uevent import CASES as EVENTS
from arm_session_check import check
from session_lifecycle import probe_root
from session_probes import build_probes

MOUNTS = {
    'l': 'lifecycle', 'm': 'moves', 'a': 'attributes', 'r': 'recursive',
    'p': 'pick', 'e': 'exhaustion', 'i': 'invalid', 'c': 'clone', 'f': 'fork',
    't': 'devpts', 'd': 'release', 'v': 'aliases', 's': 'subtree', 'b': 'reconfigure',
}
ROUTES = ('ports', 'dumps', 'query', 'epoll', 'wake', 'batch', 'ancillary')
TCP = ('4', '6', 'dual', 'only', 'mapped', 'refused', 'keepalive', 'bind',
       'pending', 'stress', 'tuple', 'half', 'zero-linger', 'isolated')
GROUPS = {'mountfd': MOUNTS, 'keyrings': {'retire': 'retire'}, 'route': {s: s for s in ROUTES}, 'tcp': {s: s for s in TCP}}


def programs(folder, amd64, selected):
    # Keep the entire uevent suite runnable during migration. Its existing
    # Linux and legacy-board runner is still required for comparison.
    groups = dict(GROUPS, uevent=EVENTS) if selected and 'uevent' in selected else GROUPS
    for group, names in groups.items():
        if selected and group not in selected:
            continue
        source = 'session_keyrings' if group == 'keyrings' else 'arm_' + group
        program, = build_probes(folder, amd64, [source])
        yield group, program, names


def cases(folder, amd64, selected=()):
    for group, program, names in programs(folder, amd64, selected):
        root = probe_root(program, (b'a', b'b'))
        for arg, label in names.items():
            yield group + '-' + label, launch(root, ['/bin/probe', arg], [], b'')


def native(folder, amd64, selected):
    for group, program, names in programs(folder, amd64, selected):
        for arg, label in names.items():
            # Keep the original Linux reference set. The isolation case
            # requires a Guest with no external routes.
            if group == 'keyrings' or arg == 'isolated' or (group == 'mountfd' and arg not in 'larpeiftvsb'):
                continue
            with tempfile.TemporaryDirectory() as tmp:
                command = [str(program.resolve()), arg]
                if group == 'mountfd':
                    for directory in ('a', 'b'):
                        (Path(tmp) / directory).mkdir()
                    command = ['unshare', '--mount', '--propagation', 'private', '--fork', *command]
                p = subprocess.run(command, cwd=tmp, timeout=25, capture_output=True)
                if p.returncode or p.stdout or p.stderr:
                    raise ValueError((group, label, p))
                print('native', group, label, flush=True)


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument('--kernel', type=Path)
    parser.add_argument('--monitor', type=Path)
    parser.add_argument('--native', action='store_true', help='Linux reference, mounts require CAP_SYS_ADMIN')
    parser.add_argument('--amd64', action='store_true')
    parser.add_argument('--group', choices=[*GROUPS, 'uevent'], action='append',
                        help='Repeat to select suites. uevent is an explicit migration check.')
    parser.add_argument('--memory-mib', type=int, default=512)
    args = parser.parse_args()
    if args.native and args.group and 'uevent' in args.group:
        parser.error('use arm_uevent.py --native for the private-network Linux reference')
    if args.native and (args.kernel or args.monitor):
        parser.error('run the Linux reference separately')
    if not args.native and not (args.kernel and args.monitor):
        parser.error('provide --kernel and --monitor')
    failures = []
    with tempfile.TemporaryDirectory() as tmp:
        folder = Path(tmp)
        if args.native:
            return native(folder, args.amd64, args.group)
        ram = folder / 'probe.ram'
        for name, user in cases(folder, args.amd64, args.group):
            ram.write_bytes(pack(args.kernel, user, args.memory_mib << 20))
            try:
                print(name, check(args.monitor.resolve(), ram, (b'', b'', 0)), flush=True)
            except (ValueError, subprocess.TimeoutExpired) as error:
                print('FAIL', name, error, flush=True)
                failures.append(name)
    if failures:
        raise SystemExit(f'failed {failures}')


if __name__ == '__main__':
    main()
