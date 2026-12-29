#!/usr/bin/env python3
# SPDX-License-Identifier: GPL-3.0-or-later
"""Check data, ordering and half-close on eight concurrent Guest TCP streams."""
import argparse
import concurrent.futures
from pathlib import Path
import random
import socket
import subprocess
import threading
import time


def check_echo(stream, expected, index, *, paced=False):
    received = bytearray()
    while len(received) < len(expected):
        count = len(expected) - len(received)
        if paced:
            # Keep the gateway write queue under pressure as the last
            # Guest process exits. The Guest itself never sleeps here.
            time.sleep(0.002)
            count = min(count, 32768)
        data = stream.recv(count)
        if not data:
            raise RuntimeError(f'early EOF on stream {index} after {len(received)} of {len(expected)} bytes')
        received.extend(data)
    if received != expected:
        raise RuntimeError(f'wrong payload on stream {index} in {len(expected)} bytes')


def fill(stream, rng):
    # Leave the echoed prefix unread. Continue past short writes until
    # an entire half-second passes with no more host send credit.
    stream.settimeout(0.5)
    queued = bytearray()
    while len(queued) < 64 << 20:
        block = rng.randbytes(262144)
        try:
            sent = stream.send(block)
        except socket.timeout:
            if not queued:
                raise
            stream.settimeout(20)
            return queued
        if sent <= 0:
            raise RuntimeError('no progress filling the held stream')
        queued.extend(block[:sent])
    raise RuntimeError('held stream did not reach backpressure within 64 MiB')


def run(args, v6):
    loopback, target = ('::1', '2001:db8::2') if v6 else ('127.0.0.1', '192.0.2.2')
    start = threading.Barrier(8, timeout=30)
    finished = threading.Barrier(8, timeout=30)
    with socket.socket(socket.AF_INET6 if v6 else socket.AF_INET) as listener:
        listener.bind((loopback, 0))
        listener.listen(8)
        listener.settimeout(20)
        port = listener.getsockname()[1]

        def peer(index):
            stream, _ = listener.accept()
            total = 0
            with stream:
                stream.settimeout(20)
                rng = random.Random(index)
                if args.hold_reader and index == 0:
                    stream.setsockopt(socket.SOL_SOCKET, socket.SO_RCVBUF, 65536)
                    queued = fill(stream, rng)
                    start.wait()
                    finished.wait()
                    stream.shutdown(socket.SHUT_WR)
                    check_echo(stream, queued, index, paced=True)
                    if stream.recv(1):
                        raise RuntimeError('extra data on held stream')
                    print(target, len(queued), 'bytes verified after seven peers completed')
                    return len(queued)

                start.wait()
                for block in range(128):
                    sent = rng.randbytes(262144 + 17 * index + block)
                    stream.sendall(sent)
                    if block == 127:
                        stream.shutdown(socket.SHUT_WR)
                    check_echo(stream, sent, index)
                    total += len(sent)
                if stream.recv(1):
                    raise RuntimeError(f'extra data on {index}')
                if args.hold_reader:
                    finished.wait()
            return total

        script = f'''pids=""
for i in 1 2 3 4 5 6 7 8; do
    busybox nc -n {target} {port} -e /bin/cat &
    pids="$pids $!"
done
for pid in $pids; do wait "$pid"; done'''
        with concurrent.futures.ThreadPoolExecutor(max_workers=8) as pool:
            jobs = [pool.submit(peer, i) for i in range(8)]
            result = subprocess.run([args.runner.resolve(), 'env', 'run', args.environment,
                                     '--kernel', 'guest', '--cpus', '8', '--memory-mib', '1024',
                                     '--host', '--', '/bin/sh', '-ec', script],
                                    stdin=subprocess.DEVNULL, timeout=120)
            total = sum(job.result() for job in jobs)
            result.check_returncode()
            print(target, total, 'bytes verified in each direction on eight streams')


if __name__ == '__main__':
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument('runner', type=Path)
    parser.add_argument('--environment', default='bench', help='stopped Alpine guest with BusyBox nc')
    parser.add_argument('--hold-reader', action='store_true',
                        help='stall one stream until seven other peers have reached EOF')
    options = parser.parse_args()
    run(options, False)
    run(options, True)
