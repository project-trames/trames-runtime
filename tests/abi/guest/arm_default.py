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
    'ldconfig.service',
    'systemd-logind.service',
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
            'run-lock.mount', 'tmp.mount', 'dbus.service', 'systemd-initctl.socket',
            'systemd-random-seed.service')
TMPFILES = ('systemd-tmpfiles-setup-dev-early.service', 'systemd-tmpfiles-setup-dev.service',
            'systemd-tmpfiles-setup.service')


JOURNAL = ('systemd-journald.service', 'systemd-journal-flush.service')


def configuration(private_run, state=False, cache=False):
    config = dict(CONFIG)
    units = REQUIRED + TMPFILES + JOURNAL + (('run-private.service',) if private_run else ())
    if state:
        units += ('systemd-logind.service',)
    if cache:
        units += ('ldconfig.service',)
    config['etc/accept'] = b''.join(b'systemctl is-active --quiet ' + unit.encode() + b'\n'
                                    for unit in units) + b'test -p /run/initctl\necho active >/tmp/accepted\n'
    if state:
        config['etc/accept'] = config['etc/accept'].replace(b'/tmp/accepted', b'/var/lib/accepted')
    if cache:
        config['etc/accept'] = b"""test -d /var/cache/private
test -d /var/log/private
test -L /var/log/README
test -s /etc/ld.so.cache
cache=$(/sbin/ldconfig -p)
case "$cache" in
    *libc.so.6*' => '*libc.so.6*) ;;
    *) exit 1 ;;
esac
""" + config['etc/accept']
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


def userspace(roots, private_run=False, state=False, ldconfig=None, *, amd64=False):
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

    trees, links = TREES, dict(LINKS)
    if amd64:
        trees = [name.replace('aarch64-linux-gnu', 'x86_64-linux-gnu') for name in TREES]
        trees.append('usr/lib64')
        del links['usr/lib/ld-linux-aarch64.so.1']
        links['lib64'] = 'usr/lib64'
    for root in roots:
        for name in trees:
            tree(root / name, root)
    if files['usr/lib/systemd/system/default.target'][:2] != (tarfile.SYMTYPE, 'graphical.target'):
        raise ValueError('expected the Debian default.target alias')
    for name in (INIT, 'usr/bin/systemctl', 'usr/bin/mount', 'usr/bin/umount', 'usr/bin/dash',
                 'usr/lib/systemd/system/graphical.target', 'usr/lib/systemd/system-generators'):
        if name not in files:
            raise ValueError(f'incomplete Debian package tree: {name}')
    for name in ('', 'etc/dbus-1/system.d', 'dev', 'proc', 'run/systemd', 'sys', 'tmp', 'root',
                 'var/tmp', 'var/log', 'var/lib' if state else 'var/lib/systemd', 'var/cache', 'home', 'boot', 'srv',
                 'opt', 'mnt', 'media'):
        files[name] = directory
    for name, target in links.items():
        files[name] = (tarfile.SYMTYPE, target, 0o777)
    if state:
        files['etc/systemd/system/local-fs.target.wants/tmp.mount'] = (
            tarfile.SYMTYPE, '/usr/lib/systemd/system/tmp.mount', 0o777)
    if ldconfig:
        files['var/spool'] = directory
        files['usr/sbin/ldconfig'] = (tarfile.REGTYPE, ldconfig.read_bytes(), 0o755)
    for name, data in configuration(private_run, state, bool(ldconfig)).items():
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


def check_default(output, private_run=False, state=False, cache=False, *, persistent_root=False):
    check_teardown(output)
    for failure in ('226/NAMESPACE', '206/OOM_ADJUST', 'Failed to drain libmount events', 'Mount process finished, but there is no mount'):
        if failure in output:
            raise ValueError(failure)
    failed = set(re.findall(r'Job \d+ (\S+)/start finished, result=(?!done\b)', output))
    print('failed start jobs', sorted(failed), flush=True)
    ordered(output, (r'systemd-initctl\.socket: Changed dead -> listening',
                     r'Job \d+ systemd-initctl\.socket/start finished, result=done'))
    seed = r'systemd-random-seed\.service: '
    ordered(output, (seed + r'Main process exited, code=exited, status=0/SUCCESS',
                     seed + r'Changed start -> exited',
                     r'Job \d+ systemd-random-seed\.service/start finished, result=done'))
    if state:
        login = r'systemd-logind\.service: '
        ordered(output, (login + r'Changed start -> running',
                         r'Job \d+ systemd-logind\.service/start finished, result=done',
                         login + r'Main process exited, code=exited, status=0/SUCCESS',
                         r'Job \d+ systemd-logind\.service/stop finished, result=done'))
        if 'systemd-logind.service' in failed:
            raise ValueError('logind failed with writable state')
        ordered(output, (r'tmp\.mount: Changed dead -> mounting',
                         r'Job \d+ tmp\.mount/start finished, result=done',
                         r'Job \d+ sysinit\.target/start finished, result=done'))
        ordered(output, (seed + r'Changed exited -> stop',
                         seed + r'Control process exited, code=exited, status=0/SUCCESS',
                         seed + r'Changed stop -> dead',
                         r'Job \d+ systemd-random-seed\.service/stop finished, result=done'))
        if not persistent_root:
            ordered(output, (r'Job \d+ systemd-random-seed\.service/stop finished, result=done',
                             r'var-lib\.mount: Executing: /usr/bin/umount /var/lib ',
                             r'Job \d+ var-lib\.mount/stop finished, result=done'))
        # PID 1 prefixes its own cgroup diagnostics with the unit name.
        # Keep seed I/O failures fatal even when a process returns success.
        errors = re.findall(seed + r'(Failed[^\n]*)', output)
        if persistent_root:
            errors = [msg for msg in errors if not msg.startswith((
                'Failed to get cgroup ID of cgroup ',
                'Failed to remove cgroup control inotify watch ',
                'Failed to remove cgroup memory inotify watch ',
                "Failed to set 'memory.",
            ))]
        if errors or re.search(seed + r'Changed \S+ -> failed\b', output):
            raise ValueError('seed service failed')
    if '243/CREDENTIALS' in output:
        raise ValueError('credential preparation failed')
    if private_run:
        for unit in TMPFILES:
            ordered(output, (r'Job \d+ run-private\.service/start finished, result=done',
                             rf'Job \d+ {re.escape(unit)}/start finished, result=done'))
    if '228/SECCOMP' in output:
        raise ValueError('journald failed to install syscall filters')
    if failed.intersection((*TMPFILES, *JOURNAL)):
        raise ValueError('required service failed before or after readiness')
    journal = r'systemd-journald\.service: '
    ordered(output, (
        journal + r'Got notification message from PID \d+: READY=1\b',
        journal + r'Changed start -> running',
        r'Job \d+ systemd-journald\.service/start finished, result=done',
        r'systemd-journal-flush\.service: Main process exited, code=exited, status=0/SUCCESS',
        r'Job \d+ systemd-journal-flush\.service/start finished, result=done'))
    if cache:
        if failed:
            raise ValueError(failed)
        for unit in TMPFILES:
            ordered(output, (re.escape(unit) + r': Main process exited, code=exited, status=0/SUCCESS',
                             rf'Job \d+ {re.escape(unit)}/start finished, result=done'))
        # Only the read-only archive fixture overlays these directories.
        if not persistent_root:
            for mount in ('var-log', 'var-cache', 'var-spool', 'var-tmp', 'root'):
                ordered(output, (rf'Job \d+ {mount}\.mount/stop finished, result=done',))
        ordered(output, (r'ldconfig\.service: About to execute: /sbin/ldconfig -X',
                         r'ldconfig\.service: Main process exited, code=exited, status=0/SUCCESS',
                         r'Job \d+ ldconfig\.service/start finished, result=done',
                         r'Job \d+ sysinit\.target/start finished, result=done'))
    if failed - KNOWN_FAILURES:
        raise ValueError(failed - KNOWN_FAILURES)
    initial = r'var-lib\.mount' if state else r'tmp\.mount'
    if persistent_root:
        initial = r'(?m)^-\.mount'
    ordered(output, (initial + r': Changed dead -> mounted',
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


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument('--private-run', action='store_true',
                        help='compare credential setup under a private /run inside the Guest')
    parser.add_argument('--state', action='store_true',
                        help='persist /var/lib across two boots and mount tmpfs on /tmp')
    parser.add_argument('--ldconfig', type=Path,
                        help='add Debian libc-bin ldconfig and writable configuration and state mounts')
    parser.add_argument('runner', type=Path)
    parser.add_argument('root', type=Path)
    parser.add_argument('overlay', type=Path)
    parser.add_argument('images', nargs='+', type=Path)
    args = parser.parse_args()
    if args.ldconfig and not args.state:
        parser.error('--ldconfig requires --state for writable system state')
    archive = userspace((args.root, args.overlay), args.private_run, args.state, args.ldconfig)
    argv = ['/' + INIT, '--system', '--log-level=debug']
    if args.ldconfig:
        # Keep the archive read-only. Prepare a new writable configuration
        # tree using ordinary userspace mounts, just as an initramfs can.
        argv = ['/bin/dash', '-ec', """/bin/mount -n -t tmpfs tmpfs /mnt
/bin/cp -R -P /etc/. /mnt/
/bin/mount -n --move /mnt /etc
/bin/mount -n -t tmpfs -o mode=0700 tmpfs /root
for dir in /var/log /var/cache /var/spool /var/tmp; do
    /bin/mount -n -t tmpfs -o mode=0755 tmpfs "$dir"
done
exec "$@"
""", 'init', *argv]
    mount = '/var/lib' if args.state else None
    for image in args.images:
        ram = bundle(image, archive, argv, b'', ENVIRONMENT,
                     store_mount=mount)
        for console in (True, False):
            with tempfile.TemporaryDirectory() as folder:
                for cycle in range(2 if args.state else 1):
                    _, stats = launch(args.runner, Path(folder), ram, pid1=True, console=console,
                                      poweroff=True, manager=True, shutdown=True,
                                      console_check=lambda out: check_default(out, args.private_run, args.state, bool(args.ldconfig)))
                    script = 'read x </tmp/accepted; test "$x" = active'
                    if args.state:
                        # Verify after cold reopen. Never emit seed bytes or digests.
                        script = """cd /var/lib
read x <accepted
test "$x" = active
rm accepted
file=systemd/random-seed
test -s "$file"
test "$(stat -c %a "$file")" = 600
digest=$(sha256sum "$file")
"""
                        if cycle:
                            script += 'read prior <digest; test "$digest" != "$prior"\n'
                        else:
                            script += 'echo "$digest" >digest\n'
                    verify = bundle(image, archive, ['/bin/dash', '-ec', script], b'', ENVIRONMENT,
                                    store_mount=mount)
                    launch(args.runner, Path(folder), verify)
                    group = 'private-run' if args.private_run else 'default'
                    print(group, 'verified', image, console, cycle, *stats, flush=True)


if __name__ == '__main__':
    main()
