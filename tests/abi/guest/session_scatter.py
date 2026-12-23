#!/usr/bin/env python3
# SPDX-License-Identifier: GPL-3.0-or-later
"""Build a fragmentation test Session, then check normal Linux fault recovery."""
import argparse
from pathlib import Path
import re
import subprocess
import tempfile

from arm_session import build, pack
from arm_session_check import capture
from session_probes import build_probes


def verify(data, *, amd64=None):
    header, code, out, err = capture(data)
    if (code, out, err) != (0, b'', b''):
        raise ValueError(('user recovery', code, out[:160], err[:160]))
    row = re.search(rb'^KMAP mapped=(\d+) unmapped=(\d+) tables=(\d+)$', header, re.M)
    if not row:
        raise ValueError('missing kernel mappings')
    mapped, unmapped, tables = map(int, row.groups())
    if mapped != unmapped or mapped < 2 * 513 * (8 * 4 + 1) or not tables:
        raise ValueError(('incomplete fragmentation test', row.groups()))
    frames = re.search(rb'^STACK_FRAMES dormant=(\d+) initial=(\d+) peak=(\d+)$', header, re.M)
    if not frames:
        raise ValueError('missing kernel stack resident pages')
    dormant, initial, peak = map(int, frames.groups())
    # Even if every successful request uses fresh VA, it needs at most
    # two new leaf tables. Allow the failed full-grant request and parent
    # directories as well. Repeatedly losing a race must not populate
    # gigabytes of empty tables for this small workload.
    # Each dormant stack reserves 64 interior pages and two guards.
    if tables > 2 * (mapped // 513) + 128 // 2 + 2 + (66 * dormant + 511) // 512:
        raise ValueError(('excessive page-table growth', row.groups()))
    stack = re.search(rb'^TASK_STACK bytes=(\d+) written=(\d+) released=(\d+)$', header, re.M)
    if not stack:
        raise ValueError('missing task stack diagnostics')
    capacity, written, released = map(int, stack.groups())
    if not 0 < written < capacity or released < dormant + 2:
        raise ValueError(('task stack coverage', stack.groups()))
    if dormant * capacity < 128 << 20 or initial != dormant * 4096 or not 4096 < peak < capacity:
        raise ValueError(('task stack residency', frames.groups()))
    if amd64 is not None:
        hits, aliases = re.findall(rb'^TLB .* hits=(\d+) .* aliases=(\d+) ', header, re.M)[0]
        if not int(hits) or bool(int(aliases)) != amd64:
            raise ValueError(('missing retained alias synchronization', hits, aliases))
    print(header.decode().strip())


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument('--amd64', action='store_true')
    parser.add_argument('--retained', action='store_true',
                        help='withdraw a live supervisor alias on the first same-mm reuse')
    action = parser.add_mutually_exclusive_group(required=True)
    action.add_argument('--image', type=Path)
    action.add_argument('--monitor', type=Path)
    action.add_argument('--verify', type=Path)
    args = parser.parse_args()
    alias_check = args.amd64 if args.retained else None
    if args.verify:
        return verify(args.verify.read_bytes(), amd64=alias_check)
    with tempfile.TemporaryDirectory() as tmp:
        folder = Path(tmp)
        kernel = build(folder, args.amd64, 4, scatter_probe=True, write_probe=args.retained)
        probe, = build_probes(folder, args.amd64, ('session_pressure',))
        image = args.image or folder / 'scatter.ram'
        image.write_bytes(pack(kernel, probe.read_bytes(), 128 << 20))
        if args.monitor:
            run = subprocess.run([args.monitor.resolve(), image, '--capture', '30'],
                                 capture_output=True, timeout=35)
            if run.returncode:
                raise ValueError((run.returncode, run.stdout[:600], run.stderr[:600]))
            verify(run.stdout, amd64=alias_check)


if __name__ == '__main__':
    main()
