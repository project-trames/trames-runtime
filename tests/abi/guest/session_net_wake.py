#!/usr/bin/env python3
# SPDX-License-Identifier: GPL-3.0-or-later
"""Check gateway and stream notifications with a private, offline test network."""
import argparse
from pathlib import Path
import re
import socket
import struct
import subprocess
import tempfile
import time


def prepare(folder, kernel):
    from arm_session import launch, pack, sized
    from session_probes import build_probes
    with kernel.open('rb') as source:
        source.seek(18)
        machine, = struct.unpack('<H', source.read(2))
    probe, = build_probes(folder, machine == 62, ['session_net_wake'])
    root = sized(b'probe') + struct.pack('<QQQqQ', 0o755, 0, 0, 0, 1) + sized(probe.read_bytes())
    yield 'init', pack(kernel, launch(root, ['/probe'], [], b''))
    boot = pack(kernel, b'')
    yield 'boot', boot
    for name in ('idle', 'dns'):
        login = b'TRAMESD3' + struct.pack('<3Q', 0, 0, 0) + sized(b'/')
        request = login + launch(b'', ['/probe', name], [], b'', reopen=True)[8:]
        cpus, = struct.unpack_from('<Q', boot, 0x100000 + 16 * 8)
        ram, = struct.unpack_from('<Q', boot, 0x100000 + 2 * 8)
        yield name, struct.pack('<3Q', cpus, ram, len(request)) + request
    for name in ('spaced', 'burst'):
        yield name, pack(kernel, launch(root, ['/probe', name], [], b''))


def frame(i):
    ethernet = bytes.fromhex('025472610002 025472610001 0800')
    ip = bytearray.fromhex('4500 003c 0000 0000 4011 0000 0a000001 0a000002')
    total = sum(struct.unpack('!10H', ip))
    struct.pack_into('!H', ip, 10, 65535 - (total >> 16) - (total & 65535))
    udp = struct.pack('!4H', 16384, 16385, 40, 0) + bytes(range(i, i + 32))
    packet = ethernet + ip + udp
    return struct.pack('!I', len(packet)) + packet


def stream(monitor, image, name):
    with socket.socket() as tty, socket.socket() as net:
        for listener in (tty, net):
            listener.bind(('127.0.0.1', 0))
            listener.listen(1)
            listener.settimeout(10)
        cmd = [monitor, image, '--capture', '15', '--net-stream',
               str(net.getsockname()[1]), '8' if name == 'burst' else '256',
               '--console', str(tty.getsockname()[1]), '24', '80', '4096']
        with subprocess.Popen(cmd, stdout=subprocess.PIPE, stderr=subprocess.STDOUT) as proc:
            try:
                with tty.accept()[0] as console, net.accept()[0] as conn:
                    console.settimeout(10)
                    if console.recv(1) != b'!':
                        raise ValueError(('missing ready marker', name))
                    conn.setsockopt(socket.IPPROTO_TCP, socket.TCP_NODELAY, 1)
                    if name == 'burst':
                        conn.sendall(b''.join(frame(i) for i in range(128)))
                    else:
                        for i in range(32):
                            conn.sendall(frame(i))
                            time.sleep(.005)
                    report = proc.communicate(timeout=20)[0]
                    if proc.returncode:
                        raise ValueError((name, proc.returncode, report[-500:]))
                    return report
            finally:
                if proc.poll() is None:
                    proc.kill()
                    proc.communicate()


def run(monitor, folder, get):
    image = folder / 'net.ram'
    disk = folder / 'volume'
    image.write_bytes(get('init'))
    subprocess.run([monitor, image, '--capture', '15', '--init-disk', disk],
                   capture_output=True, timeout=20, check=True)
    image.write_bytes(get('boot'))
    for name in ('plain', 'idle', 'dns'):
        request = get('idle' if name == 'plain' else name)
        result = subprocess.run([monitor, image, '--launch', '--disk', disk],
                                input=request + (b'' if name == 'plain' else b'N'),
                                stdout=subprocess.PIPE, stderr=subprocess.STDOUT, timeout=20)
        if result.returncode:
            raise ValueError((name, result.returncode, result.stdout[-500:]))
        yield name, result.stdout
    for name in ('spaced', 'burst'):
        image.write_bytes(get(name))
        yield name, stream(monitor, image, name)


def verify(name, report, cpus):
    from arm_session_check import capture
    from session_writes import monitor_returns
    header, code, out, err = capture(report.replace(b'\r\n', b'\n'))
    if (code, out, err) != (0, b'', b''):
        raise ValueError((name, code, out[:160], err[:160]))
    total = sum(monitor_returns(header, cpus)) - cpus
    disks = re.findall(rb'^DISK op=\d+ calls=(\d+) requested=\d+ errors=(\d+)$', header, re.M)
    stream_case = name in ('spaced', 'burst')
    if bool(disks) == stream_case or any(int(errors) for _, errors in disks):
        raise ValueError(('invalid volume counters', name, disks))
    disk = sum(int(n) for n, _ in disks)
    network = total - disk - int(stream_case)  # one terminal readiness marker
    frames = re.findall(rb'^Ethernet rx=(\d+) tx=(\d+)$', header, re.M)
    if name == 'plain':
        if frames or network:
            raise ValueError(('unattached network', frames, network))
        return total, disk, 0, 0, network
    row, = frames
    rx, tx = map(int, row)
    if name == 'dns':
        # Each query waits for its own reply. Neighbor discovery can add
        # traffic. Every doorbell must correspond to an actual transmission.
        valid = rx >= 32 and tx >= 32 and 0 < network <= tx
    else:
        valid = tx == 0 and rx == {'idle': 0, 'spaced': 32, 'burst': 128}[name]
        # No frame can wait for a descriptor until the initial 8 are used.
        valid &= 0 <= network <= (rx - 8 if name == 'burst' else 0)
    if not valid:
        raise ValueError(('unexpected network returns', name, network, rx, tx))
    return total, disk, rx, tx, network


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument('--kernel', type=Path, required=True)
    parser.add_argument('--monitor', type=Path, required=True,
                        help='build with SESSION_DISK_STATS, SESSION_NET_STATS, '
                             'SESSION_DISK, SESSION_CONSOLE and SESSION_STREAM')
    parser.add_argument('--cpus', type=int, required=True)
    args = parser.parse_args()
    with tempfile.TemporaryDirectory() as tmp:
        folder = Path(tmp)
        images = dict(prepare(folder, args.kernel))
        for name, result in run(args.monitor, folder, images.__getitem__):
            print(name, 'nonterminal disk rx tx network', *verify(name, result, args.cpus))


if __name__ == '__main__':
    main()
