#!/usr/bin/env python3
# SPDX-License-Identifier: GPL-3.0-or-later
"""Require internal Session work to stay in Guest even with idle devices attached."""
import argparse
from contextlib import ExitStack
import os
from pathlib import Path
import socket
import struct
import subprocess
import tempfile

from arm_session import pack, payload
from arm_session_check import capture
from arm_session_smp import CASES
from session_probes import build_probes
from session_returns import verify as verify_returns
from session_writes import verify_monitor_returns


def programs(directory, amd64):
    names = ('session_entropy', 'session_rights', 'session_returns')
    for probe in build_probes(directory, amd64, names):
        yield probe.name.removeprefix('session_'), probe.read_bytes(), 0
    threads = bytearray(payload(directory, amd64, threads=True).read_bytes())
    fields = threads.index(b'M5thread') + 8
    for name in ('threads', 'timeout', 'unmap'):
        mode, waves, rounds, code = CASES[name]
        struct.pack_into('<III', threads, fields, waves, rounds, mode)
        yield name, bytes(threads), code


def run(monitor, image, config):
    args = [monitor, image, '--capture', '25']
    env = dict(os.environ, TRAMES_SESSION_GPU='1',
               TRAMES_SESSION_DISPLAY='0' if config == 'gpu' else '1')
    env.pop('TRAMES_SESSION_DISPLAY_VERIFY', None)
    with ExitStack() as stack:
        listeners = []
        for device, option, params in (('net', '--net-stream', ['256']),
                                       ('tty', '--console', ['24', '80', '65536'])):
            if device not in config:
                continue
            listener = stack.enter_context(socket.socket())
            listener.bind(('127.0.0.1', 0))
            listener.listen(1)
            args.extend([option, str(listener.getsockname()[1]), *params])
            listeners.append(listener)
        # No input is sent. Keep the sockets open through monitor shutdown.
        result = subprocess.run(args, capture_output=True, env=env, timeout=30, check=True)
        for listener in listeners:
            listener.settimeout(2)
            conn, _ = listener.accept()
            with conn:
                conn.settimeout(2)
                if conn.recv(1):
                    raise ValueError('unexpected external output')
        return result.stdout, result.stderr


def verify(config, name, expected, cpus, data, report):
    header, code, out, err = capture(data)
    if code != expected or err or (out and name != 'returns'):
        raise ValueError((config, name, code, len(out), err[:120]))
    verify_monitor_returns(header, cpus)
    if name == 'returns':
        verify_returns(data, require_reuse=True)
    # Missing evidence of a requested grant is not a successful idle run.
    for prefix, enabled in ((b'GPU exits=0 ', True), (b'DISPLAY frames=0 ', config != 'gpu'),
                            (b'Ethernet rx=0 tx=0', 'net' in config)):
        field = prefix.split(b'=')[0] + b'='
        records = [line for line in report.splitlines() if line.startswith(field)]
        if len(records) != int(enabled) or (enabled and not records[0].startswith(prefix)):
            raise ValueError((config, name, prefix, records))


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument('kernel', type=Path, help='Session kernel built with write_probe=True')
    parser.add_argument('--monitor', type=Path, required=True,
                        help='Session monitor with GPU, stream network and console support')
    options = parser.parse_args()
    with options.kernel.open('rb') as f:
        f.seek(18)
        amd64 = struct.unpack('<H', f.read(2))[0] == 62
    with tempfile.TemporaryDirectory() as tmp:
        directory = Path(tmp)
        image = directory / 'internal.ram'
        for name, user, expected in programs(directory, amd64):
            ram = pack(options.kernel, user)
            cpus, = struct.unpack_from('<Q', ram, 0x100000 + 16 * 8)
            image.write_bytes(ram)
            for config in ('gpu', 'display', 'tty', 'net', 'net-tty'):
                # The returns probe writes its result to stdout, which a
                # connected PTY would legitimately send to an external peer.
                if name == 'returns' and 'tty' in config:
                    continue
                data, report = run(options.monitor.resolve(), image, config)
                verify(config, name, expected, cpus, data, report)
                print(name, config, 'ok', flush=True)


if __name__ == '__main__':
    main()
