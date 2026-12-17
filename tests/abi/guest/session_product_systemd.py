#!/usr/bin/env python3
# SPDX-License-Identifier: GPL-3.0-or-later
"""Build a Debian service fixture or exercise a stopped, dedicated desktop instance."""
import argparse
import io
import os
from pathlib import Path
import re
import subprocess
import tarfile


def fixture(root, output, amd64):
    """Use the real PID 1, bus, shell and shutdown units from session_systemd.py."""
    import arm_systemd as sd
    data = sd.volume(root, manager=True, system_bus=True, shutdown=True, amd64=amd64)
    accounts = {'./etc/passwd': b'tester:x:1000:1000:Tester:/tmp:/bin/sh\n',
                './etc/group': b'tester:x:1000:\n'}
    with tarfile.open(fileobj=io.BytesIO(data)) as src, tarfile.open(output, 'w:gz', compresslevel=2) as out:
        for f in src:
            if (f.name.startswith('./etc/systemd/system/') and
                    f.name.split('/')[-1] not in ['dbus.service', 'dbus.socket']):
                continue
            if f.name in ('./etc/manage', './usr/bin/observer'):
                continue
            if f.name in accounts:
                content = src.extractfile(f).read() + accounts[f.name]
                f.size = len(content)
                out.addfile(f, io.BytesIO(content))
                continue
            out.addfile(f, src.extractfile(f) if f.isfile() else None)

        def put(n, b):
            item = tarfile.TarInfo('./' + n)
            item.mode = 0o644
            item.size = len(b)
            out.addfile(item, io.BytesIO(b))

        # The desktop requests a halt. The standalone sd-bus suite
        # previously needed only the poweroff units.
        lib = 'usr/lib/x86_64-linux-gnu' if amd64 else sd.LIB
        for path in ('usr/lib/systemd/system/halt.target',
                     'usr/lib/systemd/system/systemd-halt.service',
                     lib + '/libsystemd.so.0'):
            put(path, (root / path).read_bytes())
        home = tarfile.TarInfo('./root')
        home.mode = 0o700
        home.type = tarfile.DIRTYPE
        out.addfile(home)
        put('etc/systemd/system/multi-user.target', b'''[Unit]
DefaultDependencies=no
Requires=dbus.socket verify.service
After=dbus.socket verify.service
Before=shutdown.target
Conflicts=shutdown.target
''')
        put('etc/systemd/system/verify.service', b'''[Unit]
DefaultDependencies=no
Before=shutdown.target
Conflicts=shutdown.target
[Service]
Type=oneshot
RemainAfterExit=yes
ExecStart=/bin/sh -ec "echo start >>/root/actions"
ExecReload=/bin/sh -ec "echo reload >>/root/actions"
ExecStop=/bin/sh -ec "echo stop >>/root/actions"
''')


def test(runner, name, cpus, memory, login):
    cli = str(runner.resolve())
    env = [cli, 'env']
    live = env + ['exec', name, '-T'] if os.name == 'nt' else [cli, '-e', name, 'exec']
    guest = ['--kernel', 'guest', '--offline', '--cpus', str(cpus), '--memory-mib', str(memory)]

    def run(args):
        p = subprocess.run(args, input=b'', capture_output=True, timeout=150)
        if p.returncode:
            raise RuntimeError((args, p.returncode, p.stdout[-512:], p.stderr[-512:]))
        return p.stdout

    def shell(script):
        return run(live + ['--', '/bin/sh', '-ec', script])

    def verify():
        shell('test -z "${NOTIFY_SOCKET+x}"; test -z "${container+x}"; '
              'systemctl is-active --quiet multi-user.target; systemctl is-active --quiet verify')
        reply = shell('dbus-send --system --print-reply --dest=org.freedesktop.DBus '
                      '/org/freedesktop/DBus org.freedesktop.DBus.ListNames')
        if b'org.freedesktop.DBus' not in reply:
            raise RuntimeError(('bus', reply[-512:]))
        print('passed readiness, unit state, exec environment and system bus', flush=True)

    run(env + ['start', name] + guest)
    try:
        if login:
            shell('test "$USER:$HOME:$PWD" = tester:/tmp:/tmp; '
                  'test -z "${NOTIFY_SOCKET+x}"; test -z "${container+x}"; '
                  'test ! -r /root/actions')
            for pid, uid in [('self', 1000), ('1', 0)]:
                status = shell('cat /proc/' + pid + '/status')
                for field in (b'Uid', b'Gid'):
                    line = re.search(rb'^' + field + rb':(.*)$', status, re.M)
                    if not line or list(map(int, line[1].split())) != [uid] * 4:
                        raise RuntimeError((pid, field, status[:512]))
            print('passed non-root login, cwd and independent PID 1 identity', flush=True)
            return
        verify()
        before = shell('cat /root/actions')
        if not before.endswith(b'start\n'):
            raise RuntimeError(('startup', before))
        shell('systemctl reload verify; systemctl daemon-reload')
        run(env + ['restart', name] + guest)
        verify()
        after = shell('cat /root/actions')
        if after != before + b'reload\nstop\nstart\n':
            raise RuntimeError(('restart', before, after))
        print('passed reload, ExecStop, durable restart and new ExecStart', flush=True)
    finally:
        run(env + ['stop', name])
    def configure(mode):
        run(env + (['config', 'set', name, 'boot.mode', mode] if os.name == 'nt'
                   else ['configure', name, '--init', mode]))

    configure('shell')
    try:
        hosted = env + ['run', name, '--kernel', 'hosted']
        if os.name == 'nt':
            hosted.append('--no-pty')
        history = run(hosted + ['--', '/bin/cat', '/root/actions'])
        if history != after + b'stop\n':
            raise RuntimeError(('final shutdown', after, history))
        print('passed final ExecStop and Hosted readback', flush=True)
    finally:
        configure('systemd')


if __name__ == '__main__':
    parser = argparse.ArgumentParser(description=__doc__)
    commands = parser.add_subparsers(dest='mode', required=True)
    build = commands.add_parser('fixture')
    build.add_argument('root', type=Path, help='extracted Debian tree from session_systemd.py')
    build.add_argument('--amd64', action='store_true')
    build.add_argument('output', type=Path)
    check = commands.add_parser('test')
    check.add_argument('runner', type=Path)
    check.add_argument('environment')
    check.add_argument('--cpus', type=int, default=4)
    check.add_argument('--memory-mib', type=int, default=1024)
    check.add_argument('--login', action='store_true',
                       help='check an instance configured for tester with cwd /tmp')
    args = parser.parse_args()
    if args.mode == 'fixture':
        fixture(args.root, args.output, args.amd64)
    else:
        test(args.runner, args.environment, args.cpus, args.memory_mib, args.login)
