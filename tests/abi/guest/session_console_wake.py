#!/usr/bin/env python3
# SPDX-License-Identifier: GPL-3.0-or-later
"""Check console wakeups below capacity and forward progress across wraps."""
import argparse
from pathlib import Path
import socket
import struct
import subprocess
import tempfile
import time


CASES = ('none', 'input', 'resize', 'bulk', 'events', 'mixed')


def prepare(folder, kernel):
    from arm_session import launch, pack, sized
    from session_probes import build_probes
    with kernel.open('rb') as source:
        source.seek(18)
        machine, = struct.unpack('<H', source.read(2))
    probe, = build_probes(folder, machine == 62, ['session_console_wake'])
    root = sized(b'probe') + struct.pack('<QQQqQ', 0o755, 0, 0, 0, 1) + sized(probe.read_bytes())
    for name in CASES:
        yield name, pack(kernel, launch(root, ['/probe', name], [], b''))


def send(conn, name):
    def resize(start, count):
        return b''.join(struct.pack('!BI', 1, (25 + i) << 16 | 96)
                        for i in range(start, start + count))

    def payload(offset, size):
        body = bytes(97 + i % 26 for i in range(offset, offset + size))
        return struct.pack('!BI', 0, size) + body

    if name == 'input':
        for i in range(32):
            conn.sendall(payload(i, 1))
            time.sleep(.006)
    elif name == 'resize':
        conn.sendall(resize(0, 32))
    elif name == 'events':
        conn.sendall(resize(0, 2048))
    elif name == 'bulk':
        conn.sendall(payload(0, 65536))
    elif name == 'mixed':
        for i in range(2):
            conn.sendall(payload(i * 32768, 32768) + resize(i * 1024, 1024))


def run(monitor, image, name):
    with socket.socket() as listener:
        listener.bind(('127.0.0.1', 0))
        listener.listen(1)
        listener.settimeout(10)
        cmd = [monitor, image, '--capture', '15', '--console',
               str(listener.getsockname()[1]), '24', '80', '4096']
        with subprocess.Popen(cmd, stdout=subprocess.PIPE, stderr=subprocess.STDOUT) as proc:
            try:
                with listener.accept()[0] as conn:
                    conn.settimeout(10)
                    if conn.recv(1) != b'!':
                        raise ValueError(('missing terminal ready marker', name))
                    conn.setsockopt(socket.IPPROTO_TCP, socket.TCP_NODELAY, 1)
                    send(conn, name)
                    report = proc.communicate(timeout=20)[0]
                    if proc.returncode or conn.recv(1):
                        raise ValueError((name, proc.returncode, report[-500:]))
                    return report
            finally:
                if proc.poll() is None:
                    proc.kill()
                    proc.communicate()


def verify(name, report, cpus):
    from arm_session_check import capture
    from session_writes import monitor_returns
    header, code, out, err = capture(report.replace(b'\r\n', b'\n'))
    if (code, out, err) != (0, b'', b''):
        raise ValueError((name, code, out[:160], err[:160]))
    count = sum(monitor_returns(header, cpus)) - cpus
    # Full-ring cases can require different numbers of wakes depending on
    # scheduling. The guest checks every byte and the final window size.
    if count < 1 or (name in ('none', 'resize', 'input') and count != 1):
        raise ValueError(('unexpected console returns', name, count))
    # The ring holds 512 events. After each event-space wake it must fill
    # again before the next one. The final window has no waiting producer.
    if name == 'events' and count > 1 + (2048 - 1) // (4096 // 8):
        raise ValueError(('per-event kicks on full ring', count))
    print(name, 'nonterminal returns', count)


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument('--kernel', type=Path, required=True)
    parser.add_argument('--monitor', type=Path, required=True)
    parser.add_argument('--cpus', type=int, required=True)
    args = parser.parse_args()
    with tempfile.TemporaryDirectory() as tmp:
        folder = Path(tmp)
        image = folder / 'console.ram'
        for name, ram in prepare(folder, args.kernel):
            image.write_bytes(ram)
            verify(name, run(args.monitor, image, name), args.cpus)


if __name__ == '__main__':
    main()
