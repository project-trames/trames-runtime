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

from arm import RAM, RODATA, TEXT

MESSAGE = b'Trames init\n'
TOKEN = b'M5armEL0' + struct.pack('<II', 0, 4096)
# ESR exception class, fault status code and FAR.
DENIED = {
    1: (0x24, 14, 0x400000),  # supervisor block
    2: (0x24, 7, 0x200000),   # PROT_NONE
    3: (0x24, 7, 0x200000),   # after munmap
    4: (0x20, 15, 0x200000),  # UXN
    5: (0x24, 15, 0x201000),  # write after RX
    7: (0x24, 15, 0x1b0000),  # EL1 zero segment read
    8: (0x24, 15, 0x1b0000),  # EL1 zero segment write
    9: (0x24, 7, 0xef000),    # first EL1 stack guard
    10: (0x24, 15, RODATA),  # EL1 constants read
    11: (0x24, 15, RODATA),  # EL1 constants write
    12: (0x20, 15, RODATA),  # EL1 constants execute
    13: (0x24, 15, TEXT),      # EL1 text read
    14: (0x24, 15, TEXT),      # EL1 text write
    15: (0x20, 15, TEXT),      # EL1 text execute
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
                or bool(esr & 64) != (selector in (5, 8, 11, 14)) or output
                or not (pc == far if selector in (4, 12, 15) else 0x180000 <= pc < 0x181000)):
            raise ValueError(f'bad denial {selector}: {out}')
    elif (code, count, faults, output, esr, pc, far) != (0x4d350025, calls + 11, 7, MESSAGE, 0, 0, 0):
        raise ValueError(f'bad user result: {out}')
    return ns, stack


def threads(runner, image, path, negative=False, pause=False):
    token = b'M5thread' + struct.pack('<III', 8, 4, 0)
    data = bytearray(image.with_name('threads.ram').read_bytes())
    if len(data) != RAM or data.count(token) != 1:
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


def parallel_irqs(out, cpus):
    # CPU 0 can rotate the two participants until CPU 1 selects one.
    # Only the first placement of a child is exempt from migration.
    rows = [list(map(int, row.split())) for row in re.findall(r'^IRQ (.*)$', out, re.M)]
    if len(rows) != 2 or [r[0] for r in rows] != [0, 1]:
        raise ValueError(f'bad CPU reports: {out}')
    rotations = rows[0][5]
    if (rotations > rows[0][4] or rows[1][5] or cpus[0][13] != rotations or cpus[1][13] != 1
            or cpus[0][18] or cpus[1][18] != int(rotations != 0)):
        raise ValueError(f'unexplained parallel transfer: {out}')
    return rows


def pair(runner, image, path, hold=False, gic=False):
    data = bytearray(image.with_name('threads.ram').read_bytes())
    offset = data.index(b'M5thread') + 8
    cases = [(0, 1024, 2), (0, 64, 128), (4, 4096, 0),
             (5, 256, 0), (6, 256, 0), (7, 256, 0)]
    if hold:
        cases = [(4, 256, 0)]
    for mode, waves, rounds in cases:
        struct.pack_into('<III', data, offset, waves, rounds, mode)
        path.write_bytes(data)
        flag = '--smp-gic' if gic else '--smp'
        result = subprocess.run([runner, path, flag], capture_output=True, text=True, timeout=8)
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
            if gic:
                rows = parallel_irqs(out, cpus)
            elif switches != 1 or migrations:
                raise ValueError(f'unexpected cooperative transfer: {out}')
            if (births != 1 or waits or wakes or early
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
            if gic:
                reports = re.findall(r'^DEFERRED (.*)$', out, re.M)
                if len(reports) != 1 or sleeps or kicks:
                    raise ValueError(f'missing deferred IRQ test: {out}')
                cpu, ctl, before, rotations = map(int, reports[0].split())
                if (cpu != owner[0] or ctl & 7 != 5 or rows[cpu][0] != cpu
                        or rows[cpu][4] <= before or rows[cpu][5] != rotations):
                    raise ValueError(f'bad deferred timer: {out}')
                print('deferred', cpu, hex(ctl), before, rows[cpu][4], rotations, flush=True)
            print('holder', owner[0], 'pause_ns', owner[1], 'wait_ns',
                  round(1e9 * waiter[2] / waiter[3]), flush=True)
        elif reports:
            raise ValueError('unexpected lock interruption')
        print('pair', mode, waves, rounds, calls, faults, switches, waits, early, migrations,
              sleeps, kicks, cpus[0][1], cpus[1][1], ns, flush=True)


def preempt(runner, image, path, negative=False):
    data = bytearray(image.with_name('threads.ram').read_bytes())
    offset = data.index(b'M5thread') + 8
    # The ring needs all 16 participants. Even one full traversal after
    # startup is impossible with two CPUs and only voluntary scheduling.
    cases = [(1, 8, 1, 8)] if negative else [
        (1, None, 0, 0), (1, 8, 1, 64), (2, 8, 1, 64),
        (2, 0, 1024, 2), (2, 0, 64, 128),
    ]
    for n, mode, waves, rounds in cases:
        if mode is not None:
            struct.pack_into('<III', data, offset, waves, rounds, mode)
            if negative:
                struct.pack_into('<Q', data, 0x11f010, 2)
            path.write_bytes(data)
        flag = '--gic' if n == 1 else '--smp-gic'
        result = subprocess.run([runner, image if mode is None else path, flag],
                                capture_output=True, text=True, timeout=8)
        out = result.stdout
        if result.returncode or 'FAULT 0 0 0\n' not in out:
            raise ValueError(f'preempt {n} {mode}: {result.returncode} {out} {result.stderr}')
        code, calls, faults, stack, ns = (int(v, 0) for v in re.search(r'^RESULT (.*)$', out, re.M)[1].split())
        births, switches, waits, wakes, exits = map(int, re.search(r'^TASKS (.*)$', out, re.M)[1].split())
        rows = [list(map(int, row.split())) for row in re.findall(r'^IRQ (.*)$', out, re.M)]
        if len(rows) != n or not ns or not 0 < stack < 65536:
            raise ValueError(f'bad clock report: {out}')
        for i, (cpu, ticks, hz, arms, fired, slices, ipis, spurious, idle) in enumerate(rows):
            if (cpu != i or not hz or ticks != (hz + 3999) // 4000 or slices > fired
                    or (n == 1 and (ipis or idle))):
                raise ValueError(f'bad timer programming: {out}')
        cpus = [list(map(int, r.split())) for r in re.findall(r'^CPU (.*)$', out, re.M)]
        if n == 2 and (len(cpus) != 2 or any(c[2] or c[3] or not c[4] or not 0 < c[1] < 65536
                                             for c in cpus)):
            raise ValueError(f'host idle or missing CPU: {out}')
        arms, fired, slices, ipis, spurious, idle = [sum(r[j] for r in rows) for j in range(3, 9)]
        if negative:
            if code != 0x4d350063 or not slices or not switches:
                raise ValueError(f'IRQ damage not detected: {out}')
        elif mode is None:
            if ((code, calls, faults, switches) != (0x4d350025, 4107, 7, 0)
                    or any((arms, fired, slices, ipis, spurious, idle))):
                raise ValueError(f'unnecessary tick: {out}')
        else:
            if ((code, births, exits) != (0x4d350025, 15 * waves, 15 * waves + 1)
                    or waits != wakes or switches < births or slices > switches):
                raise ValueError(f'bad completion: {out}')
            if mode == 8:
                if faults != 15 or any(r[5] < rounds - 1 for r in rows):
                    raise ValueError(f'CPU monopolized: {out}')
            elif not waits or not idle or not ipis or faults != 15:
                raise ValueError(f'no idle delivery: {out}')
        print('preempt', n, mode, waves, rounds, hex(code), switches, waits, arms, fired,
              *(r[5] for r in rows), ipis, spurious, idle, ns, flush=True)


def elastic(runner, image, path):
    data = bytearray(image.with_name('threads.ram').read_bytes())
    offset = data.index(b'M5thread') + 8
    for mode, waves, flag in ((9, 32, '--elastic'), (10, 32, '--elastic'),
                              (9, 1, '--refuse'), (11, 1, '--revoke')):
        struct.pack_into('<III', data, offset, waves, 0, mode)
        path.write_bytes(data)
        result = subprocess.run([runner, path, flag], capture_output=True, text=True, timeout=8)
        out = result.stdout

        def row(label):
            return tuple(int(v, 0) for v in re.search(rf'^{label} (.*)$', out, re.M)[1].split())

        if result.returncode or 'OUTPUT \n' not in out:
            raise ValueError(f'elastic {mode} {flag}: {result.returncode} {out} {result.stderr}')
        live, g0, g1, r0, r1, d0, d1 = row('LOANS')
        code, calls, faults, _, ns = row('RESULT')
        esr, pc, far = row('FAULT')
        cpus = [list(map(int, r.split())) for r in re.findall(r'^CPU (.*)$', out, re.M)]
        if (len(cpus) != 2 or not ns or any(c[2] or c[3] or not 0 < c[1] < 65536 for c in cpus)):
            raise ValueError(f'bad provider run: {out}')
        rows = parallel_irqs(out, cpus)
        # The terminal write fault may follow an early rotation.
        peer = int(cpus[1][8] != 0)
        if flag == '--revoke':
            if ((code, live, g0 + g1, r0 + r1, d0 + d1) != (0xbad2, 0, 1, 1, 0)
                    or (g0, g1)[peer] != 1 or (r0, r1)[peer] != 1
                    or (esr >> 26, esr & 127, far) != (0x24, 79, 0x240000)
                    or not 0x180000 <= pc < 0x181000 or cpus[peer][8:11] != [esr, pc, far]):
                raise ValueError(f'stale grant after mprotect: {out}')
        elif flag == '--refuse':
            # The child has read a zero page. Only its first write to the
            # second loan should be refused. No writable mapping is installed.
            if ((code, live, g0 + g1, r0 + r1, d0 + d1) != (0xbad2, 2, 1, 0, 1)
                    or (d0, d1)[peer] != 1
                    or (esr >> 26, esr & 127, far) != (0x24, 79, 0x280000)
                    or not 0x180000 <= pc < 0x181000 or cpus[peer][8:11] != [esr, pc, far]):
                raise ValueError(f'bad denial: {out}')
        else:
            if ((code, calls) != (0x4d350025, 11 + 2 * waves) or faults < 1024 * waves
                    or row('TASKS') != (1, 1 + rows[0][5], 0, 0, 2) or esr or pc or far
                    or not all(c[5] for c in cpus) or live or d0 or d1 or g0 + g1 != r0 + r1):
                raise ValueError(f'bad pool retirement: {out}')
            # Sequential allocation places the hole exactly inside a
            # single range. Interleaving permits two partially full ranges.
            if ((mode == 9 and g0 + g1 != waves * 8)
                    or (mode == 9 and not rows[0][5] and (g0, g1, r1) != (waves, waves * 7, 0))
                    or not 7 * waves <= r0 + r1 <= 8 * waves):
                raise ValueError(f'bad grant count: {out}')
        print('elastic', mode, waves, flag, hex(code), faults, g0, g1, r0, r1, live, ns, flush=True)


def pressure(runner, image, path):
    data = bytearray(image.with_name('threads.ram').read_bytes())
    offset = data.index(b'M5thread') + 8
    for mode, waves, flag in ((9, 32, '--retain'), (12, 32, '--recall'),
                              (13, 1, '--recall-idle'), (13, 1, '--delay-return'),
                              (14, 1, '--recall')):
        struct.pack_into('<III', data, offset, waves, 32 if mode == 14 else 0, mode)
        path.write_bytes(data)
        result = subprocess.run([runner, path, flag], capture_output=True, text=True, timeout=8)
        out = result.stdout

        def row(label):
            return tuple(int(v, 0) for v in re.search(rf'^{label} (.*)$', out, re.M)[1].split())

        if result.returncode or 'OUTPUT \n' not in out or 'FAULT 0 0 0\n' not in out:
            raise ValueError(f'pressure {mode}: {result.returncode} {out} {result.stderr}')
        live, g0, g1, r0, r1, d0, d1 = row('LOANS')
        code, calls, faults, _, ns = row('RESULT')
        births, switches, waits, wakes, exits = row('TASKS')
        cpus = [list(map(int, r.split())) for r in re.findall(r'^CPU (.*)$', out, re.M)]
        irqs = [list(map(int, r.split())) for r in re.findall(r'^IRQ (.*)$', out, re.M)]
        if (len(cpus) != 2 or len(irqs) != 2 or not ns or code != 0x4d350025 or d0 or d1
                or g0 + g1 != 7 or any(c[2] or c[3] or not 0 < c[1] < 65536 for c in cpus)):
            raise ValueError(f'bad pressure run: {out}')
        if mode in (9, 12):
            parallel_irqs(out, cpus)
            if ((births, waits, wakes, exits) != (1, 0, 0, 2)
                    or (calls, faults) != ((75, 33343) if mode == 9 else (78, 34239))):
                raise ValueError(f'bad reuse: {out}')
        if mode == 9:
            if live != 0xfe or r0 or r1:
                raise ValueError(f'premature retirement: {out}')
            print('retained', waves, faults, g0, g1, live, ns, flush=True)
            continue
        partial, final, missed, delivery, elapsed, rotations = row('PRESSURE')
        delayed, = row('INFLIGHT')
        if delayed != ((2 << 32 | 0x04860002) if flag == '--delay-return' else 0):
            raise ValueError(f'bad external return accounting: {out}')
        # The intermediate target retains slots 1, 2 and 7. The deadline
        # misses on two occupied pages, never an unconfirmed return.
        if (partial != (1 << 32 | 0x860002) or missed != (3 << 32 | 0x820002)
                or final != 3 << 32 or delivery != (6 << 32 | (256 if mode == 13 else 1))
                or not 5000000 <= elapsed < 1000000000 or live or r0 + r1 != 7
                or not irqs[int(mode == 13)][4]):
            raise ValueError(f'bad recall completion: {out}')
        if mode == 13 and ((calls, faults, births, switches, waits, exits) != (11, 1471, 0, 0, 0, 1)
                           or (r0, r1) != (2, 5) or cpus[1][4] or not irqs[1][8] or rotations):
            raise ValueError(f'no idle recall: {out}')
        if mode == 14 and ((faults, births, exits) != (1471, 15, 16) or waits != wakes
                           or not 0 < rotations <= irqs[0][5] or any(r[5] < 31 for r in irqs)):
            raise ValueError(f'timer conflict: {out}')
        print('recall', mode, faults, g0, g1, r0, r1, hex(delayed), hex(missed), elapsed, rotations, ns, flush=True)


def timers(runner, image, path, native=False):
    data = bytearray(image.read_bytes())
    offset = data.index(b'M5thread') + 8
    for mode, pair in [(16, False), (16, True), (17, True)]:
        if native and not pair:
            continue
        waves = 64 if mode == 16 else 256
        struct.pack_into('<III', data, offset, waves, 0, mode)
        path.write_bytes(data)
        if native:
            path.chmod(0o700)
        command = [path] if native else [runner, path, '--smp-gic' if pair else '--gic']
        result = subprocess.run(command, capture_output=True, text=True, timeout=8)
        out = result.stdout
        if native:
            if result.returncode != 37 or out:
                raise ValueError(f'native timers {mode}: {result}')
            continue
        if (result.returncode or 'RESULT 0x4d350025 ' not in out or 'FAULT 0 0 0\n' not in out
                or 'OUTPUT \n' not in out):
            raise ValueError(f'timers {mode} {pair}: {result}')
        reports = [list(map(int, row.split())) for row in re.findall(r'^TIMERS (.*)$', out, re.M)]
        sleeps = sum(row[1] for row in reports)
        expired = sum(row[2] for row in reports)
        cpus = [list(map(int, row.split())) for row in re.findall(r'^CPU (.*)$', out, re.M)]
        if len(cpus) != 2 * int(pair) or any(r[2] or r[3] for r in cpus):
            raise ValueError(f'unexpected host idle/kick: {out}')
        births, transfers, waits, wakes, exits = map(int, re.search(r'^TASKS (.*)$', out, re.M)[1].split())
        if mode == 16:
            if ((births, waits, wakes, exits, expired) != (0, waves + 2, 0, 1, waves + 2)
                    or not waves <= sleeps <= waves + 1 or transfers != sleeps + waits):
                raise ValueError(f'incorrect sleep or timeout: {out}')
        elif ((births, waits, exits, sleeps) != (1, waves, 2, 0)
              or wakes + expired != waits or not 0 < wakes <= waves // 2):
            raise ValueError(f'lost or repeated completion: {out}')
        print('timers', mode, 'cpus', 1 + pair, 'sleeps', sleeps, 'timeouts', expired,
              'wakes', wakes, flush=True)


def exercise(args, directory):
    if args.native:
        result = subprocess.run([args.native.resolve()], capture_output=True, timeout=8)
        if result.returncode != 37 or result.stdout != MESSAGE:
            raise ValueError(f'bad native execution: {result}')
        native = args.native.resolve().with_name('guest-arm_threads')
        result = subprocess.run([native], capture_output=True, timeout=8)
        if result.returncode != 37 or result.stdout:
            raise ValueError(f'bad native threads: {result}')
        if args.preempt:
            data = bytearray(native.read_bytes())
            struct.pack_into('<III', data, data.index(b'M5thread') + 8, 1, 4, 8)
            ring = directory / 'ring'
            ring.write_bytes(data)
            ring.chmod(0o700)
            result = subprocess.run([ring], capture_output=True, timeout=10)
            if result.returncode != 37 or result.stdout:
                raise ValueError(f'bad native preemption: {result}')
        if args.timers:
            timers(None, native, directory / 'timers', native=True)
        print('native passed', flush=True)
    runner = args.runner.resolve()
    images = [args.integer, args.simd, args.clobber, args.negative]
    data = [path.read_bytes() for path in images]
    if (any(len(b) != RAM or b.count(TOKEN) != 1 for b in data)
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
        if args.timers:
            timers(runner, image.with_name('threads.ram'), path)
        if args.preempt:
            preempt(runner, image, path)
        if args.elastic:
            elastic(runner, image, path)
        if args.pressure:
            pressure(runner, image, path)
        if args.smp:
            pair(runner, image, path)
        if args.hold and image != args.clobber:
            probe = image.parent / 'pause' / image.name
            pair(runner, probe, path, hold=True)
            if args.preempt:
                pair(runner, probe, path, hold=True, gic=True)
        if args.pause:
            threads(runner, image, path, pause=True)
    run(runner, args.negative, negative=True)
    threads(runner, args.negative, path, negative=True)
    if args.preempt:
        preempt(runner, args.negative, path, negative=True)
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
    parser.add_argument('--timers', action='store_true', help='sleep and race timed futex waits against wake')
    parser.add_argument('--pressure', action='store_true', help='deliver memory targets and enforce deadlines')
    parser.add_argument('--elastic', action='store_true', help='grow and retire physical ranges on two CPUs')
    parser.add_argument('--preempt', action='store_true', help='enable GICv3, virtual timers and cross-CPU interrupts')
    parser.add_argument('--hold', action='store_true', help='use separate --pause images to suspend a lock holder')
    parser.add_argument('--smp', action='store_true', help='exercise migration, idle, concurrent walks and revocation')
    parser.add_argument('--pause', action='store_true', help='force EL0 and EL1 stops on the host')
    parser.add_argument('--samples', type=int, default=0)
    for arg in ['runner', 'integer', 'simd', 'negative', 'clobber']:
        parser.add_argument(arg, type=Path)
    with tempfile.TemporaryDirectory() as temp:
        exercise(parser.parse_args(), Path(temp))
