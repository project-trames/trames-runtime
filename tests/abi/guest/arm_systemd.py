#!/usr/bin/env python3
# SPDX-License-Identifier: GPL-3.0-or-later
"""Boot the Debian arm64 systemd binaries with the distribution's own dynamic libraries."""
import argparse
import os
import signal
from pathlib import Path
import re
import struct
import subprocess
import tempfile

from arm_alpine import bundle, ENV, MIB
from arm_debian import LD, LIB, userspace

INIT = 'usr/lib/systemd/systemd'
LIBS = (LD, 'libc.so.6', 'libm.so.6', 'libapparmor.so.1', 'libaudit.so.1',
        'libcap-ng.so.0', 'libcap.so.2', 'libselinux.so.1', 'libpcre2-8.so.0',
        'libacl.so.1', 'libblkid.so.1', 'libcrypt.so.1', 'libmount.so.1', 'libcrypto.so.3',
        'libpam.so.0', 'libseccomp.so.2', 'libz.so.1', 'libzstd.so.1',
        'systemd/libsystemd-core-257.so', 'systemd/libsystemd-shared-257.so')
PROGRAMS = ('systemctl', 'systemd-analyze', 'true', 'dash')
DIRECTORIES = (LIB + '/systemd', 'usr/lib/systemd', 'usr/lib/systemd/system',
               'etc/systemd', 'etc/systemd/system', 'proc', 'sys', 'run', 'run/systemd', 'var', 'var/log')
ENVIRONMENT = {**ENV, 'SYSTEMD_LOG_TARGET': 'console', 'SYSTEMD_COLORS': '0',
               'SYSTEMD_PAGER': 'cat', 'LC_ALL': 'C'}


UNIT = 'etc/systemd/system/trames.service'
SERVICE = b'[Unit]\nDefaultDependencies=no\n[Service]\nType=oneshot\nExecStart=/bin/true\n'
# Disable systemd variable substitution. The child checks its own placement
# after the executor's execve, then replaces itself with Debian's /bin/true.
PLACEMENT = SERVICE.replace(b'/bin/true', (
    b":/bin/dash -ec 'read -r group </proc/self/cgroup; "
    b"test \"$group\" = 0::/system.slice/trames.service; exec /bin/true'"
))
# PID 1 calls reboot(POWER_OFF) only after successful service completion.
# The readback on a fresh boot independently proves the unit ran in its cgroup.
POWER_OFF = PLACEMENT.replace(b'[Service]', b'SuccessAction=poweroff-immediate\n[Service]').replace(
    b'exec /bin/true', b'echo "$group" >/tmp/placed; exec /bin/true')
# Start the normal oneshot first. A Type=simple client survives startup
# and lets PID 1 return to its event loop before opening the private bus.
CLIENT = b"""[Unit]
DefaultDependencies=no
After=trames.service
SuccessAction=poweroff-immediate
[Service]
Type=simple
ExecStart=/bin/dash -e /etc/manage
"""
DEMO = b"""[Unit]
DefaultDependencies=no
[Service]
Type=oneshot
RemainAfterExit=yes
ExecStart=/bin/dash -ec "echo start >>/tmp/actions"
ExecReload=/bin/dash -ec "echo reload >>/tmp/actions"
ExecStop=/bin/dash -ec "echo stop >>/tmp/actions"
"""
MANAGE = b"""/bin/sleep 0.1
read -r group </proc/self/cgroup
test "$group" = 0::/system.slice/client.service
echo "$group" >/tmp/actions
systemctl is-system-running --quiet
test "$(systemctl show -p ActiveState --value trames.service)" = inactive
systemctl start demo.service
systemctl is-active --quiet demo.service
systemctl reload demo.service
systemctl restart demo.service
systemctl is-active --quiet demo.service
systemctl stop demo.service
if systemctl is-active --quiet demo.service; then exit 2; else test "$?" = 3; fi
if systemctl start fail.service; then exit 3; else test "$?" = 1; fi
systemctl is-failed --quiet fail.service
test "$(systemctl show -p Result --value fail.service)" = exit-code
systemctl reset-failed fail.service
test "$(systemctl show -p ActiveState --value fail.service)" = inactive
echo '[Unit]
DefaultDependencies=no
[Service]
Type=notify
RemainAfterExit=yes
ExecStart=/bin/systemd-notify --ready --status=available
ExecStartPost=/bin/dash -ec "echo fresh >>/tmp/actions"' >/run/systemd/system/fresh.service
systemctl daemon-reload
systemctl start fresh.service
test "$(systemctl show -p StatusText --value fresh.service)" = available
systemctl is-active --quiet fresh.service
systemctl stop fresh.service
systemctl is-system-running --quiet
echo done >>/tmp/actions
"""
ACTIONS = b"0::/system.slice/client.service\nstart\nreload\nstop\nstart\nstop\nfresh\ndone\n"


def check_manager(output):
    # A short-lived systemctl may close after receiving its reply and
    # before a later unit-change broadcast. Count these separately from
    # job failures and require every action and its persistent effect.
    resets = re.findall(r'Failed to send unit change signal for .*: Connection reset by peer', output)
    print('unit change signal resets', len(resets), flush=True)
    if ("Can't determine if process" in output or 'Freezing execution.' in output
            or re.search(r'(client|demo|fresh|trames)\.service: Failed with result', output)):
        raise ValueError('PID 1 lost the client or failed a managed action')
    sender = re.findall(r'fresh\.service: Forked /bin/systemd-notify as (\d+)', output)
    if (len(sender) != 1 or f'Received barrier notification message from PID {sender[0]}.' not in output
            or f'fresh.service: Got notification message from PID {sender[0]}: READY=1, STATUS=available' not in output):
        raise ValueError('missing status or barrier from the notification process')
    offset = 0
    for pattern in (r'trames\.service: Job \d+ trames\.service/start finished, result=done',
                    r'client\.service: Changed dead -> running',
                    r'Startup finished in ',
                    r'Accepting direct incoming connection from \d+ \(systemctl\)',
                    r'member=StartUnit ', r'demo\.service: Job \d+ demo\.service/start finished, result=done',
                    r'member=ReloadUnit ', r'demo\.service: Job \d+ demo\.service/reload finished, result=done',
                    r'member=RestartUnit ', r'demo\.service: Job \d+ demo\.service/restart finished, result=done',
                    r'member=StopUnit ', r'demo\.service: Job \d+ demo\.service/stop finished, result=done',
                    r'fail\.service: Job \d+ fail\.service/start finished, result=failed',
                    r'member=ResetFailedUnit ', r'member=Reload ', r'Reloading finished in ',
                    r'fresh\.service: Got notification message from PID \d+: READY=1, STATUS=available',
                    r'fresh\.service: Job \d+ fresh\.service/start finished, result=done',
                    r'fresh\.service: Job \d+ fresh\.service/stop finished, result=done',
                    r'client\.service: Main process exited, code=exited, status=0/SUCCESS',
                    r'Powering off immediately: unit client\.service succeeded'):
        match = re.search(pattern, output[offset:])
        if not match:
            raise ValueError(f'missing or out of order: {pattern}')
        offset += match.end()


CASES = (
    ('init-version', ['/bin/dash', '-c', '/usr/lib/systemd/systemd --version; exit $?'], None),
    ('ctl-version', ['/bin/systemctl', '--version'], None),
    ('analyze-version', ['/bin/systemd-analyze', '--version'], None),
    ('units', ['/bin/systemctl', '--root=/', 'list-unit-files', '--no-pager', '--no-legend'],
     b'trames.service static -\n'),
    ('enabled', ['/bin/systemctl', '--root=/', 'is-enabled', 'trames.service'], b'static\n'),
    ('verify', ['/bin/systemd-analyze', 'verify', '/' + UNIT], b''),
    ('condition', ['/bin/systemd-analyze', 'condition', 'ConditionPathExists=/bin/true'],
     b'test.service: ConditionPathExists=/bin/true succeeded.\nConditions succeeded.\n'),
    ('compare', ['/bin/systemd-analyze', 'compare-versions', '257', 'gt', '255'], b''),
)


def volume(root, unit=SERVICE, keys=None, sysctl=None, propagation=None, tmpfile=None, manager=False):
    extra = {}
    directories = DIRECTORIES
    programs = PROGRAMS
    if manager:
        programs += ('sleep', 'false', 'cat', 'systemd-notify')
        unit = SERVICE.replace(b'[Unit]', b'[Unit]\nWants=client.service')
        extra = {
            'etc/systemd/system/client.service': CLIENT,
            'etc/systemd/system/demo.service': DEMO,
            'etc/systemd/system/fail.service': SERVICE.replace(b'true', b'false'),
            'etc/manage': MANAGE,
        }
    if keys:
        unit = unit.replace(b'[Service]', b'[Service]\nKeyringMode=shared')
    if propagation:
        directories += ('probe-a', 'probe-b')
    probe = keys or sysctl or propagation or tmpfile
    if probe:
        case = b'P' if propagation else b'S' if tmpfile else b's'
        unit = unit.replace(b'exec /bin/true', b'exec /bin/probe ' + case)
        extra['usr/bin/probe'] = probe.read_bytes()
    return userspace(root, programs, LIBS, {
        'etc/os-release': b'ID=debian\nVERSION_ID=13\n',
        'etc/passwd': b'root:x:0:0:root:/root:/bin/sh\n',
        'etc/group': b'root:x:0:\n',
        'etc/machine-id': b'd40458e667e24553be822dbf27801e42\n',
        UNIT: unit, **extra,
    }, directories=directories, executables=(INIT, 'usr/lib/systemd/systemd-executor'))


def check_output(output, expected, version):
    if expected is not None:
        if output != expected:
            raise ValueError(output)
    else:
        if (not re.fullmatch(rb'systemd 257 \([^\n]+\)\n[+-][^\n]+\n', output)
                or version is not None and output != version):
            raise ValueError(output)
        version = output
    return version


def native(root):
    # Never start a system manager on the host. Offline queries see a
    # private root, and the two other tools see only their explicit inputs.
    lib = root / LIB
    loader = [lib / LD, '--inhibit-cache', '--library-path', f'{lib}:{lib}/systemd']
    version = None
    with tempfile.TemporaryDirectory() as tmp:
        folder = Path(tmp)
        (folder / UNIT).parent.mkdir(parents=True)
        (folder / UNIT).write_bytes(SERVICE)
        (folder / 'bin').mkdir()
        binary = folder / 'bin/true'
        binary.write_bytes((root / 'usr/bin/true').read_bytes())
        binary.chmod(0o755)
        for name, argv, expected in CASES:
            args = ([root / INIT, '--version'] if name == 'init-version' else
                    [root / 'usr/bin' / Path(argv[0]).name,
                     *[f'--root={tmp}' if a == '--root=/' else a for a in argv[1:]]])
            if name == 'verify':
                args[1:1] = ['--root=' + tmp, '--man=no', '--generators=no']
            result = subprocess.run([*loader, *args], cwd=tmp, env=ENVIRONMENT, timeout=5,
                                    stdout=subprocess.PIPE, stderr=subprocess.STDOUT, check=True)
            version = check_output(result.stdout, expected, version)
            print('native', name, flush=True)
    return version


def check_service(output):
    # The manager remains live after a oneshot exits. A watchdog alone
    # cannot distinguish this from PID 1 freezing on a boot error.
    for failure in ('Failed to read /proc/sys/', 'Failed to read kernel.pid_max',
                    'Failed to read kernel.threads-max', 'Failed to bump fs.',
                    'Failed to read AF_UNIX datagram queue length', 'Failed at setting rlimit 1048576'):
        if failure in output:
            raise ValueError(f'manager sysctl regression: {failure}')
    if 'Failed to use O_TMPFILE' in output:
        raise ValueError('manager failed to create an unnamed file')
    if 'Failed to set up the root directory for shared mount propagation' in output:
        raise ValueError('manager could not share the root mount tree')
    if 'Failed to get cgroup ID' in output:
        raise ValueError('manager could not obtain a cgroup handle')
    if 'Freezing execution.' in output or 'trames.service: Failed with result' in output:
        raise ValueError('manager froze or the service failed')
    offset = 0
    for pattern in (r'Found cgroup2 on /sys/fs/cgroup/, full unified hierarchy',
                    r'trames\.service: Forked /bin/dash as [0-9]+ \(via CLONE_INTO_CGROUP\)',
                    r'trames\.service: Main process exited, code=exited, status=0/SUCCESS',
                    r'trames\.service: Job [0-9]+ trames\.service/start finished, result=done',
                    r'Startup finished in '):
        match = re.search(pattern, output[offset:])
        if not match:
            raise ValueError(f'missing or out of order: {pattern}')
        offset += match.end()


def launch(runner, folder, ram, pid1=False, console=False, service=False, poweroff=False, manager=False):
    path = folder / 'launch.ram'
    path.write_bytes(ram)
    # The tty runner streams the guest console to stdout and writes its
    # machine report to stderr. Piped EOF keeps the automated watchdog.
    mode = '--tty-store' if console else '--store'
    proc = subprocess.run([runner, path, mode, folder / 'disk', '8388608'],
                          input=b'' if console else None,
                          capture_output=True, timeout=8,
                          env={**os.environ, 'TRAMES_GUEST_TIMEOUT_REPORT': '1'})
    if console:
        output = proc.stdout.decode(errors='replace')
        print(output, end='', flush=True)
        if service:
            if proc.returncode != -signal.SIGALRM:
                raise ValueError(f'PID 1 exited early: {proc.returncode}, {proc.stderr[:512]}')
            check_service(output)
            print('service placement and exit verified', flush=True)
            return
        if proc.returncode == -signal.SIGALRM:
            raise TimeoutError('Guest console watchdog')
    elif proc.returncode == 128 + signal.SIGALRM and len(proc.stderr) == 4160:
        report = proc.stderr
        missing = [i for i in range(512) if report[i // 8] & (1 << (i % 8))]
        n = min(4092, struct.unpack_from('<I', report, 64)[0])
        text = report[68:68+n].decode(errors='replace')
        raise TimeoutError(f'Guest watchdog, ENOSYS {missing}\n{text}')
    if proc.returncode:
        raise ValueError((proc.returncode, proc.stderr[:512]))
    out = (proc.stderr if console else proc.stdout).decode()
    if pid1:
        print(out, flush=True)
    status, calls, faults, stack, ns = [int(v, 0) for v in
                                       re.search(r'^RESULT (.*)$', out, re.M)[1].split()]
    data = bytes.fromhex(re.search(r'^OUTPUT (.*)$', out, re.M)[1])
    missing = set(map(int, re.search(r'^ENOSYS(.*)$', out, re.M)[1].split()))
    if 'CHILD_FAULT ' in out:
        raise ValueError(out)
    if poweroff:
        if manager and console:
            check_manager(output)
        elif console:
            check_service(output)
            if 'Powering off immediately: unit trames.service succeeded' not in output:
                raise ValueError('missing systemd poweroff action')
        if not re.search(r'^POWER 1 0 $', out, re.M) or data:
            raise ValueError(out)
    if (status != (0x4d350101 if poweroff else 0x4d350000) or 'FAULT 0 0 0\n' not in out or not 0 < stack < 65536
            or missing - ({167, 220, 280} if manager else {280} if poweroff else set())):
        raise ValueError((out, data))
    return data, (calls, faults, stack, ns)


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument('--native', action='store_true')
    probe = parser.add_mutually_exclusive_group()
    probe.add_argument('--tmpfile', type=Path, help='create and publish an unnamed file on /run')
    probe.add_argument('--propagation', type=Path, help='verify shared root from inside the service')
    probe.add_argument('--sysctl', type=Path, help='check manager policy in the service')
    probe.add_argument('--keys', type=Path, help='probe the shared session in the service')
    boot = parser.add_mutually_exclusive_group()
    boot.add_argument('--poweroff', action='store_true', help='verify successful unit shutdown and readback')
    boot.add_argument('--service', action='store_true', help='verify PID 1 launched the oneshot in its cgroup')
    boot.add_argument('--manager', action='store_true', help='manage services over the live PID 1 private bus')
    boot.add_argument('--pid1-console', action='store_true', help='boot PID 1 with a piped guest console')
    boot.add_argument('--pid1', action='store_true', help='diagnose the early manager boot separately')
    parser.add_argument('runner', type=Path)
    parser.add_argument('root', type=Path)
    parser.add_argument('images', nargs='+', type=Path)
    args = parser.parse_args()
    if (args.propagation or args.tmpfile) and not (args.service or args.poweroff):
        parser.error('mount and tmpfile probes require --service or --poweroff')
    if args.manager and (args.keys or args.sysctl):
        parser.error('manager mode uses its own service set')
    archive = volume(args.root, POWER_OFF if args.poweroff else PLACEMENT if args.service else SERVICE,
                     args.keys, args.sysctl, args.propagation, args.tmpfile, args.manager)
    if len(archive) <= 10 * MIB:
        raise ValueError('fixture did not exercise the large archive slot')
    version = native(args.root.resolve()) if args.native else None
    print('archive', len(archive), flush=True)
    for image in args.images:
        print(image, flush=True)
        if args.pid1 or args.pid1_console or args.service or args.poweroff or args.manager:
            argv = ['/' + INIT, '--system', '--unit=trames.service', '--log-level=debug']
            for console in ((False, True) if args.poweroff or args.manager else (args.pid1_console or args.service,)):
                with tempfile.TemporaryDirectory() as tmp:
                    folder = Path(tmp)
                    ram = bundle(image, archive, argv, b'', ENVIRONMENT)
                    result = launch(args.runner, folder, ram, pid1=True, console=console,
                                    service=args.service, poweroff=args.poweroff or args.manager, manager=args.manager)
                    if args.manager:
                        name = 'tty' if console else 'headless'
                        print(name + '-manager', *result[1], flush=True)
                        read = ['/bin/cat', '/tmp/actions']
                        data, stats = launch(args.runner, folder, bundle(image, archive, read, b'', ENVIRONMENT))
                        if data != ACTIONS:
                            raise ValueError(data)
                        print(name + '-actions', *stats, flush=True)
                    elif args.poweroff:
                        name = 'tty' if console else 'headless'
                        print(name + '-poweroff', *result[1], flush=True)
                        read = ['/bin/dash', '-ec', 'read -r group </tmp/placed; echo "$group"']
                        data, stats = launch(args.runner, folder, bundle(image, archive, read, b'', ENVIRONMENT))
                        if data != b'0::/system.slice/trames.service\n':
                            raise ValueError(data)
                        print(name + '-readback', *stats, flush=True)
            continue
        for name, argv, expected in CASES:
            with tempfile.TemporaryDirectory() as tmp:
                ram = bundle(image, archive, argv, b'', ENVIRONMENT)
                output, result = launch(args.runner, Path(tmp), ram)
                version = check_output(output, expected, version)
                print(name, *result, flush=True)


if __name__ == '__main__':
    main()
