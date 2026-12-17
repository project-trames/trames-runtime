#!/usr/bin/env python3
# SPDX-License-Identifier: GPL-3.0-or-later
"""Drive the product CLI from a host PTY and redirected stdio, using a test Alpine volume."""
import argparse
import os
from pathlib import Path
import select
import signal
import struct
import subprocess


def terminal(command):
    import fcntl
    import pty
    import termios
    from session_console import Screen, interact

    master, slave = pty.openpty()
    saved = termios.tcgetattr(slave)

    def resize(rows, columns):
        fcntl.ioctl(slave, termios.TIOCSWINSZ, struct.pack('HHHH', rows, columns, 0, 0))

    resize(24, 80)
    # Use the same non-orphaned shell as the Session job-control suite.
    script = "export PS1='TRM> ' TERM=dumb; /bin/sh -i; exit $?"
    with subprocess.Popen(command + ['--', '/bin/sh', '-c', script], stdin=slave,
                          stdout=slave, stderr=subprocess.PIPE) as process:
        class Terminal:
            timeout = 14

            def settimeout(self, timeout):
                self.timeout = timeout

            def recv(self, count):
                if not select.select([master, process.stderr], [], [], self.timeout)[0]:
                    raise TimeoutError('host terminal read')
                if select.select([master], [], [], 0)[0]:
                    return os.read(master, count)
                if process.wait(timeout=10) != 37:
                    raise RuntimeError((process.returncode, process.stderr.read()[-512:]))
                return b''

        class NativeScreen(Screen):
            def frame(self, kind, value, data=b''):
                if kind == 1:
                    resize(value >> 16, value & 65535)
                    process.send_signal(signal.SIGWINCH)
                elif kind == 2:
                    process.send_signal(value)
                else:
                    if kind == 3:
                        data = b'\x04'
                    elif kind != 0 or len(data) != value:
                        raise ValueError('invalid test input')
                    while data:
                        if not select.select([], [master], [], 14)[1]:
                            raise TimeoutError('host terminal write')
                        data = data[os.write(master, data):]

        try:
            interact(Terminal(), screen=NativeScreen)
            if process.wait(timeout=15) != 37 or process.stderr.read():
                raise RuntimeError('terminal exit status or stderr')
            restored = termios.tcgetattr(slave)
            # macOS sets PENDIN when changing back to canonical input, even
            # with plain tcsetattr. It is transient line discipline state.
            restored[3] &= ~getattr(termios, 'PENDIN', 0)
            saved[3] &= ~getattr(termios, 'PENDIN', 0)
            if saved != restored:
                raise RuntimeError('host terminal was not restored')
        finally:
            if process.poll() is None:
                process.kill()
            os.close(master)
            os.close(slave)


def redirected(command):
    script = ("test -t 0 && test -t 1 && test -t 2 || exit 4; stty -echo; echo READY; "
              "stty size; echo $TERM; wc -c; printf '%262144s\\n' .; echo done >&2; exit 37")
    with subprocess.Popen(command + ['--', '/bin/sh', '-c', script], stdin=subprocess.PIPE,
                          stdout=subprocess.PIPE, stderr=subprocess.PIPE) as process:
        try:
            if os.name == 'posix' and not select.select([process.stdout], [], [], 30)[0]:
                raise TimeoutError('initial prompt')
            if process.stdout.readline() != b'READY\r\n':
                raise RuntimeError('expected live prompt')
            data = (b'x' * 511 + b'\n') * 160
            out, err = process.communicate(input=data, timeout=45)
            if (process.returncode != 37 or err or b'24 80\r\nxterm-256color\r\n' not in out
                    or b'81920\r\n' not in out
                    or not out.endswith(b' ' * 262143 + b'.\r\ndone\r\n')):
                raise RuntimeError((process.returncode, out[:80], out[-80:], err[-512:]))
        finally:
            if process.poll() is None:
                process.kill()
    print('Product PTY live prompt, redirected input, EOF and output drain passed', flush=True)


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument('runner', type=Path)
    parser.add_argument('environment')
    parser.add_argument('--cpus', type=int, required=True)
    parser.add_argument('--memory-mib', type=int, required=True)
    args = parser.parse_args()
    command = [str(args.runner.resolve()), 'env', 'run', args.environment, '--kernel', 'guest',
               '--offline', '--pty', '--cpus', str(args.cpus), '--memory-mib', str(args.memory_mib)]
    if os.name == 'posix':
        terminal(command)
    redirected(command)


if __name__ == '__main__':
    main()
