#!/usr/bin/env python3
# SPDX-License-Identifier: GPL-3.0-or-later
"""Compare identical launches with different numbers of file passes."""
import argparse
from pathlib import Path
import re
import struct
import subprocess
import tempfile

from arm_session import launch, pack, sized
from arm_session_check import capture
from session_probes import build_probes


def file(name, data):
    return sized(name.encode()) + struct.pack('<QQQqQ', 0o755, 0, 0, 0, 1) + sized(data)


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument('kernel', type=Path)
    parser.add_argument('--monitor', type=Path, required=True)
    parser.add_argument('--counters', action='store_true',
                        help='require a file_probe kernel and verify memory-operation checkpoint counts')
    args = parser.parse_args()
    with tempfile.TemporaryDirectory() as tmp:
        folder = Path(tmp)
        amd64 = struct.unpack_from('<H', args.kernel.read_bytes(), 18)[0] == 62
        reads, peers, writes = build_probes(folder, amd64, (
            'session_file_reads', 'session_file_peers', 'session_file_writes'))
        data = b''.join(bytes([(i + 1) % 256]) * 4096 for i in range(513))
        files = file('control', b'C' * 4096) + file('data', data)
        image = folder / 'file.ram'

        def run(probe, tag, expected=b''):
            fs = file('app', probe.read_bytes()) + files
            image.write_bytes(pack(args.kernel, launch(fs, ['/app', tag], [], b'')))
            result = subprocess.run([args.monitor.resolve(), image, '--capture', '15'],
                                    capture_output=True, timeout=20)
            if result.returncode:
                raise ValueError((tag, result.returncode, result.stdout[-600:], result.stderr[-600:]))
            header, code, out, err = capture(result.stdout)
            if args.counters:
                if out[-32:-24] != b'TRMMAP02':
                    raise ValueError(('missing file probe trailer', tag, code, err[:100]))
                checkpoints, groups, local = struct.unpack('<3Q', out[-24:])
                out = out[:-32]
                print(tag, 'memory_checkpoints', checkpoints, 'groups', groups,
                      'local', local, flush=True)
                if checkpoints:
                    raise ValueError(('unexpected mapping checkpoint', tag, checkpoints))
                if probe == peers and groups != int(tag[:2]):
                    raise ValueError(('extra rendezvous beyond CLONE_VM', tag, groups))
            if code or err or out != expected:
                raise ValueError((tag, code, err[:200], out[:100], header[-240:]))
            # Per-CPU records can precede the aggregate in SMP monitors.
            total, = re.findall(rb'^Session exit=\d+ faults=(\d+)\b', header, re.M)
            faults = int(total)
            rows = re.findall(rb'^CPU \d+ entries=\d+ faults=(\d+)\b', header, re.M)
            if rows and sum(map(int, rows)) != faults:
                raise ValueError(('inconsistent monitor counters', tag, rows, faults))
            print(tag, faults, flush=True)
            return faults

        first = run(writes, 'W1')
        for phase in ('W3', 'G3'):
            again = run(writes, phase)
            if again != first:
                raise ValueError(('shared write refaults', phase, first, again))
        run(writes, 'L1')
        run(writes, 'T1')

        # The counter build also crosses a 64-bit task mask including the caller.
        peers_per_run = (0, 1, 8, 32, 64) if args.counters else (0, 1, 8, 32)
        for n in peers_per_run:
            total = n * (n + 1) // 2
            for op in 'GEFAPSMJXIUYZVDHQ':
                run(peers, f'{n:02}{op}', struct.pack('<QQQ', n, total, total + n))
        for count, pages in ((15, 15), (16, 16), (17, 17), (17, 513),
                             (511, 511), (512, 512), (512, 513)):
            for prot, alias, order in ('RPF', 'XPR', 'RSR', 'XSF'):
                prefix = f'{count:03}{pages:03}{prot}'
                suffix = alias + order
                first = run(reads, prefix + '1N' + suffix)
                for phase in ('2N', '3F', '2A', '2G'):
                    again = run(reads, prefix + phase + suffix)
                    if again != first:
                        raise ValueError(('unexpected total fault delta', prefix, phase,
                                          suffix, again - first))


if __name__ == '__main__':
    main()
