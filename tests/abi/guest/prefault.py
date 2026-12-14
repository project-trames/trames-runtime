#!/usr/bin/env python3
# SPDX-License-Identifier: GPL-3.0-or-later
"""Compare the first and second half of one physical pool, including prep cost."""
import argparse
import json
from pathlib import Path
import re
from statistics import median
import struct
import sys
import tempfile

sys.path.insert(0, str(Path(__file__).resolve().parent))
from memory import invoke, unpack


def order():
    # Each configuration occupies each startup position once. Both builds
    # use identical transforms of the same guest-memory ELF.
    cases = [('A', 0), ('B', 512), ('A', 256), ('B', 0), ('A', 512), ('B', 256)]
    for i in range(len(cases)):
        yield from cases[i:] + cases[:i]


def measure(runner, images):
    with tempfile.TemporaryDirectory() as tmp:
        path = Path(tmp) / 'prepare.ram'
        for name, pages in order():
            ram = bytearray(images[name == 'B'].read_bytes())
            if ram.count(b'M4memory' + bytes(4)) != 1:
                raise ValueError('requires the default memory.ram workload')
            struct.pack_into('<Q', ram, 0x11f018, pages)
            path.write_bytes(ram)
            text = invoke(runner, path, 0x4d350000)
            ns, host = map(int, re.findall(r'^CLOCK (\d+) (\d+)$', text, re.M)[0])
            prepared, ticks = map(int, re.findall(r'^PREPARE (\d+) (\d+)$', text, re.M)[0])
            data = bytes.fromhex(re.findall(r'^OUTPUT ([0-9a-f]+)$', text, re.M)[0])
            samples = unpack(data)
            if prepared != pages or (ticks + sum(samples)) > host * 1.01:
                raise ValueError('invalid pool preparation or clock record')
            print(json.dumps([name, pages, ns, host, ticks, samples]), flush=True)


def summarize(path):
    rows = [json.loads(line) for line in path.read_text().splitlines() if line.startswith('[')]
    if [(r[0], r[1]) for r in rows] != list(order()):
        raise ValueError('incomplete or out-of-order runs')
    groups = {}
    for name, pages, ns, host, prepare, samples in rows:
        if (min(host, ns, *samples) <= 0 or len(samples) != 45 or
                bool(prepare) != bool(pages) or prepare + sum(samples) > host * 1.01):
            raise ValueError('invalid TSC samples')
        scale = ns / host
        first = [x * scale / 256 for x in samples[:3]]
        groups.setdefault((name, pages), []).append([
            prepare * scale / 1e6, *first,
            (prepare + sum(samples[:4])) * scale / 1e6, ns / 1e6])
    print('build pages prep_ms read_ns promote_ns direct_ns prep+first_loops_ms vcpu_ms')
    for key, group in sorted(groups.items()):
        print(*key, *(f'{median(col):.3f}' for col in zip(*group)))


if __name__ == '__main__':
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument('--log', type=Path)
    parser.add_argument('paths', nargs='*', type=Path, help='runner integer.ram simd.ram')
    args = parser.parse_args()
    if args.log:
        summarize(args.log)
    elif len(args.paths) == 3:
        measure(args.paths[0].resolve(), args.paths[1:])
    else:
        parser.error('expected runner and two memory.ram images')
