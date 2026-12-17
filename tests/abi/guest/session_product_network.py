#!/usr/bin/env python3
# SPDX-License-Identifier: GPL-3.0-or-later
"""Exercise a dedicated, stopped Alpine 3.22 environment on a desktop build."""
import argparse
import os
from pathlib import Path
import subprocess

# Keep the installed resolver, repositories and CA verification policy intact.
DNS = '''set -e
ip addr show eth0
nslookup -type=a gateway.trames
nslookup -type=aaaa gateway.trames fd00::1
nslookup -type=a dl-cdn.alpinelinux.org'''
ROUTES = '''set -e
task() {
    i=0
    while test "$i" -lt 20; do
        ip addr show eth0 > /dev/null
        ip route > /dev/null
        i=$((i+1))
    done
}
task & a=$!
task & b=$!
task & c=$!
task
wait "$a"
wait "$b"
wait "$c"'''
FETCH = '''set -e
d=$(mktemp -d)
trap 'rm -rf "$d"' EXIT
base=https://dl-cdn.alpinelinux.org/alpine/v3.22/main
arch=$(apk --print-arch)
echo "$base" > "$d/repositories"
wget -T 25 -q -O "$d/index" "$base/$arch/APKINDEX.tar.gz"
sha256sum "$d/index"
apk --no-cache --repositories-file "$d/repositories" update'''
ISOLATED = '''set -e
ip addr show lo
if ip link show eth0 2>/dev/null; then exit 1; fi
if grep -q eth0 /proc/net/dev; then exit 1; fi
if ip route | grep -q '^default'; then exit 1; fi
if ip -6 route | grep -q '^default'; then exit 1; fi
if nslookup -type=a gateway.trames 10.0.0.1 2>/dev/null; then exit 1; fi
echo isolated'''


def test(runner, name, cpus, memory):
    cli = str(runner.resolve())
    env = [cli, 'env']
    live = env + ['exec', name, '-T'] if os.name == 'nt' else [cli, '-e', name, 'exec']
    options = ['--kernel', 'guest', '--cpus', str(cpus), '--memory-mib', str(memory)]
    online = options + ['--outbound']
    offline = options + ['--offline']

    def run(args, script=None, expected=()):
        if script is not None:
            args = args + ['--', '/bin/sh', '-ec', script]
        p = subprocess.run(args, input=b'', capture_output=True, timeout=120)
        if p.returncode or any(value not in p.stdout for value in expected):
            raise RuntimeError((args, p.returncode, p.stdout[-1024:], p.stderr[-1024:]))
        print(p.stdout.decode(errors='replace'), end='', flush=True)

    addresses = [b'10.0.0.2/', b'fd00::2/', b'Address: 10.0.0.1', b'Address: fd00::1',
                 b'Name:\tdl-cdn.alpinelinux.org']
    run(env + ['run', name] + online, DNS, addresses)
    run(env + ['start', name] + online)
    try:
        run(live, ROUTES)
        print('passed concurrent address and route snapshots', flush=True)
        run(live, FETCH, [b'packages available'])
        run(env + ['restart', name] + offline)
        run(live, ISOLATED, [b'isolated'])
        run(env + ['restart', name] + online)
        run(live, DNS, addresses)
    finally:
        run(env + ['stop', name])
    run(env + ['run', name] + offline, ISOLATED, [b'isolated'])
    print('passed foreground, resident, repository signature and network grant lifetime')


if __name__ == '__main__':
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument('runner', type=Path)
    parser.add_argument('environment')
    parser.add_argument('--cpus', type=int, default=4)
    parser.add_argument('--memory-mib', type=int, default=1024)
    args = parser.parse_args()
    test(args.runner, args.environment, args.cpus, args.memory_mib)
