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
from arm_session import Init, filesystem, launch, pack
from arm_session_check import capture


def is_amd64(kernel):
    with kernel.open('rb') as f:
        f.seek(18)
        arch, = struct.unpack('<H', f.read(2))
    if arch not in (62, 183):
        raise ValueError('unsupported session architecture')
    return arch == 62


def prepare(kernel, root, observer, folder):
    env = [k + '=' + v for k, v in sd.ENVIRONMENT.items()]
    with tempfile.TemporaryDirectory() as temp:
        archive = Path(temp) / 'root.tar'
        archive.write_bytes(sd.volume(root, manager=True, observer=observer,
                                      system_bus=True, shutdown=True, amd64=is_amd64(kernel)))
        argv = ['/' + sd.INIT, '--system', '--log-level=debug']
        image = launch(filesystem(archive), argv, env, b'', systemd=Init.CONTAINER)
        (folder / 'boot.ram').write_bytes(pack(kernel, image, 1024 << 20))
    argv = ['/bin/dash', '-ec', 'cat /tmp/actions; echo EVENTS; cat /tmp/events']
    read = launch(b'', argv, env, b'', reopen=True)
    (folder / 'read.ram').write_bytes(pack(kernel, read, 1024 << 20))


def boot_output(boot, stream=None):
    header, code, stdout, stderr = capture(boot)
    print(header.decode(), flush=True)
    if code or b'INIT systemd ready=1\n' not in header:
        raise ValueError(('init readiness or exit', code, (stdout+stderr)[-600:]))
    if stream is not None and (stdout or stderr):
        raise ValueError('live console duplicated into capture')
    return (stream if stream is not None else stdout+stderr).decode(errors='replace').replace('\r', '')


def check(boot, read, stream=None):
    output = boot_output(boot, stream)
    sd.check_manager(output, observer=True, shutdown=True)
    jobs = sd.check_observer(output, True)
    sd.check_shutdown(output, container=True)
    header, code, stdout, stderr = capture(read)
    print(header.decode(), flush=True)
    actions, boundary, events = stdout.partition(b'EVENTS\n')
    if code or stderr or not boundary or actions != sd.ACTIONS+b'stopped\n':
        raise ValueError(('persistent record mismatch', code, actions, stderr))
    sd.check_events(events, jobs)


def run_stage(monitor, folder, name, disk, timeout, *, console=None, eof=False):
    option = '--init-disk' if name == 'boot' else '--disk'
    command = [monitor, folder / (name + '.ram'), '--capture', str(timeout), option, disk]
    with (folder / (name + '.bin')).open('wb') as out:
        if console is None:
            subprocess.run(command, stdout=out, timeout=timeout + 10, check=True)
            return
        with socket.socket() as server, (folder / console).open('wb') as stream:
            server.bind(('127.0.0.1', 0))
            server.listen(1)
            server.settimeout(15)
            command.extend(['--console', str(server.getsockname()[1]), '25', '100', '8192'])
            with subprocess.Popen(command, stdout=out) as proc:
                try:
                    with server.accept()[0] as conn:
                        conn.settimeout(timeout + 3)
                        if eof:
                            conn.sendall(struct.pack('!BI', 3, 0))
                        while data := conn.recv(65536):
                            stream.write(data)
                    if proc.wait(timeout=5):
                        raise subprocess.CalledProcessError(proc.returncode, command)
                finally:
                    if proc.poll() is None:
                        proc.kill()


def run(monitor, folder, live):
    with tempfile.TemporaryDirectory() as tmp:
        disk = Path(tmp) / 'disk'
        run_stage(monitor, folder, 'boot', disk, 75, console='console.log' if live else None, eof=True)
        run_stage(monitor, folder, 'read', disk, 30)
        check((folder / 'boot.bin').read_bytes(), (folder / 'read.bin').read_bytes(),
              (folder / 'console.log').read_bytes() if live else None)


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
