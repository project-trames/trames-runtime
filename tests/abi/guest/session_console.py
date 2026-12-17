#!/usr/bin/env python3
# SPDX-License-Identifier: GPL-3.0-or-later
"""Drive the original Session PTY on either architecture, including WHPX via WSL."""
import argparse
from pathlib import Path
import socket
import struct
import subprocess
import time


PROMPT = b'TRM> '


def build(kernel, archive, image):
    from arm_session import filesystem, launch, pack
    env = ['PATH=/bin:/sbin:/usr/bin:/usr/sbin', 'HOME=/root', 'TERM=dumb',
           'PS1=' + PROMPT.decode()]
    # Match process_job.rs. Global init cannot keep its children's groups
    # non-orphaned. Give the interactive shell a parent that reaps its exit.
    argv = ['/bin/sh', '-c', '/bin/sh -i; exit $?']
    user = launch(filesystem(archive), argv, env, b'')
    image.write_bytes(pack(kernel, user, 512 << 20))


class Screen:
    def __init__(self, conn):
        self.conn = conn
        self.pending = b''

    def frame(self, kind, value, data=b''):
        header = struct.pack('!BI', kind, value)
        self.conn.sendall(header[:2])
        self.conn.sendall(header[2:] + data)

    def step(self, data, mark=PROMPT, *expected):
        if data:
            self.frame(0, len(data), data)
        end = time.monotonic() + 14
        try:
            while mark not in self.pending:
                self.conn.settimeout(max(.001, end-time.monotonic()))
                buf = self.conn.recv(65536)
                if not buf:
                    raise EOFError
                self.pending += buf
                if len(self.pending) > 2 << 20:
                    raise ValueError('unexpected output volume')
        except (OSError, EOFError) as e:
            raise RuntimeError((data[:80], mark[:80], self.pending[-300:])) from e
        part, _, self.pending = self.pending.partition(mark)
        for item in expected:
            if item not in part:
                raise ValueError((data[:80], item[:80], len(part), part[-300:]))
        return part


def interact(conn, network=False, screen=Screen):
    s = screen(conn)
    step = s.step
    step(b'')
    step(b'echo LIVX', b'LIVX')
    step(b'\x7fE\r', PROMPT, b'\r\nLIVE\r\n')
    step(b'test -t 0 && test -t 1 && test -t 2 && stty size\r', PROMPT, b'\r\n24 80\r\n')
    s.frame(1, 47 << 16 | 131)
    # SIGWINCH may repaint PS1 before the next command's output.
    step(b'stty size\r', b'\r\n47 131\r\n')
    step(b'')
    step(b'echo tty-file | /bin/cat >/tmp/live\r')
    step(b'/bin/cat /tmp/live\r', PROMPT, b'\r\ntty-file\r\n')
    if network:
        step(b'nslookup -type=a gateway.trames 10.0.0.1\r', PROMPT,
             b'Name:\tgateway.trames\r\nAddress: 10.0.0.1')
    step(b'echo pipeline | /bin/cat\r', PROMPT, b'\r\npipeline\r\n')
    step(b'/bin/cat /etc/alpine-release -\r', b'3.22.6\r\n')
    step(b'abx\x7fc\r', b'\r\nabc\r\n')
    step(b'\x1a', PROMPT, b'Stopped', b'cat')
    step(b'jobs\r', PROMPT, b'Stopped', b'cat')
    step(b'fg\r', b'alpine-release -\r\n')
    step(b'again\r', b'again\r\nagain\r\n')
    step(b'\x03')
    step(b'echo $?\r', PROMPT, b'\r\n130\r\n')
    step(b'/bin/cat /etc/alpine-release -\r', b'3.22.6\r\n')
    s.frame(2, 2)
    step(b'')
    step(b'echo $?\r', PROMPT, b'\r\n130\r\n')
    step(b'/bin/cat /etc/alpine-release -\r', b'3.22.6\r\n')
    step(b'\x04')
    step(b"sh -c 'echo BUSY; while :; do :; done'\r", b'\r\nBUSY\r\n')
    step(b'\x03')
    step(b'echo $?\r', PROMPT, b'\r\n130\r\n')
    print('PTY editing, resize, foreground, stop/resume, INT and EOF passed', flush=True)
    step(b"stty raw -echo; printf 'RAW\\n'; head -c 8192; stty sane\r", b'RAW\n')
    binary = bytes(range(256))*32
    step(binary, PROMPT, binary)
    step(b'stty -echo; echo READY; wc -c\r', b'\r\nREADY\r\n')
    data = (b'x'*511 + b'\n')*160
    step(data+b'\x04', PROMPT, b'81920\r\n')
    step(b"echo DRAIN; cat; printf '%262144s\\n' .; exit 37\r", b'DRAIN\r\n')
    s.frame(3, 0)
    step(b'', b'.\r\n', b' '*262143)
    if s.pending or conn.recv(1):
        raise ValueError('unexpected trailing output')
    print('PTY RX 81920, TX 262144 and drain passed', flush=True)


def writers(conn):
    step = Screen(conn).step
    step(b'')
    step(b'stty -echo\r')
    data = step(b"sh -c 'for k in A B C D; do (i=0; while [ $i -lt 768 ]; do "
                b"echo $k$k$k$k$k$k$k$k; i=$((i+1)); done) & done; wait; echo END'\r",
                b'END\r\n')
    counts = [data.count(bytes([key])) for key in b'ABCD']
    if counts != [6144]*4:
        raise ValueError(counts)
    print('Concurrent PTY writer counts', counts, flush=True)
    step(b'')
    conn.sendall(struct.pack('!BI', 0, 8) + b'exit 37\r')
    while conn.recv(65536):
        pass


def interactive(conn):
    import os
    import select
    import signal
    import termios
    import tty
    # Forward raw keystrokes. The Guest PTY owns editing, echo and control
    # characters. Handle resize outside the signal handler, even when idle.
    saved = termios.tcgetattr(0)
    rd, wr = os.pipe()
    os.set_blocking(wr, False)
    previous = signal.set_wakeup_fd(wr)
    handler = signal.signal(signal.SIGWINCH, lambda *_: None)
    try:
        tty.setraw(0)
        conn.setblocking(False)
        pending = bytearray()
        while True:
            read, write, _ = select.select([conn] if pending else [conn, 0, rd],
                                           [conn] if pending else [], [])
            if conn in read:
                data = conn.recv(65536)
                if not data:
                    return
                while data:
                    data = data[os.write(1, data):]
            if conn in write:
                pending = pending[conn.send(pending):]
            if rd in read:
                os.read(rd, 4096)
                cols, rows = os.get_terminal_size()
                pending += struct.pack('!BI', 1, rows << 16 | cols)
            if 0 in read:
                data = os.read(0, 4096)
                if not data:
                    return
                pending += struct.pack('!BI', 0, len(data)) + data
    finally:
        termios.tcsetattr(0, termios.TCSADRAIN, saved)
        signal.set_wakeup_fd(previous)
        signal.signal(signal.SIGWINCH, handler)
        os.close(rd)
        os.close(wr)


def serve(listener, args):
    with listener.accept()[0] as conn:
        conn.setsockopt(socket.IPPROTO_TCP, socket.TCP_NODELAY, 1)
        if args.interactive:
            interactive(conn)
        elif args.writers:
            writers(conn)
        else:
            interact(conn, args.net_stream)


def main():
    p = argparse.ArgumentParser()
    p.add_argument('--build', nargs=3, type=Path, metavar=('KERNEL', 'ARCHIVE', 'IMAGE'))
    p.add_argument('--peer', action='store_true')
    p.add_argument('--run', nargs=2, type=Path, metavar=('MONITOR', 'IMAGE'))
    p.add_argument('--init-disk', type=Path)
    p.add_argument('--net-stream', type=int, metavar='GATEWAY_PORT')
    mode = p.add_mutually_exclusive_group()
    mode.add_argument('--interactive', action='store_true')
    mode.add_argument('--writers', action='store_true')
    args = p.parse_args()
    if sum(bool(action) for action in (args.build, args.peer, args.run)) != 1:
        p.error('choose --build, --peer, or --run')
    if args.build:
        build(*args.build)
        return
    with socket.socket() as server:
        server.bind(('127.0.0.1', 0))
        server.listen(1)
        server.settimeout(20)
        port = str(server.getsockname()[1])
        if args.peer:
            print('ready', port, flush=True)
            serve(server, args)
            return
        monitor, image = args.run
        rows, columns = 24, 80
        if args.interactive:
            import os
            columns, rows = os.get_terminal_size()
        cmd = [monitor.resolve(), image, '--capture', '300' if args.interactive else '75']
        if args.net_stream:
            cmd.extend(['--net-stream', str(args.net_stream), '256'])
        if args.init_disk:
            cmd.extend(['--init-disk', args.init_disk])
        cmd.extend(['--console', port, str(rows), str(columns), '4096'])
        with subprocess.Popen(cmd, stdout=subprocess.PIPE) as proc:
            try:
                serve(server, args)
                result = proc.wait(timeout=10)
            finally:
                # The socket can close just before a failing monitor
                # prints its exit report. Preserve that diagnostic.
                try:
                    proc.wait(timeout=1)
                except subprocess.TimeoutExpired:
                    proc.kill()
                report = proc.communicate()[0]
                print(report.decode(errors='replace'), flush=True)
            if args.interactive and not result:
                return int(report.split(b'CAPTURE ')[1].split()[0])
            if result or b'CAPTURE 37 0 0' not in report:
                raise ValueError('incorrect Session result')


if __name__ == '__main__':
    raise SystemExit(main())
