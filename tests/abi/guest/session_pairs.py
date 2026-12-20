# SPDX-License-Identifier: GPL-3.0-or-later
"""Replay the same Session input on two product kernels in alternating order."""
import argparse
import csv
import hashlib
import re
import struct
import subprocess
import tempfile
from pathlib import Path

from arm_session_smp import (CASES, build_probes, capture, filesystem, launch, pack,
                             payload, scripts, verify_cpus)


def run(monitor, ram, expected, cpus, rotate):
    result = subprocess.run([monitor, ram, '--capture'], timeout=25, capture_output=True, check=True)
    header, code, body, err = capture(result.stdout)
    if (code, body, err) != (*expected, b''):
        raise ValueError((code, body[:80], err[:80]))
    verify_cpus(header, cpus, rotate)
    return int(re.search(rb'\bns=(\d+)', header)[1])


def workload(name, folder, rootfs):
    if name == 'rights':
        return build_probes(folder, False, ('session_rights',))[0].read_bytes(), (0, b'')
    if name == 'pipeline':
        data = launch(filesystem(rootfs), ['/bin/sh', '-c', scripts()[name]],
                      ['PATH=/bin:/usr/bin'], b'')
        return data, (0, b'129\n' * 8 + b'256\n')
    mode, waves, rounds, status = CASES[name]
    data = bytearray(payload(folder, threads=True).read_bytes())
    struct.pack_into('<III', data, data.index(b'M5thread') + 8, waves, rounds, mode)
    return bytes(data), (status, b'')


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    for item in ('before', 'after', 'monitor', 'csv'):
        parser.add_argument('--' + item, required=True, type=Path)
    parser.add_argument('--rootfs', type=Path, help='Alpine archive for the pipeline case')
    parser.add_argument('--pairs', type=int, default=60)
    parser.add_argument('--cpus', type=int, default=4)
    parser.add_argument('--case', action='append', choices=['rights', 'pipeline', 'threads', 'rotate'])
    args = parser.parse_args()
    if args.pairs < 1:
        parser.error('expected a positive pair count')
    cases = args.case or ['rights', 'pipeline']
    if 'pipeline' in cases and not args.rootfs:
        parser.error('pipeline requires --rootfs')
    failures = 0
    with tempfile.TemporaryDirectory() as temp, args.csv.open('x', newline='') as output:
        folder = Path(temp)
        writer = csv.writer(output, lineterminator='\n')
        writer.writerow(['case', 'pair', 'first', 'before_ns', 'after_ns'])
        for name in cases:
            data, expected = workload(name, folder, args.rootfs)
            print(name, 'input SHA-256', hashlib.sha256(data).hexdigest(), flush=True)
            images = [folder / 'before.ram', folder / 'after.ram']
            for path, kernel in zip(images, (args.before, args.after)):
                path.write_bytes(pack(kernel, data))
            for i in range(args.pairs):
                pair = [None, None]
                for j in (i % 2, 1 - i % 2):
                    try:
                        pair[j] = run(args.monitor.resolve(), images[j], expected, args.cpus,
                                      name == 'rotate')
                    except (ValueError, subprocess.SubprocessError) as error:
                        print(name, i + 1, j, error, flush=True)
                        failures += 1
                writer.writerow([name, i + 1, ('before', 'after')[i % 2], *pair])
                output.flush()
    if failures:
        raise SystemExit(f'{failures} failed launches')


if __name__ == '__main__':
    main()
