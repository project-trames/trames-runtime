#!/usr/bin/env python3
# SPDX-License-Identifier: GPL-3.0-or-later
"""Validate EL0/EL1 returns, protection faults, task transfers and vector policies."""
import argparse
from pathlib import Path
import re
from statistics import median
import struct
import subprocess
import tempfile

MESSAGE = b'Trames init\n'
TOKEN = b'M5armEL0' + struct.pack('<II', 0, 4096)
# ESR exception class, fault status code and FAR.
DENIED = {
    1: (0x24, 14, 0x400000),  # supervisor block
    2: (0x24, 7, 0x200000),   # PROT_NONE
    3: (0x24, 7, 0x200000),   # after munmap
    4: (0x20, 15, 0x200000),  # UXN
    5: (0x24, 15, 0x201000),  # write after RX
}


def run(runner, image, selector=0, negative=False):
    calls = 4096
    result = subprocess.run([runner, image], capture_output=True, text=True, timeout=8)
    out = result.stdout

    def row(label):
        return tuple(int(v, 0) for v in re.search(rf'^{label} (.*)$', out, re.M)[1].split())

    if result.returncode:
        raise ValueError(f'{selector}: {result.returncode} {out} {result.stderr}')
    code, count, faults, stack, ns = row('RESULT')
    esr, pc, far = row('FAULT')
    output = bytes.fromhex(re.search(r'^OUTPUT (.*)$', out, re.M)[1])
    if not 0 < stack < 65536 or not ns:
        raise ValueError(out)
    if negative:
        if (code, count, faults, output) != (0x4d350063, calls + 10, 7, b''):
            raise ValueError(f'missing Q31 failure: {out}')
    elif selector == 6:
        if ((code, count, faults) != (0x4d350025, calls + 12 + 128 * 256, 7)
                or not output.startswith(MESSAGE) or esr or pc or far):
            raise ValueError(f'bad timing result: {out[:300]}')
        freq, *ticks = struct.unpack('<385Q', output[len(MESSAGE):])
        scale = 1e9 / (256 * freq)
        return [[(ticks[i + offset] - ticks[i]) * scale for i in range(0, 384, 3)]
                for offset in (1, 2)]
    elif selector:
        if (code != 0xbad2 or (esr >> 26, esr & 63, far) != DENIED[selector]
                or bool(esr & 64) != (selector == 5) or output
                or not (pc == far if selector == 4 else 0x180000 <= pc < 0x181000)):
            raise ValueError(f'bad denial {selector}: {out}')
    elif (code, count, faults, output, esr, pc, far) != (0x4d350025, calls + 11, 7, MESSAGE, 0, 0, 0):
        raise ValueError(f'bad user result: {out}')
    return ns, stack


def threads(runner, image, path, negative=False, pause=False):
    token = b'M5thread' + struct.pack('<III', 8, 4, 0)
    data = bytearray(image.with_name('threads.ram').read_bytes())
    if len(data) != 4 << 20 or data.count(token) != 1:
        raise ValueError('bad thread image')
    offset = data.index(token) + 8
    cases = [(1, 4, 1), (1, 4, 3)] if negative else [(1, 0, 1), (8, 4, 1), (1024, 2, 1),
                                         (1, 1024, 1), (1, 0, 2)]
    if pause:
        cases = [(8192, 2, 1)]
    for waves, rounds, mode in cases:
        struct.pack_into('<III', data, offset, waves, rounds, 1 if mode == 3 else mode)
        struct.pack_into('<Q', data, 0x11f010, int(mode == 3))
        path.write_bytes(data)
        command = [runner, path, '--pause'] if pause else [runner, path]
        result = subprocess.run(command, capture_output=True, text=True, timeout=8)
        out = result.stdout
        if result.returncode or 'FAULT 0 0 0\n' not in out or 'OUTPUT \n' not in out:
            raise ValueError(f'threads: {out} {result.stderr}')
        code, calls, faults, stack, ns = (int(v, 0) for v in re.search(r'^RESULT (.*)$', out, re.M)[1].split())
        tasks = tuple(map(int, re.search(r'^TASKS (.*)$', out, re.M)[1].split()))
        if not 0 < stack < 65536 or not ns:
            raise ValueError(out)
        if negative:
            # Per-return damage reaches the first child on its first
            # ERET. Delayed damage reaches the first resumed waiter.
            # All 15 children have been woken but the parent remains
            # parked on clear_tid until the last even child exits.
            expected = (95, (15, 17, 16, 15, 0)) if mode == 3 else (25, (15, 1, 0, 0, 0))
            if (code, faults) != (0x4d350063, 16) or (calls, tasks) != expected:
                raise ValueError(f'undetected cross-thread Q31 damage: {out}')
        elif mode == 2:
            if (code, calls, faults, tasks) != (0xbad6, 8, 0, (0, 0, 1, 0, 0)):
                raise ValueError(f'bad idle termination: {out}')
        else:
            expected = (15 * waves, (32 + 15 * rounds) * waves, 16 * waves, 16 * waves, 15 * waves + 1)
            if ((code, calls, faults) != (0x4d350025, 9 + (117 + 30 * rounds) * waves, 16)
                    or tasks != expected):
                raise ValueError(f'bad task accounting: {out}')
        if pause:
            user, kernel, pending = map(int, re.search(r'^PAUSES (.*)$', out, re.M)[1].split())
            if not (user and kernel and 0 < pending <= kernel):
                raise ValueError(f'missing asynchronous coverage: {out}')
            print('pauses EL0 EL1 EL1_with_waits', user, kernel, pending, flush=True)
        print('threads', waves, rounds, hex(code), calls, stack, ns, *tasks, flush=True)


def pair(runner, image, path, hold=False):
    data = bytearray(image.with_name('threads.ram').read_bytes())
    offset = data.index(b'M5thread') + 8
    cases = [(0, 1024, 2), (0, 64, 128), (4, 4096, 0),
             (5, 256, 0), (6, 256, 0), (7, 256, 0)]
    if hold:
        cases = [(4, 256, 0)]
    for mode, waves, rounds in cases:
        struct.pack_into('<III', data, offset, waves, rounds, mode)
        path.write_bytes(data)
        result = subprocess.run([runner, path, '--smp'], capture_output=True, text=True, timeout=8)
        out = result.stdout
        if result.returncode or 'OUTPUT \n' not in out:
            raise ValueError(f'pair {mode}: {result.returncode} {out} {result.stderr}')
        cpus = [list(map(int, row.split())) for row in re.findall(r'^CPU (.*)$', out, re.M)]
        if len(cpus) != 2 or any(len(r) != 19 or r[0] != i or not 0 < r[1] < 65536 or not r[4]
                                 for i, r in enumerate(cpus)):
            raise ValueError(f'missing vCPU execution: {out}')
        code, calls, faults, _, ns = (int(v, 0) for v in re.search(r'^RESULT (.*)$', out, re.M)[1].split())
        esr, pc, far = (int(v, 0) for v in re.search(r'^FAULT (.*)$', out, re.M)[1].split())
        totals = [sum(values) for values in zip(*cpus)]
        sleeps, kicks = totals[2:4]
        births, switches, waits, wakes, exits, early, migrations = totals[12:]
        # A sleep may be ended by final shutdown instead of a kick.
        if (not ns or calls != totals[4] or faults != totals[5] or abs(sleeps - kicks) > 1
                or any(r[3] > cpus[1-i][2] + 1 for i, r in enumerate(cpus))):
            raise ValueError(f'bad device accounting: {out}')
        if mode == 0:
            if ((code, faults, births, exits) != (0x4d350025, 15, waves * 15, waves * 15 + 1)
                    or waits != wakes or waits < waves or early > waits or not migrations
                    or switches < births or esr or pc or far):
                raise ValueError(f'bad dual-CPU thread transfer: {out}')
        else:
            # The boot CPU never schedules while its peer touches the
            # same page. Both must make progress through real exceptions.
            if (births != 1 or switches != 1 or waits or wakes or early or migrations
                    or cpus[0][12] != 1 or cpus[1][13] != 1 or sleeps > 2 or kicks > 1
                    or not (2 * waves <= faults <= 4 * waves)):
                raise ValueError(f'bad parallel access: {out}')
            if mode == 4:
                if (code, calls, exits, esr, pc, far) != (0x4d350025, waves + 11, 2, 0, 0, 0):
                    raise ValueError(f'bad parallel completion: {out}')
            elif ((code, calls, exits, esr >> 26, far) != (0xbad2, waves + 10, 0, 0x24, 0x200000)
                  or esr & 63 != (15 if mode == 5 else 7) or bool(esr & 64) != (mode == 5)
                  or not 0x180000 <= pc < 0x181000 or cpus[1][8:11] != [esr, pc, far]):
                raise ValueError(f'bad remote revocation: {out}')
        reports = [list(map(int, row.split())) for row in re.findall(r'^HOLD (.*)$', out, re.M)]
        if hold:
            if len(reports) != 2 or [r[0] for r in reports] != [0, 1]:
                raise ValueError(f'no competing page lock: {out}')
            owner, waiter = sorted(reports, key=lambda r: -r[1])
            if owner[1] < 3000000 or any(owner[2:]) or waiter[1] or not all(waiter[2:]):
                raise ValueError(f'bad lock accounting: {out}')
            print('holder', owner[0], 'pause_ns', owner[1], 'wait_ns',
                  round(1e9 * waiter[2] / waiter[3]), flush=True)
        elif reports:
            raise ValueError('unexpected lock interruption')
        print('pair', mode, waves, rounds, calls, faults, switches, waits, early, migrations,
              sleeps, kicks, cpus[0][1], cpus[1][1], ns, flush=True)


def exercise(args, directory):
    if args.native:
        result = subprocess.run([args.native.resolve()], capture_output=True, timeout=8)
        if result.returncode != 37 or result.stdout != MESSAGE:
            raise ValueError(f'bad native execution: {result}')
        native = args.native.resolve().with_name('guest-arm_threads')
        result = subprocess.run([native], capture_output=True, timeout=8)
        if result.returncode != 37 or result.stdout:
            raise ValueError(f'bad native threads: {result}')
        print('native passed', flush=True)
    runner = args.runner.resolve()
    images = [args.integer, args.simd, args.clobber, args.negative]
    data = [path.read_bytes() for path in images]
    if (any(len(b) != 4 << 20 or b.count(TOKEN) != 1 for b in data)
            or len({b[0x11f000:0x170000] for b in data}) != 1):
        raise ValueError('different boot inputs')
    thread_inputs = [p.with_name('threads.ram').read_bytes()[0x11f000:0x170000] for p in images]
    if len(set(thread_inputs)) != 1:
        raise ValueError('different thread programs')
    path = directory / 'test.ram'
    for image, ram in zip(images[:3], data):
        ns, stack = run(runner, image)
        scratch = bytearray(ram)
        for selector in DENIED:
            struct.pack_into('<I', scratch, ram.index(TOKEN) + 8, selector)
            path.write_bytes(scratch)
            run(runner, path, selector)
        print(image, 'passed', ns, stack, len(DENIED), flush=True)
        threads(runner, image, path)
        if args.smp:
            pair(runner, image, path)
        if args.hold and image != args.clobber:
            pair(runner, image.parent / 'pause' / image.name, path, hold=True)
        if args.pause:
            threads(runner, image, path, pause=True)
    run(runner, args.negative, negative=True)
    threads(runner, args.negative, path, negative=True)
    print('lost Q31 upper half detected', flush=True)
    if not args.samples:
        return
    times = [[], []]
    for n in range(args.samples):
        for variant in (n % 2, 1 - n % 2):
            scratch = bytearray(data[variant])
            struct.pack_into('<I', scratch, scratch.index(TOKEN) + 8, 6)
            struct.pack_into('<Q', scratch, 0x11f008, 1)
            path.write_bytes(scratch)
            times[variant].append(run(runner, path, selector=6))
    for name, series in zip(['integer', 'simd'], times):
        for i, kind in enumerate(['entry', 'gettid']):
            values = [median(row[i]) for row in series]
            all_batches = sorted(v for row in series for v in row[i])
            n = len(all_batches)
            print(name, kind, 'ns', 'median', median(values), 'max', max(values),
                  'batch_p95', all_batches[(95*n - 1)//100],
                  'batch_p99', all_batches[(99*n - 1)//100], 'boots', values)


if __name__ == '__main__':
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument('--native', type=Path)
    parser.add_argument('--hold', action='store_true', help='use separate --pause images to suspend a lock holder')
    parser.add_argument('--smp', action='store_true', help='exercise migration, idle, concurrent walks and revocation')
    parser.add_argument('--pause', action='store_true', help='force EL0 and EL1 stops on the host')
    parser.add_argument('--samples', type=int, default=0)
    for arg in ['runner', 'integer', 'simd', 'negative', 'clobber']:
        parser.add_argument(arg, type=Path)
    with tempfile.TemporaryDirectory() as temp:
        exercise(parser.parse_args(), Path(temp))
