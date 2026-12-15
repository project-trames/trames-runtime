#!/usr/bin/env python3
# SPDX-License-Identifier: GPL-3.0-or-later
"""Exercise Debian's vendor default.target, including mount discovery and shutdown."""
import argparse
import io
import os
from pathlib import Path
import re
import tarfile
import tempfile

from arm_systemd import ENVIRONMENT, INIT, bundle, check_teardown, launch, ordered

TREES = ('usr/bin', 'usr/sbin', 'usr/lib/systemd', 'usr/lib/aarch64-linux-gnu',
         'usr/lib/tmpfiles.d', 'usr/lib/sysusers.d', 'usr/lib/sysctl.d',
         'usr/lib/modules-load.d', 'usr/share/dbus-1')
# These failures are visible in the degraded boot. Reject new failed jobs,
# but do not require any existing failure to persist.
KNOWN_FAILURES = {
    'ldconfig.service', 'systemd-initctl.socket',
    'systemd-journal-flush.service', 'systemd-journald.service',
    'systemd-logind.service', 'systemd-random-seed.service',
    'systemd-tmpfiles-setup-dev-early.service', 'systemd-tmpfiles-setup-dev.service',
    'systemd-tmpfiles-setup.service',
}
LINKS = {
    'lib': 'usr/lib', 'bin': 'usr/bin', 'sbin': 'usr/sbin',
    'var/run': '/run', 'var/lock': '/run/lock',
    'usr/lib/ld-linux-aarch64.so.1': 'aarch64-linux-gnu/ld-linux-aarch64.so.1',
    'etc/mtab': '../proc/self/mounts',
    'etc/systemd/system/graphical.target.wants/accept.service': '../accept.service',
}
CONFIG = {
    'etc/systemd/system/accept.service': b'''[Unit]
Description=Guest default target probe
DefaultDependencies=no
After=graphical.target
SuccessAction=poweroff
[Service]
Type=oneshot
ExecStart=/bin/dash -e /etc/accept
StandardOutput=null
StandardError=null
''',
    'etc/os-release': b'ID=debian\nVERSION_ID=13\n',
    'etc/fstab': b'',
    'etc/passwd': (b'root:x:0:0:root:/root:/bin/sh\nmessagebus:x:100:100::/nonexistent:/bin/false\n'
                   b'nobody:x:65534:65534::/nonexistent:/bin/false\n'),
    'etc/group': (b'root:x:0:\nmessagebus:x:100:\nsystemd-journal:x:101:\nusers:x:1000:\n'
                  b'nogroup:x:65534:\ntty:x:5:\nadm:x:4:\nutmp:x:43:\n'),
    'etc/machine-id': b'd40458e667e24553be822dbf27801e42\n',
}


REQUIRED = ('sysinit.target', 'basic.target', 'multi-user.target', 'graphical.target',
            'run-lock.mount', 'tmp.mount', 'dbus.service')
TMPFILES = ('systemd-tmpfiles-setup-dev-early.service', 'systemd-tmpfiles-setup-dev.service',
            'systemd-tmpfiles-setup.service')


def configuration(private_run):
    config = dict(CONFIG)
    units = REQUIRED + (('run-private.service', *TMPFILES) if private_run else ())
    config['etc/accept'] = b''.join(b'systemctl is-active --quiet ' + unit.encode() + b'\n'
                                    for unit in units) + b'echo active >/tmp/accepted\n'
    if not private_run:
        return config
    # Diagnostic control only. The normal boot retains the vendor propagation
    # policy. Change it with a real mount command, never a special Guest flag.
    config['etc/systemd/system/run-private.service'] = b'''[Unit]
Description=Test private propagation on /run
DefaultDependencies=no
[Service]
Type=oneshot
RemainAfterExit=yes
ExecStart=/usr/bin/mount -n --make-private /run
'''
    for unit in ('systemd-journald.service', *TMPFILES):
        config[f'etc/systemd/system/{unit}.d/propagation.conf'] = (
            b'[Unit]\nRequires=run-private.service\nAfter=run-private.service\n')
    return config


def userspace(roots, private_run=False):
    files = {}
    directory = (tarfile.DIRTYPE, '', 0o755)

    def tree(path, base):
        name = path.relative_to(base).as_posix()
        if path.is_symlink():
            files[name] = (tarfile.SYMTYPE, os.readlink(path), 0o777)
        elif path.is_dir():
            files[name] = directory
            for child in sorted(path.iterdir()):
                tree(child, base)
        elif path.is_file():
            files[name] = (tarfile.REGTYPE, path.read_bytes(), path.stat().st_mode & 0o777)

    for root in roots:
        for name in TREES:
            tree(root / name, root)
    if files['usr/lib/systemd/system/default.target'][:2] != (tarfile.SYMTYPE, 'graphical.target'):
        raise ValueError('expected the Debian default.target alias')
    for name in (INIT, 'usr/bin/systemctl', 'usr/bin/mount', 'usr/bin/umount', 'usr/bin/dash',
                 'usr/lib/systemd/system/graphical.target', 'usr/lib/systemd/system-generators'):
        if name not in files:
            raise ValueError(f'incomplete Debian package tree: {name}')
    for name in ('', 'etc/dbus-1/system.d', 'dev', 'proc', 'run/systemd', 'sys', 'tmp', 'root',
                 'var/tmp', 'var/log', 'var/lib/systemd', 'var/cache', 'home', 'boot', 'srv',
                 'opt', 'mnt', 'media'):
        files[name] = directory
    for name, target in LINKS.items():
        files[name] = (tarfile.SYMTYPE, target, 0o777)
    for name, data in configuration(private_run).items():
        files[name] = (tarfile.REGTYPE, data, 0o644)
    for name in list(files):
        for parent in Path(name).parents:
            if str(parent) != '.':
                files.setdefault(str(parent), directory)
    stream = io.BytesIO()
    with tarfile.open(fileobj=stream, mode='w', format=tarfile.USTAR_FORMAT) as archive:
        for name, (kind, data, mode) in sorted(files.items()):
            member = tarfile.TarInfo('./' + name)
            member.type, member.mode = kind, mode
            if kind == tarfile.SYMTYPE:
                member.linkname = data
            if kind == tarfile.REGTYPE:
                member.size = len(data)
            archive.addfile(member, io.BytesIO(data) if kind == tarfile.REGTYPE else None)
    return stream.getvalue()


def check_default(output, missing, private_run=False):
    # Only the private /run control reaches journald's file allocation.
    if output is None:
        return {47} if private_run else set()
    extra = set()
    check_teardown(output)
    for failure in ('206/OOM_ADJUST', 'Failed to drain libmount events', 'Mount process finished, but there is no mount'):
        if failure in output:
            raise ValueError(failure)
    failed = set(re.findall(r'Job \d+ (\S+)/start finished, result=(?!done\b)', output))
    print('failed start jobs', sorted(failed), flush=True)
    if private_run:
        if '243/CREDENTIALS' in output:
            raise ValueError('credential preparation failed despite private /run')
        for unit in TMPFILES:
            ordered(output, (r'Job \d+ run-private\.service/start finished, result=done',
                             rf'Job \d+ {re.escape(unit)}/start finished, result=done'))
        if '228/SECCOMP' in output:
            raise ValueError('journald failed to install syscall filters')
        journal = r'systemd-journald\.service: '
        notify = journal + r'Got notification message from PID '
        if not re.search(notify + r'\d+: READY=1', output):
            error = re.search(notify + r'(\d+): ERRNO=38\b', output)
            if not error or 47 not in missing:
                raise ValueError('expected journald readiness or the fallocate failure')
            ordered(output[error.start():], (
                notify + error[1] + r': EXIT_STATUS=1\b',
                journal + r'Main process exited, code=exited, status=1/FAILURE'))
            extra.add(47)
    if failed - KNOWN_FAILURES:
        raise ValueError(failed - KNOWN_FAILURES)
    ordered(output, (r'tmp\.mount: Changed dead -> mounted',
                     r'Job \d+ run-lock\.mount/start finished, result=done',
                     r'Job \d+ sysinit\.target/start finished, result=done',
                     r'Job \d+ basic\.target/start finished, result=done',
                     r'Job \d+ multi-user\.target/start finished, result=done',
                     r'Job \d+ graphical\.target/start finished, result=done',
                     r'Job \d+ accept\.service/start finished, result=done',
                     r'Startup finished in ', r'Powering off: unit accept\.service succeeded',
                     r'Job \d+ final\.target/start finished, result=done',
                     r'Job \d+ poweroff\.target/start finished, result=done',
                     r'Shutting down\.', r'All filesystems unmounted\.', r'Powering off\.'))
    ordered(output, (r'dbus\.service: Got notification message from PID \d+: READY=1',
                     r'Job \d+ dbus\.service/start finished, result=done',
                     r'Powering off: unit accept\.service succeeded',
                     r'dbus\.service: Got notification message from PID \d+: STOPPING=1',
                     r'dbus\.service: Main process exited, code=exited, status=0/SUCCESS',
                     r'Job \d+ dbus\.service/stop finished, result=done'))
    for mount in ('tmp', 'run-lock'):
        ordered(output, (rf'{mount}\.mount: Executing: /usr/bin/umount ',
                         rf'Job \d+ {mount}\.mount/stop finished, result=done'))
    return extra


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument('--private-run', action='store_true',
                        help='compare credential setup under a private /run inside the Guest')
    parser.add_argument('runner', type=Path)
    parser.add_argument('root', type=Path)
    parser.add_argument('overlay', type=Path)
    parser.add_argument('images', nargs='+', type=Path)
    args = parser.parse_args()
    archive = userspace((args.root, args.overlay), args.private_run)
    for image in args.images:
        ram = bundle(image, archive, ['/' + INIT, '--system', '--log-level=debug'], b'', ENVIRONMENT)
        verify = bundle(image, archive, ['/bin/dash', '-ec', 'read x </tmp/accepted; test "$x" = active'],
                        b'', ENVIRONMENT)
        for console in (True, False):
            with tempfile.TemporaryDirectory() as folder:
                _, stats = launch(args.runner, Path(folder), ram, pid1=True, console=console,
                                  poweroff=True, manager=True, shutdown=True,
                                  boot_check=lambda out, missing: check_default(out, missing, args.private_run))
                launch(args.runner, Path(folder), verify)
                print('private-run verified' if args.private_run else 'default verified', image, console, *stats, flush=True)


if __name__ == '__main__':
    main()
