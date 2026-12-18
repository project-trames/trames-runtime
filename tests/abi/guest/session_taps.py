#!/usr/bin/env python3
# SPDX-License-Identifier: GPL-3.0-or-later
"""Connect a KVM vhost-net monitor to an outbound gateway on a private Linux bridge."""
import argparse
from contextlib import ExitStack, contextmanager
import fcntl
import os
from pathlib import Path
import socket
import struct
import subprocess
import sys


def bridge():
    if {name for _, name in socket.if_nameindex()} != {'lo'}:
        raise RuntimeError('expected a fresh network namespace')

    def ip(*args):
        subprocess.run(['ip', 'link', *args], check=True, stdout=subprocess.DEVNULL)

    # Neither the bridge nor the ports has a route to a host interface.
    # Only the parent retains the two TAP descriptors across the namespace.
    with socket.socket(fileno=1) as control, ExitStack() as cleanup:
        # A two-port test wire needs no multicast snooping. The default
        # bridge otherwise emits its own IGMPv3 and MLDv2 reports.
        ip('add', 'dev', 'br0', 'type', 'bridge', 'mcast_snooping', '0')
        # Keep automatic IPv6 address probes from the namespace itself
        # off the wire. Both endpoints supply their own network stacks.
        ip('set', 'dev', 'br0', 'addrgenmode', 'none')
        fds = []
        for name, flags in [('vm0', 0), ('gw0', os.O_NONBLOCK)]:
            fd = os.open('/dev/net/tun', os.O_RDWR | os.O_CLOEXEC | flags)
            cleanup.callback(os.close, fd)
            fcntl.ioctl(fd, 0x400454ca, struct.pack('16sH22x', name.encode(), 0x1002))
            ip('set', name, 'master', 'br0')
            ip('set', 'dev', name, 'addrgenmode', 'none')
            ip('set', name, 'up')
            fds.append(fd)
        ip('set', 'br0', 'up')
        socket.send_fds(control, [b'T'], fds)
        control.recv(1)


@contextmanager
def isolated_pair():
    """Keep both ends of a private test wire alive through monitor shutdown."""
    with ExitStack() as cleanup:
        parent, child = socket.socketpair()
        cleanup.enter_context(parent)
        cleanup.enter_context(child)
        helper = cleanup.enter_context(subprocess.Popen(
            ['unshare', '--net', sys.executable, '-B', __file__, '--bridge'], stdout=child))
        child.close()
        cleanup.callback(parent.close)
        parent.settimeout(10)
        marker, fds, _, _ = socket.recv_fds(parent, 1, 2)
        for fd in fds:
            cleanup.callback(os.close, fd)
        if marker != b'T' or len(fds) != 2:
            raise RuntimeError('TAP setup failed')
        yield tuple(fds)
        parent.close()
        if helper.wait(timeout=5):
            raise RuntimeError(('TAP setup', helper.returncode))


def run(args):
    with isolated_pair() as (vm, gw), ExitStack() as cleanup:
        # Keep the gateway unprivileged when the wrapper is run via sudo.
        identity = {}
        if 'SUDO_UID' in os.environ and os.geteuid() == 0:
            identity = dict(user=int(os.environ['SUDO_UID']), group=int(os.environ['SUDO_GID']),
                            extra_groups=[])
        output = cleanup.enter_context(args.output.open('xb'))
        process = cleanup.enter_context(subprocess.Popen(
            [args.gateway, '--outbound', '--tap-fd', str(gw)], pass_fds=(gw,),
            stdin=subprocess.PIPE, stdout=subprocess.PIPE, **identity))
        cleanup.callback(process.stdin.close)
        result = subprocess.run([args.monitor, args.ram, '--capture', '90', '--tap-fd', str(vm), '256'],
                                pass_fds=(vm,), timeout=95, stdout=output)
        try:
            print(process.communicate(timeout=5)[0].decode())
        except subprocess.TimeoutExpired:
            process.kill()
            raise
        if process.returncode or result.returncode:
            raise RuntimeError((process.returncode, result.returncode))


if __name__ == '__main__':
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument('--bridge', action='store_true', help=argparse.SUPPRESS)
    for field in ('monitor', 'gateway', 'ram', 'output'):
        parser.add_argument('--' + field, type=Path)
    args = parser.parse_args()
    if args.bridge:
        bridge()
    elif all([args.monitor, args.gateway, args.ram, args.output]):
        run(args)
    else:
        parser.error('expected --monitor, --gateway, --ram and --output')
