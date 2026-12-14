#!/usr/bin/env python3
# SPDX-License-Identifier: GPL-3.0-or-later
"""Run an isolated Debian session bus and independent dbus-send clients."""
import argparse
import os
import re
import select
from pathlib import Path
import subprocess
import tempfile
import uuid

from arm_debian import LD, LIB, userspace
from arm_alpine import ENV, bundle

LIBS = (LD, 'libc.so.6', 'libdbus-1.so.3', 'libapparmor.so.1', 'libexpat.so.1',
        'libselinux.so.1', 'libaudit.so.1', 'libcap-ng.so.0', 'libsystemd.so.0',
        'libpcre2-8.so.0', 'libcap.so.2', 'libm.so.6')


def config(address, uid=0):
    return f"""<busconfig>
  <type>session</type>
  <listen>{address}</listen>
  <auth>EXTERNAL</auth>
  <policy context="default">
    <allow user="{uid}"/>
    <allow own="*"/>
    <allow send_destination="*" eavesdrop="true"/>
    <allow receive_sender="*" eavesdrop="true"/>
  </policy>
</busconfig>
""".encode()


EXPECTED = b'array [ org.freedesktop.DBus :1.0 ] boolean true'


def native(root, folder, address):
    lib = root / LIB
    loader = [lib / LD, '--inhibit-cache', '--library-path', lib]
    config_file = folder / 'bus.conf'
    config_file.write_bytes(config(address, os.getuid()))
    service = [*loader, root / 'usr/bin/dbus-daemon', f'--config-file={config_file}',
               '--nofork', '--nopidfile', '--print-address=1']
    with subprocess.Popen(service, env=ENV, cwd=folder, stdout=subprocess.PIPE,
                          stderr=subprocess.PIPE) as daemon:
        try:
            if not select.select([daemon.stdout], [], [], 3)[0]:
                raise TimeoutError('bus startup')
            endpoint = daemon.stdout.readline().decode().strip()
            if not re.fullmatch(re.escape(address) + ',guid=[0-9a-f]{32}', endpoint):
                raise ValueError(endpoint)
            replies = []
            for method in (['ListNames'], ['NameHasOwner', 'string:org.freedesktop.DBus']):
                client = [*loader, root / 'usr/bin/dbus-send', '--bus=' + endpoint,
                          '--print-reply=literal', '--reply-timeout=1500',
                          '--dest=org.freedesktop.DBus', '/org/freedesktop/DBus',
                          'org.freedesktop.DBus.' + method[0], *method[1:]]
                replies.append(subprocess.check_output(client, cwd=folder, env=ENV, timeout=3))
            if b' '.join(b''.join(replies).split()) != EXPECTED:
                raise ValueError(replies)
        finally:
            daemon.terminate()
            try:
                _, errors = daemon.communicate(timeout=3)
            except subprocess.TimeoutExpired:
                daemon.kill()
                daemon.wait()
                raise
        if daemon.returncode or errors:
            raise ValueError((daemon.returncode, errors))
    print('native', address, EXPECTED, flush=True)


def guest(args, image, folder, address):
    archive = userspace(args.root, ('dbus-daemon', 'dbus-send'), LIBS, {
        'usr/bin/bus-probe': args.probe.read_bytes(),
        'etc/machine-id': b'd40458e667e24553be822dbf27801e42\n',
        'etc/passwd': b'root:x:0:0:root:/root:/bin/sh\n',
        'etc/group': b'root:x:0:\n',
        'etc/bus.conf': config(address),
    })
    path = folder / 'launch.ram'
    path.write_bytes(bundle(image, archive, ['/bin/bus-probe'], b''))
    result = subprocess.run([args.runner, path, '--store', folder / 'disk', '8388608'],
                            capture_output=True, text=True, check=True, timeout=8)
    out = result.stdout
    status, calls, faults, stack, ns = map(lambda v: int(v, 0),
                                           re.search(r'^RESULT (.*)$', out, re.M)[1].split())
    counts = list(map(int, re.search(r'^PROCESS (.*)$', out, re.M)[1].split()))
    missing = set(map(int, re.search(r'^ENOSYS(.*)$', out, re.M)[1].split()))
    output = bytes.fromhex(re.search(r'^OUTPUT (.*)$', out, re.M)[1])
    if (status != 0x4d350000 or 'FAULT 0 0 0\n' not in out or not 0 < stack < 65536
            or counts[:2] != [3, 3] or counts[3] != 3):
        raise ValueError((out, output))
    warnings, replies = [], []
    for line in output.splitlines():
        (warnings if line.startswith(b'dbus-daemon[') else replies).append(line)
    if b' '.join(b' '.join(replies).split()) != EXPECTED:
        raise ValueError(output)
    print(address, calls, faults, stack, ns, 'ENOSYS', sorted(missing), warnings, flush=True)
    allowed = {26, 43, 434, 436}
    known = [b'Failed to set fd limit to 65536: Operation not permitted',
             b'Cannot initialize inotify: Function not implemented']
    if address.startswith('unix:path='):
        allowed.add(53)
        known.append(b'Could not set mode 0777 on socket /tmp/bus')
    if (missing or warnings) and (not args.diagnose or missing - allowed
                                  or any(not line.endswith(tuple(known)) for line in warnings)):
        raise ValueError((missing, warnings))


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument('--native', action='store_true')
    parser.add_argument('--diagnose', action='store_true',
                        help='report the known startup gaps while checking both replies and teardown')
    parser.add_argument('runner', type=Path)
    parser.add_argument('root', type=Path)
    parser.add_argument('probe', type=Path)
    parser.add_argument('images', nargs='+', type=Path)
    args = parser.parse_args()
    for abstract in (True, False):
        if args.native:
            with tempfile.TemporaryDirectory() as directory:
                endpoint = ('unix:abstract=trames-' + uuid.uuid4().hex if abstract
                            else f'unix:path={directory}/bus')
                native(args.root.resolve(), Path(directory), endpoint)
        for image in args.images:
            print(image, flush=True)
            with tempfile.TemporaryDirectory() as directory:
                guest(args, image, Path(directory),
                      'unix:abstract=trames' if abstract else 'unix:path=/tmp/bus')


if __name__ == '__main__':
    main()
