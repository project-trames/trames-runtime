#!/usr/bin/env python3
# SPDX-License-Identifier: GPL-3.0-or-later
"""Distinguish application backpressure from bounded private NIC shutdown."""
import argparse
import concurrent.futures
from pathlib import Path
import re
import socket
import subprocess
import threading
import time


def measure(runner, environment, count, size):
    release = threading.Event()
    start = threading.Barrier(count, timeout=15)
    sent = threading.Barrier(count + 1, timeout=20)
    with socket.socket() as listener, socket.socket() as control:
        listener.setsockopt(socket.SOL_SOCKET, socket.SO_RCVBUF, 32768)
        for sock in (listener, control):
            sock.bind(('127.0.0.1', 0))
            sock.listen(count)
            sock.settimeout(15)

        def peer(index):
            conn, _ = listener.accept()
            with conn:
                conn.settimeout(15)
                start.wait()
                value = bytes([index + 1])
                conn.sendall(value * size)
                conn.shutdown(socket.SHUT_WR)
                sent.wait()
                if not release.wait(timeout=15):
                    raise RuntimeError('no decision to resume reading')
                total = 0
                while True:
                    try:
                        block = conn.recv(262144)
                    except ConnectionResetError:
                        break
                    if not block:
                        break
                    if block != value * len(block):
                        raise RuntimeError('incorrect stream prefix')
                    total += len(block)
                if total > size:
                    raise RuntimeError('extra bytes on stream')
                return total

        # The last connection is opened only after all cat processes exit.
        # A write still in progress has no shutdown deadline.
        script = f'''set -e
pids=""
for i in {' '.join(map(str, range(count)))}; do
    busybox nc -n 192.0.2.2 {listener.getsockname()[1]} -e /bin/cat &
    pids="$pids $!"
done
for pid in $pids; do wait "$pid"; done
printf x | busybox nc -n 192.0.2.2 {control.getsockname()[1]}'''
        cmd = [runner.resolve(), 'env', 'run', environment, '--kernel', 'guest',
               '--cpus', '8', '--memory-mib', '1024', '--host', '--', '/bin/sh', '-ec', script]
        with concurrent.futures.ThreadPoolExecutor(max_workers=count) as pool:
            jobs = [pool.submit(peer, i) for i in range(count)]
            with subprocess.Popen(cmd, stdin=subprocess.DEVNULL, stdout=subprocess.PIPE,
                                  stderr=subprocess.PIPE) as cli:
                try:
                    sent.wait()
                    control.settimeout(3)
                    try:
                        marker, _ = control.accept()
                        early_resume = False
                    except socket.timeout:
                        # The writer has not exited. Let it finish normally,
                        # then measure the distinct teardown interval.
                        release.set()
                        early_resume = True
                        control.settimeout(5)
                        marker, _ = control.accept()
                    with marker:
                        marker.settimeout(3)
                        if marker.recv(1) != b'x':
                            raise RuntimeError('missing writer completion marker')
                    begin = time.monotonic()
                    _, stderr = cli.communicate(timeout=4)
                    elapsed = time.monotonic() - begin
                finally:
                    release.set()
                if cli.returncode:
                    raise RuntimeError(stderr[-1000:])
            received = sum(job.result() for job in jobs)
    pending = re.findall(rb'Ethernet shutdown with ([0-9]+) bytes still blocked', stderr)
    blocked = sum(map(int, pending))
    if received + blocked > size * count:
        raise RuntimeError('overlapping delivered and blocked byte counts')
    if early_resume and received != size * count:
        raise RuntimeError('missing data after allowing the application to finish')
    print(count, size, 'resumed before exit' if early_resume else 'held until exit',
          f'{elapsed:.3f} s', received, 'bytes read', blocked, 'blocked on host sockets')


if __name__ == '__main__':
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument('runner', type=Path)
    parser.add_argument('--environment', default='bench')
    parser.add_argument('--bytes', type=int, default=524288)
    options = parser.parse_args()
    if not 1 <= options.bytes <= 4 << 20:
        parser.error('choose between one byte and 4 MiB per stream')
    for streams in (1, 8):
        measure(options.runner, options.environment, streams, options.bytes)
