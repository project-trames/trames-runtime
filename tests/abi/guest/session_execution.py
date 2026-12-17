#!/usr/bin/env python3
# SPDX-License-Identifier: GPL-3.0-or-later
"""Build and compare one freestanding Linux probe on both desktop deployments."""
import argparse
import hashlib
import json
import os
from pathlib import Path
import statistics
import subprocess
import tarfile
import tempfile
import time

PROBE = '/session-execution'


def fixture(rootfs, output, amd64):
    from session_probes import build_probes
    with tempfile.TemporaryDirectory() as tmp:
        probe, = build_probes(Path(tmp), amd64, ('session_execution',))
        with tarfile.open(rootfs) as source, tarfile.open(output, 'x:gz') as target:
            for f in source:
                if f.name.lstrip('./') == PROBE[1:]:
                    raise ValueError('fixture already contains probe')
                target.addfile(f, source.extractfile(f) if f.isfile() else None)
            target.add(probe, '.' + PROBE)
        print('probe SHA256', hashlib.sha256(probe.read_bytes()).hexdigest())


def decode(output):
    rows = {}
    flags = {}
    for line in output.splitlines():
        key, pages, count, value = line.split()
        pages, count, value = int(pages), int(count), int(value)
        if count == 0:
            if pages or key in flags or key not in ('cpuid_1_ecx', 'cpuid_7_ebx', 'xcr0'):
                raise ValueError(line)
            flags[key] = value
        else:
            ident = f'{key}/{pages}'
            if ident in rows or value <= 0:
                raise ValueError(line)
            rows[ident] = (count, value)
    expected = {'scalar/0': 64000000}
    for size in (16, 512, 4096):
        for kind in ('anon', 'memfd'):
            for test, count in [('touch', size), ('read', size), ('getpid', 2048),
                                ('initial_pair', 1), ('clean_pair', 8), ('write_pair', 8)]:
                expected[f'{kind}_{test}/{size}'] = count
    if {k: v[0] for k, v in rows.items()} != expected:
        raise ValueError('incomplete timing series')
    if flags:
        osxsave = flags['cpuid_1_ecx'] & (1 << 27)
        if ('xcr0' in flags) != bool(osxsave) or 'cpuid_7_ebx' not in flags:
            raise ValueError('incomplete x86 feature profile')
    return dict(features=flags, ns_per_op={k: v / count for k, (count, v) in rows.items()})


def compare(args):
    args.output.mkdir(parents=True)
    base = [str(args.runner.resolve()), 'env', 'run', args.environment, '--kernel']
    commands = {
        'guest': base + ['guest', '--offline', '--cpus', str(args.cpus),
                         '--memory-mib', str(args.memory_mib)],
        'hosted': base + ['hosted'] + (['--no-pty'] if os.name == 'nt' else []),
    }
    trials = []
    for i in range(args.rounds):
        for mode in list(commands)[::(-1 if i % 2 else 1)]:
            print('running', i + 1, mode, flush=True)
            dest = args.output / f'{i+1:02}-{mode}'
            start = time.monotonic()
            with dest.with_suffix('.txt').open('wb') as out, dest.with_suffix('.err').open('wb') as err:
                subprocess.run(commands[mode] + ['--', PROBE], stdin=subprocess.DEVNULL,
                               stdout=out, stderr=err, check=True, timeout=120)
            elapsed = time.monotonic() - start
            row = decode(dest.with_suffix('.txt').read_text())
            trials.append(dict(pair=i+1, mode=mode, elapsed_s=elapsed, **row))
            (args.output / 'probe.json').write_text(json.dumps(trials, indent=2))
    print('nanoseconds per operation     Guest       Hosted')
    for key in trials[0]['ns_per_op']:
        medians = [statistics.median(t['ns_per_op'][key] for t in trials if t['mode'] == mode)
                   for mode in commands]
        print(f'{key:25} {medians[0]:12.2f} {medians[1]:12.2f}')


if __name__ == '__main__':
    cli = argparse.ArgumentParser(description=__doc__)
    sub = cli.add_subparsers(dest='command', required=True)
    build = sub.add_parser('fixture')
    build.add_argument('rootfs', type=Path)
    build.add_argument('output', type=Path)
    build.add_argument('--amd64', action='store_true')
    run = sub.add_parser('compare', help='stopped test environment with Hosted resources preconfigured')
    run.add_argument('runner', type=Path)
    run.add_argument('environment')
    run.add_argument('output', type=Path)
    run.add_argument('--rounds', type=int, default=5)
    run.add_argument('--cpus', type=int, default=4)
    run.add_argument('--memory-mib', type=int, default=2048)
    opts = cli.parse_args()
    if opts.command == 'fixture':
        fixture(opts.rootfs, opts.output, opts.amd64)
    elif min(opts.rounds, opts.cpus, opts.memory_mib) <= 0:
        cli.error('counts must be positive')
    else:
        compare(opts)
