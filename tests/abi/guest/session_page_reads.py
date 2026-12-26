#!/usr/bin/env python3
# SPDX-License-Identifier: GPL-3.0-or-later
"""Verify physical page, data, journal and grant ownership on a cold Session disk."""
import argparse
import os
from pathlib import Path
import re
import socket
import struct
import subprocess
import tempfile


def disk_requests(report, fresh):
    match = re.search(rb'DISK_PAGES completed=(\d+) errors=0 barriers=(\d+) '
                      rb'writes=(\d+) metadata=(\d+) manifests=(\d+) positions=(\d+) '
                      rb'created=(\d+) blocks=(\d+)\b', report)
    if not match or not int(match[1]) or (fresh and not all(map(int, match.groups()))):
        raise RuntimeError('missing queued page, data, metadata or barrier acknowledgements')
    if b'DISK_PHASE ' in report:
        # The diagnostic kernel separates bootstrap and final teardown from
        # this workload. A queued page count alone can mask inline fallback.
        active = re.findall(rb'DISK_INLINE op=(\d+) startup=\d+ running=(\d+) shutdown=\d+', report)
        inline = [(int(op), int(n)) for op, n in active if int(n)]
        if not active or inline:
            raise RuntimeError(('unexpected synchronous disk traffic during user execution', inline))


def grant_input(kernel, directory):
    from arm_session import launch, product, sized

    boot = product(kernel, 512 << 20, max_memory=576 << 20)
    (directory / 'grant.ram').write_bytes(boot)
    cpus, = struct.unpack_from('<Q', boot, 0x100000 + 16 * 8)
    script = ('set -e; echo grant-ready; '
              'for step in small repeat release grow further; do read reply; test "$reply" = "$step"; '
              'sleep 0.05; echo "done-$step"; done; '
              'cmp /bin/busybox /root/busybox; echo grant-ok; exit 37')
    command = launch(b'', ['/bin/sh', '-c', script], ['PATH=/bin:/usr/bin'], b'', reopen=True)
    data = b'TRAMESD3' + struct.pack('<3Q', 0, 0, 0) + sized(b'/') + command[8:]
    (directory / 'launch.bin').write_bytes(struct.pack('<3Q', cpus, 512 << 20, len(data)) + data)


def grants(monitor, directory, disk):
    """Use the launcher's paired descriptor, never a standalone TCP terminal."""
    image = directory / 'grant.ram'
    request = bytearray((directory / 'launch.bin').read_bytes())
    # A larger template is capacity, not permission to grow a running VM.
    # Exercise all three sizes on the same disk via explicit launch grants.
    for mib in (512, 544, 576):
        struct.pack_into('<Q', request, 8, mib << 20)
        check_grant(monitor, image, disk, request, mib << 20)


def check_grant(monitor, image, disk, request, size):
    terminal, peer = socket.socketpair()
    with terminal, peer:
        fd = peer.fileno()
        cmd = [monitor, image, '--launch', '--disk', disk]
        fds = () if os.name == 'nt' else (fd,)
        with subprocess.Popen(cmd, stdin=subprocess.PIPE, stdout=subprocess.PIPE,
                              pass_fds=fds) as proc:
            terminal.settimeout(15)
            output = bytearray()

            def receive(marker):
                while marker not in output:
                    chunk = terminal.recv(4096)
                    if not chunk:
                        raise RuntimeError((marker, output[-256:]))
                    output.extend(chunk)

            try:
                # Match the platform's launch representation. Windows passes
                # WSAPROTOCOL_INFOW for this process rather than an integer fd.
                endpoint = peer.share(proc.pid) if os.name == 'nt' else struct.pack('<i', fd)
                proc.stdin.write(request + b'T' + struct.pack('<HH', 24, 80) + endpoint)
                proc.stdin.close()
                receive(b'grant-ready')
                peer.close()
                # Neither an out-of-range request nor a size that fits only
                # the template may change the grant or consume terminal input.
                terminal.sendall(struct.pack('!BIBI', 4, 0xffffffff, 5, 289))
                for step, kind, blocks in [(b'small', 4, 4), (b'repeat', 4, 4), (b'release', 4, 0),
                                           (b'grow', 5, 272), (b'further', 5, 288)]:
                    line = step + b'\r'
                    terminal.sendall(struct.pack('!BIBI', kind, blocks, 0, len(line)) + line)
                    receive(b'done-' + step)
                receive(b'grant-ok')
                proc.wait(timeout=10)
            finally:
                if proc.poll() is None:
                    proc.kill()
                    proc.wait()
                report = proc.stdout.read()
                print(report.decode(errors='replace'), flush=True)
    observed = re.findall(rb'RAM_REQUEST previous=(\d+) requested=(\d+)', report)
    disk_requests(report, False)
    loan = str(4 << 21).encode()
    if (proc.returncode or b'CAPTURE 37 0 0' not in report
            or observed != [(b'0', loan), (loan, loan), (loan, b'0')]
            or b'RAM_EXTENT ' in report or b'RAM bytes=%d ' % size not in report
            or b'RAM_GRANT requested=0 accepted=0' not in report):
        raise RuntimeError(('physical grant', size, observed, report[-256:]))


def prepare(kernel, archive, directory, check_grants=False):
    """Build once on the compiler host. Replay only these inputs on the board."""
    from arm_session import filesystem, launch, pack

    for reopen in (False, True):
        root = b'' if reopen else filesystem(archive)
        script = ('set -e; ' + ('' if reopen else 'dd if=/bin/busybox of=/root/busybox bs=16381 conv=fsync; chmod 755 /root/busybox; sync; ') +
                  'cmp /bin/busybox /root/busybox; /root/busybox sh -c "echo pages-ok"; exit 37')
        user = launch(root, ['/bin/sh', '-c', script], ['PATH=/bin:/usr/bin'], b'', reopen=reopen)
        image = directory / ('reopen.ram' if reopen else 'install.ram')
        image.write_bytes(pack(kernel, user, 512 << 20))
    if check_grants:
        grant_input(kernel, directory)


def replay(monitor, directory, disk, check_grants=False):
    for reopen in (False, True):
        image = directory / ('reopen.ram' if reopen else 'install.ram')
        with socket.socket() as listener:
            listener.bind(('127.0.0.1', 0))
            listener.listen(1)
            listener.settimeout(15)
            cmd = [monitor.resolve(), image, '--capture', '45',
                   '--disk' if reopen else '--init-disk', disk,
                   '--console', str(listener.getsockname()[1]), '24', '80', '4096']
            with subprocess.Popen(cmd, stdout=subprocess.PIPE) as proc:
                try:
                    with listener.accept()[0] as conn:
                        conn.settimeout(50)
                        output = bytearray()
                        while data := conn.recv(4096):
                            output.extend(data)
                    report = proc.communicate(timeout=5)[0]
                finally:
                    if proc.poll() is None:
                        proc.kill()
                print(report.decode(errors='replace'), flush=True)
                if proc.returncode or b'CAPTURE 37 0 0' not in report or b'pages-ok' not in output:
                    raise RuntimeError(output[-512:])
                disk_requests(report, not reopen)
    if check_grants:
        grants(monitor.resolve(), directory, disk)


def run(monitor, kernel, archive, directory, check_grants=False):
    prepare(kernel, archive, directory, check_grants)
    replay(monitor, directory, directory / 'volume', check_grants)


if __name__ == '__main__':
    parser = argparse.ArgumentParser()
    parser.add_argument('monitor', type=Path)
    parser.add_argument('kernel', type=Path, nargs='?')
    parser.add_argument('archive', type=Path, nargs='?')
    parser.add_argument('--prepared', type=Path, help='directory of inputs compiled on the build host')
    parser.add_argument('--grants', action='store_true', help='check the paired launch endpoint')
    args = parser.parse_args()
    with tempfile.TemporaryDirectory() as work:
        if args.prepared and not (args.kernel or args.archive):
            replay(args.monitor, args.prepared, Path(work) / 'volume', args.grants)
        elif args.kernel and args.archive and not args.prepared:
            run(args.monitor, args.kernel, args.archive, Path(work), args.grants)
        else:
            parser.error('provide kernel and archive or --prepared DIRECTORY')
