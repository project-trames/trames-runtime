#!/usr/bin/env python3
# SPDX-License-Identifier: GPL-3.0-or-later
"""Measure TCP/UDP library throughput, RTT and UDP burst delivery.

CSV goes to stdout; build/progress messages go to stderr. Incomplete TCP drains
are explicitly marked in the CSV. Uses existing caches, pinned dependencies and
production release options. No guest executor or physical NIC is involved.
"""
import argparse
import json
import math
import os
from pathlib import Path
import shutil
import subprocess
import tempfile

parser = argparse.ArgumentParser(description=__doc__)
parser.add_argument('samples', nargs='?', type=int, default=3, help='samples per case (default: 3)')
parser.add_argument('seconds', nargs='?', type=float, default=0.5,
                    help='bulk-send window per sample. For gateway downloads each unit selects 4096 chunks of 64 KiB per stream')
parser.add_argument('rtt_iterations', nargs='?', type=int, default=2000, help='timed echoes per RTT sample')
parser.add_argument('--filter', default='',
                    help='path:protocol:test:flows[:bytes], e.g. gateway_nat:tcp:download:4 for four downloads or cross_process_wire:tcp:mixed:4 for four bulk streams plus a 64-byte RTT probe')
parser.add_argument('--runtime', type=Path, help='build the same fixture against another local Runtime checkout')
parser.add_argument('--allocator', choices=('system', 'bomalloc'), default='system',
                    help='select the benchmark allocator for both endpoints (default: system)')
parser.add_argument('--allocations', action='store_true', help='profile one warmed-up 64 B UDP transfer per sample, without timing')
mode = parser.add_mutually_exclusive_group()
mode.add_argument('--check-only', action='store_true', help='run Clippy without measurements')
mode.add_argument('--build-only', action='store_true', help='build and print the executable path without running')
parser.add_argument('--target', help='optional Rust build target (use --build-only when cross-compiling)')
args = parser.parse_args()
if args.samples < 1 or args.rtt_iterations < 1 or not math.isfinite(args.seconds) or args.seconds <= 0:
    parser.error('samples, seconds and rtt_iterations must be positive finite values')

if args.allocations and args.filter:
    parser.error('--allocations measures a fixed local UDP case')
root = Path(__file__).resolve().parents[1]
source = args.runtime.resolve() if args.runtime else root
if not (source / 'crates/trames-net/Cargo.toml').is_file():
    parser.error('expected a Runtime checkout')
bo = source / 'vendor/bomalloc/crates/bomalloc'
has_bomalloc = (bo / 'Cargo.toml').is_file()
if args.allocator == 'bomalloc' and not has_bomalloc:
    parser.error('the selected Runtime checkout does not vendor bomalloc')
bo_dep = 'bomalloc={path=' + json.dumps(str(bo)) + ',optional=true}\n' if has_bomalloc else ''
bo_feature = '["dep:bomalloc"]' if has_bomalloc else '[]'
with tempfile.TemporaryDirectory(prefix='trames-ethernet-bench-') as tmp:
    project = Path(tmp)
    (project / 'src').mkdir()
    (project / 'Cargo.toml').write_text(
        '[package]\nname="trames-ethernet-bench"\nversion="0.1.0"\nedition="2024"\n'
        f'[features]\nallocation-profile=[]\nwire-queues=[]\ntcp-counters=[]\nbomalloc={bo_feature}\n[dependencies]\n{bo_dep}'
        'trames-net={path=' + json.dumps(str(source / 'crates/trames-net')) + '}\n'
        'trames-shared={path=' + json.dumps(str(source / 'crates/trames-shared')) + '}\n'
        'socket2="=0.6.1"\n'
        '[profile.release]\noverflow-checks=true\nlto="thin"\n'
    )
    if (source / 'vendor/smoltcp').is_dir():
        with (project/'Cargo.toml').open('a') as out:
            print('[patch.crates-io]', file=out)
            print('smoltcp={path=' + json.dumps(str(source / 'vendor/smoltcp')) + '}', file=out)
    shutil.copy2(source / 'Cargo.lock', project / 'Cargo.lock')
    shutil.copy2(root / 'tests/fixtures/ethernet-throughput.rs', project / 'src/main.rs')
    shutil.copy2(root / 'tests/fixtures/ethernet-process.rs', project / 'src/ethernet_process.rs')
    shutil.copy2(root / 'tests/fixtures/ethernet-allocations.rs', project / 'src/ethernet_allocations.rs')
    env = dict(os.environ)
    env.setdefault('CARGO_TARGET_DIR', str(root / 'target'))
    common = ['--manifest-path', str(project / 'Cargo.toml'), '--release', '--offline']
    if (source / 'crates/trames-net/src/virtualnet/wire_tcp.rs').is_file():
        common += ['--features', 'wire-queues']
    if 'pub fn transport_counters(' in (source / 'crates/trames-net/src/lib.rs').read_text():
        common += ['--features', 'tcp-counters']
    if args.allocator == 'bomalloc':
        common += ['--features', 'bomalloc']
    if args.allocations:
        common += ['--features', 'allocation-profile']
    if args.target:
        common += ['--target', args.target]
    if args.check_only or os.environ.get('TRAMES_BENCH_CLIPPY') == '1':
        subprocess.run(['cargo', 'clippy', *common, '--', '-D', 'warnings'],
                       cwd=root, env=env, check=True)
    if args.build_only:
        subprocess.run(['cargo', 'build', *common], cwd=root, env=env, check=True)
        target = Path(env['CARGO_TARGET_DIR'])
        if args.target:
            target /= args.target
        suffix = '.exe' if 'windows' in (args.target or os.environ.get('OS', '').lower()) else ''
        print(target / 'release' / ('trames-ethernet-bench' + suffix))
    elif not args.check_only:
        subprocess.run(['cargo', 'run', *common, '--', str(args.samples), str(args.seconds),
                        str(args.rtt_iterations), args.filter, *(['--allocations'] if args.allocations else [])], cwd=root, env=env, check=True)
