#!/usr/bin/env python3
# SPDX-License-Identifier: GPL-3.0-or-later
"""Run the existing Debian PID 1 lifecycle through the original resident Session."""
import argparse
from pathlib import Path
import socket
import struct
import subprocess
import tempfile

import arm_systemd as sd
from arm_session import filesystem, launch, pack
from arm_session_check import capture


def prepare(kernel, root, observer, folder):
    with kernel.open('rb') as f:
        f.seek(18)
        arch, = struct.unpack('<H', f.read(2))
    if arch not in (62, 183):
        raise ValueError('unsupported session architecture')
    env = [k + '=' + v for k, v in sd.ENVIRONMENT.items()]
    with tempfile.TemporaryDirectory() as temp:
        archive = Path(temp) / 'root.tar'
        archive.write_bytes(sd.volume(root, manager=True, observer=observer,
                                      system_bus=True, shutdown=True, amd64=arch == 62))
        argv = ['/' + sd.INIT, '--system', '--log-level=debug']
        image = launch(filesystem(archive), argv, env, b'', systemd=True)
        (folder / 'boot.ram').write_bytes(pack(kernel, image, 1024 << 20))
    argv = ['/bin/dash', '-ec', 'cat /tmp/actions; echo EVENTS; cat /tmp/events']
    read = launch(b'', argv, env, b'', reopen=True)
    (folder / 'read.ram').write_bytes(pack(kernel, read, 1024 << 20))


def check(boot, read, stream=None):
    header, code, stdout, stderr = capture(boot)
    print(header.decode(), flush=True)
    if code or b'INIT systemd ready=1\n' not in header:
        raise ValueError(('init readiness or exit', code, (stdout+stderr)[-600:]))
    if stream is not None and (stdout or stderr):
        raise ValueError('live console duplicated into capture')
    output = (stream if stream is not None else stdout+stderr).decode(errors='replace').replace('\r', '')
    sd.check_manager(output, observer=True, shutdown=True)
    jobs = sd.check_observer(output, True)
    sd.check_shutdown(output, container=True)
    header, code, stdout, stderr = capture(read)
    print(header.decode(), flush=True)
    actions, boundary, events = stdout.partition(b'EVENTS\n')
    if code or stderr or not boundary or actions != sd.ACTIONS+b'stopped\n':
        raise ValueError(('persistent record mismatch', code, actions, stderr))
    sd.check_events(events, jobs)


def run(monitor, folder, live):
    with tempfile.TemporaryDirectory() as tmp:
        disk = Path(tmp) / 'disk'
        command = [monitor, folder / 'boot.ram', '--capture', '75', '--init-disk', disk]
        stream = None
        if live:
            with socket.socket() as server:
                server.bind(('127.0.0.1', 0))
                server.listen(1)
                server.settimeout(15)
                command.extend(['--console', str(server.getsockname()[1]), '25', '100', '8192'])
                with subprocess.Popen(command, stdout=subprocess.PIPE) as proc:
                    try:
                        with server.accept()[0] as conn:
                            conn.settimeout(78)
                            conn.sendall(struct.pack('!BI', 3, 0))
                            stream = bytearray()
                            while data := conn.recv(65536):
                                stream += data
                        boot = proc.communicate(timeout=5)[0]
                        if proc.returncode:
                            raise ValueError(boot[:512])
                    finally:
                        if proc.poll() is None:
                            proc.kill()
                        if stream is not None:
                            (folder / 'console.log').write_bytes(stream)
        else:
            boot = subprocess.check_output(command, timeout=80)
        (folder / 'boot.bin').write_bytes(boot)
        read = subprocess.check_output([monitor, folder / 'read.ram', '--capture', '30',
                                        '--disk', disk], timeout=35)
        (folder / 'read.bin').write_bytes(read)
        check(boot, read, stream)


def main():
    p = argparse.ArgumentParser()
    p.add_argument('directory', type=Path)
    p.add_argument('--prepare', nargs=3, type=Path, metavar=('KERNEL', 'ROOT', 'OBSERVER'))
    p.add_argument('--monitor', type=Path)
    p.add_argument('--live', action='store_true')
    p.add_argument('--check', action='store_true')
    args = p.parse_args()
    d = args.directory
    if args.prepare:
        d.mkdir(exist_ok=True, parents=True)
        prepare(*args.prepare, d)
    if args.monitor:
        run(args.monitor.resolve(), d, args.live)
    elif args.check:
        check((d / 'boot.bin').read_bytes(), (d / 'read.bin').read_bytes(),
              (d / 'console.log').read_bytes() if args.live else None)
    elif not args.prepare:
        p.error('supply --prepare, --monitor, or --check')


if __name__ == '__main__':
    main()
