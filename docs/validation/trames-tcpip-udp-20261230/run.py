#!/usr/bin/env python3
# SPDX-License-Identifier: GPL-3.0-or-later
"""Local validation on a disposable ARM64 bench environment with a private NIC."""
from argparse import ArgumentParser
from contextlib import contextmanager
from http.server import BaseHTTPRequestHandler, HTTPServer
from pathlib import Path
import os
import resource
import time
import shlex
import subprocess
import threading

ALIASES = {4: '192.0.2.2', 6: '2001:db8::2'}


def guest(cli, *command, timeout=100):
    subprocess.run([str(cli.resolve()), 'env', 'run', 'bench', '--kernel', 'guest',
                    '--cpus', '8', '--memory-mib', '1024', '--host', '--', *command],
                   check=True, timeout=timeout)


@contextmanager
def server(command):
    process = subprocess.Popen(command, stdout=subprocess.PIPE, text=True)
    try:
        line = process.stdout.readline()
        if not line:
            raise RuntimeError(f'no startup record from {command}')
        yield line.split()
    finally:
        process.terminate()
        process.wait(timeout=10)


def install(cli, path):
    binary = path.read_bytes()

    class Transfer(BaseHTTPRequestHandler):
        def do_GET(self):
            if self.path != '/binary':
                self.send_error(404)
                return
            self.send_response(200)
            self.send_header('Content-Length', str(len(binary)))
            self.end_headers()
            self.wfile.write(binary)

    with HTTPServer(('127.0.0.1', 0), Transfer) as endpoint:
        worker = threading.Thread(target=endpoint.serve_forever, daemon=True)
        worker.start()
        try:
            dest = shlex.quote('/root/' + path.name)
            url = f'http://{ALIASES[4]}:{endpoint.server_port}/binary'
            guest(cli, '/bin/sh', '-ec', f'curl -fsS --max-time 60 {url} -o {dest} && chmod 755 {dest}')
        finally:
            endpoint.shutdown()
            worker.join()


def http3(cli, family):
    with server(['./http3-host', 'server', str(family)]) as (port, cert):
        addr = ALIASES[family] if family == 4 else f'[{ALIASES[family]}]'
        print(f'IPv{family} QUIC', flush=True)
        guest(cli, '/root/http3-guest', 'client', f'{addr}:{port}', cert)


def udp(args, family, mode):
    with server(['./udp-host', 'serve', str(family), str(args.flows)]) as (port, tcp):
        print(f'IPv{family} {mode} mixed={args.mixed}', flush=True)
        # The echo process is still alive, so it contributes no child CPU time.
        def cpu():
            stats = resource.getrusage(resource.RUSAGE_CHILDREN)
            return stats.ru_utime + stats.ru_stime
        before = cpu()
        start = time.monotonic()
        guest(args.cli, '/root/udp-guest', ALIASES[family], port, tcp, mode,
              str(args.size), str(args.flows), str(args.ms), 'mixed' if args.mixed else 'alone')
        print(f'cli_cpu_s={cpu()-before:.6f} cli_elapsed_s={time.monotonic()-start:.6f}', flush=True)


def main():
    parser = ArgumentParser()
    parser.add_argument('cli', type=Path)
    parser.add_argument('--install', type=Path, action='append', default=[])
    parser.add_argument('--http3', action='store_true')
    parser.add_argument('--families', type=int, nargs='+', choices=ALIASES, default=[4, 6])
    parser.add_argument('--udp', choices=['plain', 'mmsg', 'gso', 'check'], nargs='+', default=[])
    parser.add_argument('--size', type=int, default=64)
    parser.add_argument('--flows', type=int, default=1)
    parser.add_argument('--ms', type=int, default=1500)
    parser.add_argument('--mixed', action='store_true')
    args = parser.parse_args()
    if not os.environ.get('TRAMES_HOME'):
        parser.error('set TRAMES_HOME to a disposable test directory')
    for path in args.install:
        install(args.cli, path)
    for family in args.families:
        if args.http3:
            http3(args.cli, family)
        for mode in args.udp:
            udp(args, family, mode)


if __name__ == '__main__':
    main()
