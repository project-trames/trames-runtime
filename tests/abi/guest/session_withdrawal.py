#!/usr/bin/env python3
# SPDX-License-Identifier: GPL-3.0-or-later
"""Run the same active-translation withdrawal ELF on Linux and Session."""
import argparse
import hashlib
import json
from pathlib import Path
import struct
import subprocess
import tempfile

from arm_session import pack
from arm_session_check import capture
from session_handoff import configure, counters
from session_probes import build_probes
from session_writes import verify_monitor_returns


VMA_CASES = ('replace', 'hole', 'reserve', 'brk', 'move')
MOVE_CASES = ('siblings', 'distant', 'failed', 'shrink', 'expand')


def cases(cpus, rounds, *, lifecycle=False, relocation=False):
    if cpus < 2 or not 1 <= rounds < 2**32 - 1:
        raise ValueError('need at least two CPUs and a positive round count')
    if lifecycle or relocation:
        for mode, name in enumerate(MOVE_CASES if relocation else VMA_CASES):
            yield name, (mode, 1, rounds)
        return
    peers = min(3, cpus - 1)
    yield 'discard', (0, 1, rounds)
    if peers > 1:
        yield 'readers', (0, peers, rounds)
        yield 'overlap', (4, peers, rounds)
    for mode, name in enumerate(('ro', 'none', 'unmap'), start=1):
        yield 'active_' + name, (mode, peers, 1)


def probes(folder, amd64, cpus, rounds, *, lifecycle=False, relocation=False):
    if relocation:
        program, tag = 'session_relocation', b'MMmove!!'
    elif lifecycle:
        program, tag = 'session_vma', b'MMreuse!'
    else:
        program, tag = 'session_withdrawal', b'MMactive'
    binary, = build_probes(folder, amd64, (program,), strip=True)
    source = binary.read_bytes()
    for name, params in cases(cpus, rounds, lifecycle=lifecycle, relocation=relocation):
        yield name, configure(source, tag, *params)


def measure(name, status, out, err, params):
    relocation = name in MOVE_CASES
    if status or err or len(out) != (40 if relocation else 24):
        raise ValueError((name, 'exit', status, 'stdout', out[:48], 'stderr', err[:100]))
    count, wall, cpu = struct.unpack_from('<3Q', out)
    if count != params[2]:
        raise ValueError((name, 'incomplete withdrawal', count, params))
    result = dict(rounds=count, readers=params[1], wall_ns=wall, issuer_cpu_ns=cpu)
    if relocation:
        simple, reinstall = struct.unpack_from('<2q', out, 24)
        if name == 'failed':
            target = (1 << 40) + 5 * 4096
            if simple not in (-14, target) or reinstall not in (-17, target):
                raise ValueError((name, 'unexpected sparse move', simple, reinstall))
            result.update(simple_move=simple, target_retained=reinstall == -17)
        elif simple or reinstall:
            raise ValueError((name, 'unexpected move result', simple))
    return result


def verify(data, name, cpus, rounds, *, baseline=False, product=False):
    params = dict(cases(cpus, rounds, lifecycle=name in VMA_CASES, relocation=name in MOVE_CASES))[name]
    header, code, out, err = capture(data)
    row = measure(name, code, out, err, params)
    if name == 'failed' and (row['simple_move'] != -14 or row['target_retained']):
        raise ValueError('unexpected change to the shared Linux 6.12 mremap ABI')
    if product:
        if b'\nTLB ' in header:
            raise ValueError('timing requires a production image')
        return row
    verify_monitor_returns(header, cpus)
    tlb = counters(header, b'TLB')
    edits = counters(header, b'MAPPINGS')
    if tlb['first'] != tlb['detach'] or tlb['retired'] != tlb['freed']:
        raise ValueError((name, 'leaked tables', tlb))
    if not baseline and name == 'discard' and rounds >= 8 and edits['edits'] < rounds // 2:
        raise ValueError((name, 'concurrent edits repeatedly joined the mm', edits))
    row.update(tlb=tlb, mappings=edits, roots=counters(header, b'ROOTS'),
               admission=counters(header, b'ADMISSION'))
    return row


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument('--cpus', required=True, type=int)
    parser.add_argument('--amd64', action='store_true')
    parser.add_argument('--rounds', type=int, default=128)
    parser.add_argument('--kernel', type=Path)
    parser.add_argument('--baseline', action='store_true')
    family = parser.add_mutually_exclusive_group()
    family.add_argument('--lifecycle', action='store_true', help='replace, reserve, unmap, brk and mremap')
    family.add_argument('--relocation', action='store_true', help='paired withdrawal, failure and growth')
    parser.add_argument('--product', action='store_true')
    mode = parser.add_mutually_exclusive_group(required=True)
    mode.add_argument('--native', action='store_true')
    for option in ('elf', 'images', 'monitor', 'verify'):
        mode.add_argument('--' + option, type=Path)
    args = parser.parse_args()
    if (args.images or args.monitor) and not args.kernel:
        parser.error('provide --kernel for a Guest run')
    selection = dict(lifecycle=args.lifecycle, relocation=args.relocation)
    configs = dict(cases(args.cpus, args.rounds, **selection))

    def report(name, raw):
        return verify(raw, name, args.cpus, args.rounds,
                      baseline=args.baseline, product=args.product)

    if args.verify:
        for name in configs:
            result = report(name, (args.verify / (name + '.out')).read_bytes())
            print(json.dumps(dict(case=name, **result)))
        return
    with tempfile.TemporaryDirectory() as tmp:
        work = Path(tmp)
        folder = args.elf or args.images or work
        folder.mkdir(exist_ok=True, parents=True)
        for name, elf in probes(work, args.amd64, args.cpus, args.rounds, **selection):
            result = {}
            if args.elf or args.native:
                binary = folder / name
                binary.write_bytes(elf)
                binary.chmod(0o700)
                if args.native:
                    p = subprocess.run([binary], capture_output=True, timeout=30)
                    result = measure(name, p.returncode, p.stdout, p.stderr, configs[name])
            else:
                image = folder / (name + '.ram')
                ram = pack(args.kernel, elf)
                count, = struct.unpack_from('<Q', ram, 0x100000 + 128)
                if count != args.cpus:
                    raise ValueError(('CPU count', count, args.cpus))
                image.write_bytes(ram)
                if args.monitor:
                    raw = subprocess.check_output([args.monitor, image, '--capture', '25'], timeout=30)
                    result = report(name, raw)
            print(json.dumps(dict(case=name, sha256=hashlib.sha256(elf).hexdigest(), **result)),
                  flush=True)


if __name__ == '__main__':
    main()
