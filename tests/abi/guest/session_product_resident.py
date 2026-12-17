#!/usr/bin/env python3
# SPDX-License-Identifier: GPL-3.0-or-later
"""Exercise resident Guest lifecycle in a disposable, stopped Alpine environment."""
import argparse
from concurrent.futures import ThreadPoolExecutor
import os
from pathlib import Path
import secrets
import selectors
import subprocess as sp


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument('runner', type=Path)
    parser.add_argument('environment')
    parser.add_argument('--cpus', type=int, required=True)
    parser.add_argument('--memory-mib', type=int, required=True)
    parser.add_argument('--clients', type=int, default=0,
                        help='additional simultaneous commands, e.g. 40')
    args = parser.parse_args()
    cli = str(args.runner.resolve())
    name = args.environment
    env = [cli, 'env']
    windows = os.name == 'nt'
    live = env + ['exec', name] if windows else [cli, '-e', name, 'exec']
    guest = ['--kernel', 'guest', '--offline', '--cpus', str(args.cpus),
             '--memory-mib', str(args.memory_mib)]
    token = secrets.token_hex(12)
    path = '.resident-' + token

    def run(argv, data=b'', code=0):
        p = sp.run(argv, input=data, capture_output=True, timeout=100)
        if p.returncode != code:
            raise RuntimeError((argv, p.returncode, p.stdout[-512:], p.stderr[-512:]))
        return p

    def shell(script, *options):
        return live + list(options) + ['--', '/bin/sh', '-ec', script, 'test', path, token]

    def cleanup(p):
        if p.poll() is None:
            p.kill()
        p.communicate(timeout=10)

    run(env + ['start', name] + guest)
    try:
        payload = bytes(range(256)) * 2048
        p = run(shell('test "$PWD" = /tmp; test "$CHECK" = "$2"; set -C; '
                      'echo "$2" >"$HOME/$1"; cat; echo diag >&2; exit 37',
                      '--cwd', '/tmp', '--env' if windows else '--setenv',
                      'CHECK=' + token), payload, 37)
        if p.stdout != payload or p.stderr != b'diag\n':
            raise RuntimeError(('binary streams', len(p.stdout), p.stderr[-512:]))
        print('passed pipe I/O, cwd, environment and status', flush=True)
        p = run(shell('test -t 0; test -t 1; test -t 2; echo tty-ok', '-t'))
        if p.stdout.strip() != b'tty-ok' or p.stderr:
            raise RuntimeError(('pty', p.stdout[-512:], p.stderr[-512:]))
        # An auto-relaunch after each child exit would also pass a disk
        # readback. Require distinct live-session PIDs without a fresh boot.
        pids = set()
        for _ in range(5):
            child = run(shell('echo $$'))
            if child.stderr or int(child.stdout) in pids:
                raise RuntimeError(('unexpected relaunch', child.stdout, child.stderr))
            pids.add(int(child.stdout))
        # Leave a writer blocked past the native and VM transport windows.
        # A second process must still be admitted while the reader is stopped.
        slow = sp.Popen(shell('echo $$ >"$HOME/$1.pid"; exec /bin/cat /dev/zero'),
                        stdin=sp.DEVNULL, stdout=sp.PIPE, stderr=sp.PIPE)
        try:
            if not windows:
                with selectors.DefaultSelector() as selector:
                    selector.register(slow.stdout, selectors.EVENT_READ)
                    if not selector.select(20):
                        raise RuntimeError('writer did not start')
                if slow.stdout.read(1) != b'\0':
                    raise RuntimeError('writer failed')
            run(shell('while ! test -s "$HOME/$1.pid"; do sleep 0.01; done; '
                      'kill -0 "$(cat "$HOME/$1.pid")"; grep -qx "$2" "$HOME/$1"'))
        finally:
            cleanup(slow)
        run(shell('pid=$(cat "$HOME/$1.pid"); while kill -0 "$pid" 2>/dev/null; '
                  'do sleep 0.01; done; rm "$HOME/$1.pid"'))
        print('passed PTY, concurrent exec and disconnect', flush=True)
        if args.clients:
            # Wait for every process to report its PID before any client
            # sends input. No terminal slot can be reused to pass this test.
            clients = []
            with ThreadPoolExecutor() as readers:
                try:
                    for _ in range(args.clients):
                        clients.append(sp.Popen(shell('echo $$; exec /bin/cat'),
                                                stdin=sp.PIPE, stdout=sp.PIPE, stderr=sp.PIPE))
                    pending = [readers.submit(p.stdout.readline) for p in clients]
                    if len({int(f.result(timeout=30)) for f in pending}) != args.clients:
                        raise RuntimeError('simultaneous commands shared a PID')
                    for i, process in enumerate(clients):
                        data = f'peer-{i}'.encode()
                        out, err = process.communicate(data, timeout=15)
                        if process.returncode or err or out != data:
                            raise RuntimeError((i, process.returncode, out, err))
                finally:
                    for process in clients:
                        if process.poll() is None:
                            process.kill()
                        process.wait(timeout=10)
            print(f'passed {len(clients)} simultaneous clients', flush=True)
        # Exercise teardown with a live command and an open input stream.
        blocked = sp.Popen(shell('echo "$2" >"$HOME/$1.active"; exec /bin/cat'),
                           stdin=sp.PIPE, stdout=sp.PIPE, stderr=sp.PIPE)
        try:
            run(shell('while ! test -s "$HOME/$1.active"; do sleep 0.01; done'))
            run(env + ['restart', name] + guest)
            blocked.wait(timeout=10)
        finally:
            cleanup(blocked)
        run(shell('grep -qx "$2" "$HOME/$1.active"; rm "$HOME/$1.active"'))
        run(shell('grep -qx "$2" "$HOME/$1"; echo restart-"$2" >"$HOME/$1"'))
    finally:
        run(env + ['stop', name])
    hosted = env + ['run', name, '--kernel', 'hosted']
    if windows:
        hosted.append('--no-pty')
    run(hosted + ['--', '/bin/sh', '-ec',
                  'grep -qx restart-"$2" "$HOME/$1"; rm "$HOME/$1"', 'test', path, token])
    print('passed restart with active command, stop and Hosted readback')


if __name__ == '__main__':
    main()
