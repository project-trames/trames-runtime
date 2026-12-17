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
from arm_bus import config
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


TARGET = b"""[Unit]
DefaultDependencies=no
Requires=client.service
After=client.service
"""
OBSERVER = b"""[Unit]
DefaultDependencies=no
Requires=trames.service
After=trames.service
SuccessAction=poweroff-immediate
[Service]
Type=notify
ExecStart=/bin/observer
"""
BLOCKED = b"""[Unit]
DefaultDependencies=no
Requires=fail.service
After=fail.service
[Service]
Type=oneshot
ExecStart=/bin/dash -ec "echo unexpected >>/tmp/actions"
"""


ACTIVATE = b"""[Unit]
DefaultDependencies=no
Requires=dbus.socket
After=dbus.socket
[Service]
Type=oneshot
ExecStart=/bin/dbus-send --system --print-reply --dest=org.freedesktop.DBus /org/freedesktop/DBus org.freedesktop.DBus.ListNames
"""

BUS_SOCKET = b"""[Unit]
DefaultDependencies=no
[Socket]
ListenStream=/run/dbus/system_bus_socket
"""
BUS_SERVICE = b"""[Unit]
DefaultDependencies=no
Requires=dbus.socket
After=dbus.socket
[Service]
Type=notify
ExecStart=/bin/dbus-daemon --nofork --nopidfile --systemd-activation --config-file=/etc/bus.conf
"""


def check_events(events, jobs):
    # Identical ActiveState values can recur when another property changes.
    # Preserve ordering relative to JobRemoved, including both restart phases.
    order, ids = [], {}
    last = None
    for line in events.decode().splitlines():
        if line.startswith('demo '):
            if line != last:
                order.append(line)
            last = line
        elif line.startswith('reload '):
            order.append(line)
        else:
            number, path, unit, result = line.split()
            if (not re.fullmatch('[1-9][0-9]*', number) or number in ids
                    or path != '/org/freedesktop/systemd1/job/' + number):
                raise ValueError(line)
            ids[number] = unit, result
            order.append(unit + ' ' + result)
    expected = [
        'observer.service done', 'client.service done', 'default.target done',
        'demo inactive', 'demo activating', 'demo active', 'demo.service done',
        'demo reloading', 'demo active', 'demo.service done',
        'demo deactivating', 'demo inactive', 'demo activating', 'demo active', 'demo.service done',
        'demo deactivating', 'demo inactive', 'demo.service done',
        'fail.service failed', 'blocked.service dependency', 'reload 1', 'reload 0',
        'fresh.service done', 'fresh.service done', 'finish.service done',
    ]
    if order != expected or jobs is not None and any(jobs.get(k) != v for k, v in ids.items()):
        raise ValueError((events, jobs))
    print('verified events', len(ids), 'jobs', order, flush=True)


def ordered(output, patterns):
    offset = 0
    for pattern in patterns:
        match = re.search(pattern, output[offset:])
        if not match:
            raise ValueError(f'missing or out of order: {pattern}')
        offset += match.end()


def check_observer(output, system_bus):
    if system_bus:
        ordered(output, (r'dbus\.socket: Changed dead -> listening',
                         r'activate\.service: Forked /bin/dbus-send ',
                         r'dbus\.socket: Incoming traffic',
                         r'dbus\.service: Forked /bin/dbus-daemon ',
                         r'dbus\.service: Got notification message from PID \d+: READY=1',
                         r'Successfully connected to system bus\.'))
    sender = r':1\.\d+' if system_bus else 'n/a'
    peers = re.findall(rf'Got message type=method_call sender=({sender}) .*? member=(Subscribe|Unsubscribe) ', output)
    if len(peers) != 2 or peers != [(peers[0][0], 'Subscribe'), (peers[0][0], 'Unsubscribe')]:
        raise ValueError(peers)
    ordered(output, (r'member=Subscribe ',
                     r'observer\.service: Got notification message from PID \d+: READY=1',
                     r'client\.service: Changed dead -> running',
                     r'default\.target: Job \d+ default\.target/start finished, result=done',
                     r'blocked\.service: Job \d+ blocked\.service/start finished, result=dependency',
                     r'client\.service: Main process exited, code=exited, status=0/SUCCESS',
                     r'finish\.service: Job \d+ finish\.service/start finished, result=done',
                     r'member=Unsubscribe ',
                     r'observer\.service: Main process exited, code=exited, status=0/SUCCESS'))
    return {number: (unit, result) for number, unit, result in
            re.findall(r': Job (\d+) ([^/\s]+)/\w+ finished, result=([\w-]+)', output)}


def check_teardown(output):
    if ('Failed to sync filesystems' in output or 'Failed to wait for' in output
            or not re.search(r'umount\.target: Job \d+ umount\.target/start finished, result=done', output)):
        raise ValueError('incomplete shutdown transaction or failed sync')
    # Reaching umount.target alone does not imply successful teardown.
    for failure in ('Failed to parse /proc/self/mountinfo', 'Not all file systems unmounted',
                    'Unable to unmount file systems', 'Failed to remount', 'Failed to unmount',
                    'Cannot finalize remaining file systems'):
        if failure in output:
            raise ValueError(failure)


def check_shutdown(output, *, container=False):
    check_teardown(output)
    if container:
        # The production distributor explicitly sets container=trames.
        # PID 1 leaves final storage sync to the enclosing Session.
        if 'Detected virtualization container-other.' not in output or 'run-console.mount:' in output:
            raise ValueError('unexpected container or leaked staging mount')
        if re.search(r'\.mount: Job \d+ .*?/stop finished, result=(?!done)', output):
            raise ValueError('failed shutdown mount job')
        teardown = (r'Sending SIGTERM to remaining processes', r'Sending SIGKILL to remaining processes',
                    r'All filesystems, swaps, loop devices, MD devices and DM devices detached\.',
                    r'''Notify message sent to '/run/host/notify': "EXIT_STATUS=0\nX_SYSTEMD_SHUTDOWN=poweroff"''',
                    r'Powering off\.')
    else:
        teardown = (r'Syncing filesystems and block devices\.',
                    r'Sending SIGTERM to remaining processes', r'Sending SIGKILL to remaining processes',
                    r'Unmounting file systems\.', r"Remounting '/tmp' read-only", r"Unmounting '/tmp'\.",
                    r'All filesystems unmounted\.', r'Syncing filesystems and block devices\.', r'Powering off\.')
    ordered(output, (r'Powering off: unit observer\.service succeeded',
                     r'trames\.service: Job \d+ trames\.service/stop finished, result=done',
                     r'dbus\.service: Got notification message from PID \d+: STOPPING=1',
                     r'dbus\.service: Main process exited, code=exited, status=0/SUCCESS',
                     r'dbus\.service: Job \d+ dbus\.service/stop finished, result=done',
                     r'dbus\.socket: Job \d+ dbus\.socket/stop finished, result=done',
                     r'shutdown\.target: Job \d+ shutdown\.target/start finished, result=done',
                     r'final\.target: Job \d+ final\.target/start finished, result=done',
                     r'systemd-poweroff\.service: Job \d+ systemd-poweroff\.service/start finished, result=done',
                     r'poweroff\.target: Job \d+ poweroff\.target/start finished, result=done',
                     r'Shutting down\.', *teardown))


def check_manager(output, observer=False, shutdown=False):
    # A short-lived systemctl may close after receiving its reply and
    # before a later unit-change broadcast. Count these separately from
    # job failures and require every action and its persistent effect.
    closing, resets = False, 0
    for line in output.splitlines():
        if 'Bus private-bus-connection: changing state' in line:
            closing = '-> CLOSING' in line
        if 'Failed to send unit change signal for ' in line:
            if not closing or not line.endswith(': Connection reset by peer'):
                raise ValueError(line)
            resets += 1
    print('unit change signal resets', resets, flush=True)
    if ("Can't determine if process" in output or 'Freezing execution.' in output
            or re.search(r'(client|demo|fresh|trames)\.service: Failed with result', output)):
        raise ValueError('PID 1 lost the client or failed a managed action')
    sender = re.findall(r'fresh\.service: Forked /bin/systemd-notify as (\d+)', output)
    if (len(sender) != 1 or f'Received barrier notification message from PID {sender[0]}.' not in output
            or f'fresh.service: Got notification message from PID {sender[0]}: READY=1, STATUS=available' not in output):
        raise ValueError('missing status or barrier from the notification process')
    power = 'Powering off' if shutdown else 'Powering off immediately'
    ordered(output, (r'trames\.service: Job \d+ trames\.service/start finished, result=done',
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
                    rf'{power}: unit {"observer" if observer else "client"}\.service succeeded'))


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


SHUTDOWN_UNITS = ('poweroff.target', 'shutdown.target', 'umount.target', 'final.target',
                  'systemd-poweroff.service')


def volume(root, unit=SERVICE, keys=None, sysctl=None, propagation=None, tmpfile=None,
           manager=False, observer=None, system_bus=False, shutdown=False, *, amd64=False):
    extra = {}
    directories = tuple(d.replace(LIB, 'usr/lib/x86_64-linux-gnu') for d in DIRECTORIES) if amd64 else DIRECTORIES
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
    if observer:
        unit = SERVICE.replace(b'[Service]', b'[Service]\nRemainAfterExit=yes')
        extra.update({
            'usr/bin/observer': observer.read_bytes(),
            'etc/systemd/system/default.target': TARGET,
            'etc/systemd/system/observer.service': OBSERVER,
            'etc/systemd/system/blocked.service': BLOCKED,
            'etc/systemd/system/finish.service': SERVICE,
            'etc/systemd/system/client.service': CLIENT.replace(
                b'After=trames.service\nSuccessAction=poweroff-immediate',
                b'Requires=observer.service\nAfter=observer.service\nOnSuccess=finish.service'),
            'etc/manage': MANAGE.replace(b'trames.service)" = inactive', b'trames.service)" = active')
                                .replace(b'start fail.service', b'start blocked.service'),
        })
    libs = LIBS + (('libsystemd.so.0',) if observer else ())
    if system_bus:
        libs += ('libdbus-1.so.3', 'libexpat.so.1')
        programs += ('dbus-daemon', 'dbus-send')
        extra.update({
            'etc/systemd/system/dbus.socket': BUS_SOCKET,
            'etc/systemd/system/activate.service': ACTIVATE,
            'etc/systemd/system/dbus.service': BUS_SERVICE,
            'etc/bus.conf': config('systemd:').replace(b'>session<', b'>system<'),
            'etc/systemd/system/observer.service': OBSERVER.replace(
                b'trames.service', b'trames.service activate.service').replace(b'/bin/observer', b'/bin/observer system'),
        })
    executables = (INIT, 'usr/lib/systemd/systemd-executor')
    if shutdown:
        executables += ('usr/lib/systemd/systemd-shutdown',)
        for name in SHUTDOWN_UNITS:
            path = 'usr/lib/systemd/system/' + name
            extra[path] = (root / path).read_bytes()
        extra['etc/systemd/system/observer.service'] = extra['etc/systemd/system/observer.service'].replace(
            b'poweroff-immediate', b'poweroff')
        conflict = b'Before=shutdown.target\nConflicts=shutdown.target\n'
        for name in ('dbus.service', 'dbus.socket'):
            path = 'etc/systemd/system/' + name
            extra[path] = extra[path].replace(b'[Unit]\n', b'[Unit]\n' + conflict)
        unit = unit.replace(b'[Unit]\n', b'[Unit]\n' + conflict + b'After=dbus.service\n')
        unit += b'ExecStop=/bin/dash -ec "echo stopped >>/tmp/actions"\n'
    if keys:
        unit = unit.replace(b'[Service]', b'[Service]\nKeyringMode=shared')
    if propagation:
        directories += ('probe-a', 'probe-b')
    probe = keys or sysctl or propagation or tmpfile
    if probe:
        case = b'P' if propagation else b'S' if tmpfile else b's'
        unit = unit.replace(b'exec /bin/true', b'exec /bin/probe ' + case)
        extra['usr/bin/probe'] = probe.read_bytes()
    return userspace(root, programs, libs, {
        'etc/os-release': b'ID=debian\nVERSION_ID=13\n',
        'etc/passwd': b'root:x:0:0:root:/root:/bin/sh\n',
        'etc/group': b'root:x:0:\n',
        'etc/machine-id': b'd40458e667e24553be822dbf27801e42\n',
        UNIT: unit, **extra,
    }, directories=directories, executables=executables, amd64=amd64)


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


def launch(runner, folder, ram, pid1=False, console=False, service=False, poweroff=False,
           manager=False, observer_jobs=None, system_bus=False, shutdown=False, console_check=None):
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
        if console and console_check is not None:
            console_check(output)
        elif manager and console:
            check_manager(output, observer_jobs is not None, shutdown)
            if shutdown:
                check_shutdown(output)
            if observer_jobs is not None:
                observer_jobs.update(check_observer(output, system_bus))
        elif console:
            check_service(output)
            if 'Powering off immediately: unit trames.service succeeded' not in output:
                raise ValueError('missing systemd poweroff action')
        if not re.search(rf'^POWER 1 {int(shutdown)} $', out, re.M) or data:
            raise ValueError(out)
    allowed = {220, 280} if manager else {280} if poweroff else set()
    if shutdown:
        allowed.add(230)  # mlockall
    if (status != (0x4d350101 if poweroff else 0x4d350000) or 'FAULT 0 0 0\n' not in out or not 0 < stack < 65536
            or missing - allowed):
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
    boot.add_argument('--shutdown', type=Path, help='run the Debian poweroff transaction after bus validation')
    boot.add_argument('--system-bus', type=Path, help='observe the manager through a socket-activated dbus-daemon')
    boot.add_argument('--observe', type=Path, help='observe the default target and manager jobs over sd-bus')
    boot.add_argument('--manager', action='store_true', help='manage services over the live PID 1 private bus')
    boot.add_argument('--pid1-console', action='store_true', help='boot PID 1 with a piped guest console')
    boot.add_argument('--pid1', action='store_true', help='diagnose the early manager boot separately')
    parser.add_argument('runner', type=Path)
    parser.add_argument('root', type=Path)
    parser.add_argument('images', nargs='+', type=Path)
    args = parser.parse_args()
    args.system_bus = args.system_bus or args.shutdown
    observer = args.observe or args.system_bus
    manager = args.manager or bool(observer)
    if (args.propagation or args.tmpfile) and not (args.service or args.poweroff):
        parser.error('mount and tmpfile probes require --service or --poweroff')
    if manager and (args.keys or args.sysctl):
        parser.error('manager mode uses its own service set')
    archive = volume(args.root, POWER_OFF if args.poweroff else PLACEMENT if args.service else SERVICE,
                     args.keys, args.sysctl, args.propagation, args.tmpfile,
                     manager, observer, bool(args.system_bus), bool(args.shutdown))
    if len(archive) <= 10 * MIB:
        raise ValueError('fixture did not exercise the large archive slot')
    version = native(args.root.resolve()) if args.native else None
    print('archive', len(archive), flush=True)
    for image in args.images:
        print(image, flush=True)
        if args.pid1 or args.pid1_console or args.service or args.poweroff or manager:
            argv = ['/' + INIT, '--system', '--unit=trames.service', '--log-level=debug']
            if observer:
                argv.remove('--unit=trames.service')
            for console in ((False, True) if args.poweroff or manager else (args.pid1_console or args.service,)):
                with tempfile.TemporaryDirectory() as tmp:
                    folder = Path(tmp)
                    ram = bundle(image, archive, argv, b'', ENVIRONMENT)
                    jobs = {} if observer and console else None
                    result = launch(args.runner, folder, ram, pid1=True, console=console,
                                    service=args.service, poweroff=args.poweroff or manager, manager=manager,
                                    observer_jobs=jobs, system_bus=bool(args.system_bus),
                                    shutdown=bool(args.shutdown))
                    if manager:
                        name = 'tty' if console else 'headless'
                        print(name + '-manager', *result[1], flush=True)
                        read = ['/bin/cat', '/tmp/actions']
                        data, stats = launch(args.runner, folder, bundle(image, archive, read, b'', ENVIRONMENT))
                        if observer:
                            read = ['/bin/cat', '/tmp/events']
                            events, _ = launch(args.runner, folder, bundle(image, archive, read, b'', ENVIRONMENT))
                            check_events(events, jobs)
                        if data != ACTIONS + (b'stopped\n' if args.shutdown else b''):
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
