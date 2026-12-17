#!/usr/bin/env python3
# SPDX-License-Identifier: GPL-3.0-or-later
"""Boot Debian's packaged default target twice on a single resident Session disk."""
import argparse
from pathlib import Path
import re
import tempfile

import arm_default as sd
from arm_session import Init, filesystem, launch, pack
from arm_session_check import capture
from session_systemd import boot_output, is_amd64, run_stage

STAGES = ('boot', 'read', 'reboot', 'verify')
AUDIT = """cd /var/lib
read status <accepted
test "$status" = active
rm accepted
test -s /etc/ld.so.cache
test ! -e /run/credentials/systemd-sysctl.service
file=systemd/random-seed
test -s "$file"
test "$(stat -c %a "$file")" = 600
digest=$(sha256sum "$file")
"""


def prepare(kernel, root, overlay, ldconfig, folder):
    env = [k + '=' + v for k, v in sd.ENVIRONMENT.items()]
    argv = ['/' + sd.INIT, '--system', '--log-level=debug']

    def image(name, command, archive=b'', policy=Init.DISABLED):
        data = launch(archive, command, env, b'', reopen=not archive, systemd=policy)
        (folder / (name + '.ram')).write_bytes(pack(kernel, data, 1024 << 20))

    with tempfile.TemporaryDirectory() as tmp:
        archive = Path(tmp) / 'root.tar'
        archive.write_bytes(sd.userspace([root, overlay], state=True, ldconfig=ldconfig,
                                         amd64=is_amd64(kernel)))
        image('boot', argv, filesystem(archive), Init.MACHINE)
    # Model a /usr update between boots so ConditionNeedsUpdate refreshes
    # the cache again. Neither seed contents nor their digest leave the disk.
    image('read', ['/bin/dash', '-ec', AUDIT + 'umask 077; echo "$digest" >digest; touch /usr'])
    image('reboot', argv, policy=Init.MACHINE)
    image('verify', ['/bin/dash', '-ec', AUDIT + 'read prior <digest; test "$digest" != "$prior"; rm digest'])


def check_stage(stage, data, stream=None):
    if stage in ('read', 'verify'):
        header, code, stdout, stderr = capture(data)
        print(header.decode(), flush=True)
        if code or stdout or stderr:
            raise ValueError((stage, 'disk audit failed', code))
        return
    output = boot_output(data, stream)
    if 'Detected virtualization container-other.' in output:
        raise ValueError('unexpected container deployment')
    if re.search(r'Job \d+ \S+/stop finished, result=(?!done\b)', output):
        raise ValueError('failed stop job')
    sd.check_default(output, state=True, cache=True, persistent_root=True)
    sd.ordered(output, (r'Syncing filesystems and block devices\.',
                        r'Unmounting file systems\.', r'All filesystems unmounted\.',
                        r'Syncing filesystems and block devices\.', r'Powering off\.'))


def check(*results):
    if len(results) != len(STAGES):
        raise ValueError('four Session results required')
    for name, data in zip(STAGES, results):
        check_stage(name, data)


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument('directory', type=Path)
    parser.add_argument('--prepare', nargs=4, type=Path, metavar=('KERNEL', 'ROOT', 'OVERLAY', 'LDCONFIG'))
    parser.add_argument('--monitor', type=Path)
    parser.add_argument('--check', action='store_true')
    parser.add_argument('--live', action='store_true')
    parser.add_argument('--timeout', type=int, default=150, help='monitor deadline in seconds per VM')
    args = parser.parse_args()
    if args.timeout <= 0:
        parser.error('timeout must be positive')
    folder = args.directory
    if args.prepare:
        folder.mkdir(parents=True, exist_ok=True)
        prepare(*args.prepare, folder)
    if args.monitor or args.check:
        with tempfile.TemporaryDirectory() as tmp:
            for name in STAGES:
                console = name + '.log' if args.live and name in ('boot', 'reboot') else None
                if args.monitor:
                    print('running', name, flush=True)
                    run_stage(args.monitor.resolve(), folder, name, Path(tmp) / 'disk',
                              args.timeout, console=console)
                check_stage(name, (folder / (name + '.bin')).read_bytes(),
                            (folder / console).read_bytes() if console else None)
    elif not args.prepare:
        parser.error('supply --prepare, --monitor, or --check')


if __name__ == '__main__':
    main()
