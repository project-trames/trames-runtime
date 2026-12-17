#!/usr/bin/env python3
# SPDX-License-Identifier: GPL-3.0-or-later
"""Outbound DNS, HTTPS, byte identity and Alpine repository signature acceptance."""
import argparse
import hashlib
from ipaddress import IPv4Address
from pathlib import Path
import subprocess
import tempfile

from arm_session import filesystem, launch, pack
from arm_session_check import capture


# Use Alpine's shipped keyring and CA bundle. No untrusted repository,
# insecure TLS option, package installation or writes to the source image.
SCRIPT = r'''
set -ex
echo nameserver 10.0.0.1 > /etc/resolv.conf
nslookup -type=a gateway.trames 10.0.0.1
nslookup -type=aaaa gateway.trames fd00::1
nslookup -type=a dl-cdn.alpinelinux.org 10.0.0.1
cd /tmp
base=https://dl-cdn.alpinelinux.org/alpine/v3.22/main
arch=$(apk --print-arch)
wget -T 25 -q -O index.gz "$base/$arch/APKINDEX.tar.gz"
sha256sum index.gz
echo "$base" > /etc/apk/repositories
apk --no-cache update
echo "verified $arch"
'''


def prepare(args, path):
    image = launch(filesystem(args.rootfs), ['/bin/sh', '-c', SCRIPT],
                   ['PATH=/bin:/usr/bin:/sbin:/usr/sbin'], b'')
    path.write_bytes(pack(args.kernel, image, 512 << 20))


def check(data, reference):
    header, code, out, err = capture(data)
    print((header + out + err).decode(errors='replace'))
    digest = hashlib.sha256(reference.read_bytes()).hexdigest().encode()
    # nslookup also echoes the server address when there is no answer.
    public = out.partition(b'Name:\tdl-cdn.alpinelinux.org\nAddress: ')[2]
    if (code or b'Name:\tgateway.trames\nAddress: 10.0.0.1\n' not in out or
            b'Name:\tgateway.trames\nAddress: fd00::1\n' not in out or
            not public or IPv4Address(public.splitlines()[0].decode()).is_unspecified or
            digest + b'  index.gz' not in out or b'packages available' not in out or
            not any(out.endswith(b'verified ' + arch + b'\n') for arch in (b'aarch64', b'x86_64'))):
        raise RuntimeError('incomplete outbound network acceptance')


def run(args):
    with tempfile.TemporaryDirectory() as tmp:
        ram = Path(tmp) / 'session.ram'
        prepare(args, ram)
        stream(args, ram)


def stream(args, ram, *devices):
    with subprocess.Popen([args.gateway, '--outbound'], stdout=subprocess.PIPE) as gateway:
        try:
            ready = gateway.stdout.readline().split()
            if len(ready) != 2 or ready[0] != b'ready':
                raise RuntimeError('gateway failed to start')
            port = str(int(ready[1]))
            result = subprocess.run([args.monitor, ram, '--capture', '90', '--net-stream', port, '256', *devices],
                                    stdout=subprocess.PIPE, timeout=95)
            print(gateway.communicate(timeout=5)[0].decode())
            if result.returncode or gateway.returncode:
                raise RuntimeError((result.returncode, gateway.returncode, result.stdout[:600]))
            check(result.stdout, args.reference)
        finally:
            if gateway.poll() is None:
                gateway.kill()


if __name__ == '__main__':
    parser = argparse.ArgumentParser(description=__doc__)
    for field in ('rootfs', 'kernel', 'monitor', 'gateway', 'reference'):
        parser.add_argument('--' + field, type=Path)
    modes = parser.add_mutually_exclusive_group()
    modes.add_argument('--pack', type=Path)
    modes.add_argument('--check', type=Path)
    args = parser.parse_args()
    if args.check and args.reference:
        check(args.check.read_bytes(), args.reference)
    elif not args.rootfs or not args.kernel or args.check:
        parser.error('supply --check and --reference or --rootfs and --kernel')
    elif args.pack:
        prepare(args, args.pack)
    elif args.gateway and args.monitor and args.reference:
        run(args)
    else:
        parser.error('supply --gateway, --monitor and --reference for a live test')
