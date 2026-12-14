#!/usr/bin/env python3
# SPDX-License-Identifier: GPL-3.0-or-later
"""Drive real interactive ash and an ABI probe under a native PTY or Guest."""
import argparse
import io
import os
from pathlib import Path
import pty
import re
import select
import signal
import subprocess
import tarfile
import tempfile
import time
import termios
import tty
from arm_alpine import ENV, bundle, files, run

PROMPT = b'TRM> '
ENV.update(PS1=PROMPT.decode(), TERM='dumb')


class Session:
    def __init__(self, reader, writer):
        self.reader, self.writer = reader, writer
        self.pending = b''

    def step(self, send, mark, *expected):
        if send:
            assert os.write(self.writer, send) == len(send)
        end = time.monotonic() + 3
        while mark not in self.pending:
            if not select.select([self.reader], [], [], max(0, end - time.monotonic()))[0]:
                raise TimeoutError((send, mark, self.pending[-300:]))
            try:
                buf = os.read(self.reader, 8192)
            except OSError:
                buf = b''
            if not buf:
                raise EOFError((send, mark, self.pending[-300:]))
            self.pending += buf
            if len(self.pending) > 16384:
                raise ValueError('unexpected output volume')
        part, _, self.pending = self.pending.partition(mark)
        for want in expected:
            if want not in part:
                raise ValueError((send, want[:100], part[-300:]))


def probe(session, native):
    session.step(b'', b'READY\r\n')
    session.step(b'abx\x7fc\r', b'EOF?\r\n', b'abx', b'c\r\n')
    session.step(b'\x04', b'RAW\r\n')
    session.step(b'x' * 2048, b'DONE\r\n')


def shell(session, native):
    step = session.step
    cat = b'./ld ./busybox cat' if native else b'/bin/cat'
    sleeper = b'./ld ./probe' if native else b'/bin/probe'
    step(b'', PROMPT)
    step(b'echo LIVX', b'LIVX')
    step(b'\x7fE\r', PROMPT, b'\r\nLIVE\r\n')
    step(cat + b' etc/alpine-release\r', PROMPT, b'\r\n3.22.6\r\n')
    step(b'echo pipeline | ' + cat + b'\r', PROMPT, b'\r\npipeline\r\n')
    step(b"printf '%5000s\\n' .\r", PROMPT, b' ' * 4999 + b'.\r\n')
    # The command echo precedes ash restoring canonical input. Wait
    # for the foreground program's first write before typing its data.
    step(cat + b' etc/alpine-release -\r', b'3.22.6\r\n')
    step(b'input\r', b'input\r\ninput\r\n')
    step(b'\x1a', PROMPT, b'Stopped', b'cat')
    step(b'jobs\r', PROMPT, b'Stopped', b'cat')
    step(b'fg\r', b'etc/alpine-release -\r\n')
    step(b'again\r', b'again\r\nagain\r\n')
    step(b'\x03', PROMPT)
    step(b'echo $?\r', PROMPT, b'\r\n130\r\n')
    step(sleeper + b' sleep now\r', b'SLEEPING\r\n')
    step(b'\x03', PROMPT)
    step(b'echo $?\r', PROMPT, b'\r\n130\r\n')
    step(b'exit 37\r', b'exit 37\r\n')


def native(temp, scenario, expected):
    pid, fd = pty.fork()
    if pid == 0:
        os.chdir(temp)
        signal.alarm(6)
        os.execve('./ld', ['./ld', './sh', '-i'] if scenario == shell else ['./ld', './probe'],
                  {**ENV, 'PWD': str(temp)})
    try:
        scenario(Session(fd, fd), True)
        _, status = os.waitpid(pid, 0)
        pid = None
        if os.waitstatus_to_exitcode(status) != expected:
            raise ValueError(status)
    finally:
        if pid is not None:
            os.kill(pid, signal.SIGKILL)
            _, status = os.waitpid(pid, 0)
            print('failed native status', os.waitstatus_to_exitcode(status), flush=True)
        os.close(fd)
    print('native', scenario.__name__, expected, flush=True)


def writable(session, native):
    step = session.step
    step(b'', PROMPT)
    step(b'echo tty-file | /bin/cat >/tmp/live\r', PROMPT)
    step(b'/bin/cat /tmp/live\r', PROMPT, b'\r\ntty-file\r\n')
    step(b'exit 37\r', b'exit 37\r\n')


def console(runner, temp, image, volume, store):
    if not os.isatty(0) or not os.isatty(1):
        raise ValueError('--interactive needs a terminal')
    path = temp / 'launch.ram'
    path.write_bytes(bundle(image, volume, ['/bin/sh', '-i'], b''))
    args = ['--tty-store', temp / 'private', '8192'] if store else ['--tty']
    print('Alpine Guest test shell. Exit with Ctrl+D or exit. Temporary data expires at exit. '
          'Five-minute watchdog.', flush=True)
    saved = termios.tcgetattr(0)
    try:
        tty.setraw(0)
        result = subprocess.run([runner, path, *args], stderr=subprocess.PIPE, timeout=310)
    finally:
        termios.tcsetattr(0, termios.TCSADRAIN, saved)
    print(result.stderr.decode(), end='')
    result.check_returncode()
    status = int(re.search(rb'^RESULT (\S+)', result.stderr, re.M)[1], 0)
    if status >> 8 != 0x4d3500:
        raise ValueError(hex(status))
    return status & 255


def guest(runner, temp, image, volume, scenario, expected):
    path = temp / 'launch.ram'
    argv = ['/bin/sh', '-i'] if scenario != probe else ['/bin/probe', 'guest']
    path.write_bytes(bundle(image, volume, argv, b''))
    store = (temp / image.parent.parent.name / image.parent.name / 'private', '8192')
    mode = ['--tty']
    if scenario == writable:
        store[0].parent.mkdir(parents=True, exist_ok=True)
        mode = ['--tty-store', *store]
    with subprocess.Popen([runner, path, *mode], stdin=subprocess.PIPE,
                          stdout=subprocess.PIPE, stderr=subprocess.PIPE) as proc:
        try:
            scenario(Session(proc.stdout.fileno(), proc.stdin.fileno()), False)
            proc.wait(timeout=3)
        finally:
            if proc.poll() is None:
                proc.kill()
            _, err = proc.communicate(timeout=3)
            report = err.decode()
            print(image.parent, scenario.__name__, report, flush=True)
    if proc.returncode or 'FAULT 0 0 0\n' not in report or 'ENOSYS\n' not in report:
        raise ValueError(report)
    status, _, _, stack, _ = map(lambda v: int(v, 0), re.search(r'^RESULT (.*)$', report, re.M)[1].split())
    forks, _, _, reaped, _ = map(int, re.search(r'^PROCESS (.*)$', report, re.M)[1].split())
    if scenario == writable:
        submitted, completed, *_ = map(int, re.search(r'^IO (.*)$', report, re.M)[1].split())
        if submitted < 2 or submitted != completed:
            raise ValueError(report)
        readback = bundle(image, volume, ['/bin/cat', '/tmp/live'], b'')
        run(runner, path, readback, b'tty-file\n', 0x4d350000, store)
        print('reboot readback passed', flush=True)
    if status != 0x4d350000 + expected or not 0 < stack < 65536 or forks < 2 or forks != reaped:
        raise ValueError(report)


def main():
    parser = argparse.ArgumentParser()
    parser.add_argument('--native', action='store_true')
    parser.add_argument('--store', action='store_true', help='add a temporary v4 volume (store runner)')
    parser.add_argument('--interactive', action='store_true', help='use a real terminal, no probe required')
    parser.add_argument('runner', type=Path)
    parser.add_argument('rootfs', type=Path)
    parser.add_argument('--probe', type=Path)
    parser.add_argument('images', nargs='+', type=Path)
    args = parser.parse_args()
    with tempfile.TemporaryDirectory() as d:
        temp = Path(d)
        (app, loader), _, volume = files(args.rootfs, temp)
        if args.interactive:
            if len(args.images) != 1 or args.native or args.probe:
                parser.error('--interactive accepts one image without --native or --probe')
            return console(args.runner, temp, args.images[0], volume, args.store)
        if not args.probe and not args.store:
            parser.error('provide --probe or --store')
        if args.store:
            for image in args.images:
                guest(args.runner, temp, image, volume, writable, 37)
        if not args.probe:
            return 0
        program = args.probe.read_bytes()
        stream = io.BytesIO(volume)
        with tarfile.open(fileobj=stream, mode='a') as tar:
            entry = tarfile.TarInfo('./bin/probe')
            entry.mode = 0o755
            entry.size = len(program)
            tar.addfile(entry, io.BytesIO(program))
        if args.native:
            for name, data in [('ld', loader), ('busybox', app), ('probe', program)]:
                (temp / name).write_bytes(data)
                (temp / name).chmod(0o700)
            (temp / 'sh').symlink_to('busybox')
        for scenario, status in [(probe, 0), (shell, 37)]:
            if args.native:
                native(temp, scenario, status)
            for image in args.images:
                guest(args.runner, temp, image, stream.getvalue(), scenario, status)


if __name__ == '__main__':
    raise SystemExit(main())
