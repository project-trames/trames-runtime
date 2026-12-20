#!/usr/bin/env python3
# SPDX-License-Identifier: GPL-3.0-or-later
"""Check the real Session user/kernel register boundary on both ISAs."""
import argparse
from pathlib import Path
import re
import struct
import subprocess
import tempfile

from arm_session import build, launch, pack, payload, sized
from arm_session_check import amd64_probes, capture
from arm_session_smp import CASES, verify_cpus
from session_probes import build_probes

CONTROLS = ('clean', 'syscall', 'timer', 'wake')
PRODUCT = ('bank', 'threads', 'rotate', 'lifecycle', 'clean')
ARMED = ('armed_bank', 'armed_clean')
WORKLOADS = PRODUCT + ARMED + CONTROLS[1:]


def programs(folder, amd64):
    wait, life = build_probes(
        folder,
        amd64,
        ('session_registers', 'session_reg_lifecycle'),
        assembly=('session_registers',),
    )
    tools = Path(subprocess.check_output(['rustc', '--print', 'target-libdir'],
                                         text=True).strip()).parent / 'bin'
    symbols = subprocess.check_output([tools / 'llvm-nm', wait], text=True)
    pc, = re.findall(r'^([0-9a-f]+) T after_sleep$', symbols, re.M)
    if amd64:
        root, cases = amd64_probes(folder)
        _, argv, stdin, _, _, _ = next(row for row in cases if row[0] == 'preempt-fp')
        bank = launch(root, argv, [], stdin)
    else:
        bank = payload(folder).read_bytes()
        tag = b'M5armEL0' + struct.pack('<II', 0, 4096)
        if bank.count(tag) != 1:
            raise ValueError('missing ARM register probe selector')
        bank = bank.replace(tag, tag[:8] + struct.pack('<II', 19, 4096))
    life_root = (sized(b'lifecycle') + struct.pack('<QQQqQ', 0o755, 0, 0, 0, 1) +
                 sized(life.read_bytes()))
    images = dict(bank=bank, lifecycle=launch(life_root, ['/lifecycle'], [], b''))
    thread = bytearray(payload(folder, amd64, threads=True).read_bytes())
    offset = thread.index(b'M5thread') + 8
    for name in ('threads', 'rotate'):
        mode, waves, rounds, _ = CASES[name]
        struct.pack_into('<III', thread, offset, waves, rounds, mode)
        images[name] = bytes(thread)
    images.update(dict.fromkeys(CONTROLS, wait.read_bytes()))
    return images, int(pc, 16)


def image(kernel, programs, name):
    binaries, pc = programs
    ram = pack(kernel, binaries[name.removeprefix('armed_')], 128 << 20)
    if name in CONTROLS or name in ARMED:
        selector = 4 if name in ARMED else CONTROLS.index(name)
        struct.pack_into('<QQ', ram, 0x100000 + 108 * 8, selector, pc)
    return ram


def verify(data, amd64, name, cpus):
    header, status, out, err = capture(data)
    expected = (0, b'')
    if name in ('bank', 'armed_bank') and not amd64:
        expected = (37, b'Trames init\n')
    elif name in ('threads', 'rotate'):
        expected = (CASES[name][3], b'')
    elif name in CONTROLS[1:]:
        expected = (98, b'')
    if (status, out) != expected or err:
        raise ValueError((name, expected, status, out[:120], err[:120]))
    if cpus > 1:
        verify_cpus(header, cpus, name == 'rotate')
    # Uncontended production tasks can run tickless. Check the actual
    # rotation workload and both forced intact controls against the
    # damaged timer case. Syscall/wake injection need no timer interrupt.
    count, = re.findall(rb'^Session exit=\d+ faults=\d+ preempt=(\d+) ', header, re.M)
    if name in (*ARMED, 'rotate', 'timer') and not int(count):
        raise ValueError(('no timer preemption', name, header))
    return header.splitlines()[-1].decode()


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument('--amd64', action='store_true')
    parser.add_argument('--cpus', type=int, default=4)
    parser.add_argument('--monitor', type=Path)
    parser.add_argument('--images', type=Path)
    parser.add_argument('--verify', type=Path, help='directory of NAME.out captures')
    parser.add_argument('--kernel', type=Path, help='prebuilt Session kernel')
    parser.add_argument('--probe', action='store_true',
                        help='clear hardware state after save and test all three damaged images')
    parser.add_argument('--no-avx', action='store_true',
                        help='pass --no-avx to the monitor to verify the baseline SSE2 path')
    args = parser.parse_args()
    if not (args.images or args.monitor or args.verify):
        parser.error('select --images, --monitor or --verify')
    if args.verify and (args.images or args.monitor or args.kernel):
        parser.error('offline verification takes only captures')
    names = WORKLOADS if args.probe else PRODUCT
    if args.verify:
        for name in names:
            data = (args.verify / (name + '.out')).read_bytes()
            print(name, verify(data, args.amd64, name, args.cpus))
        return
    with tempfile.TemporaryDirectory() as tmp:
        folder = Path(tmp)
        kernel = args.kernel or build(folder, args.amd64, args.cpus, register_probe=args.probe)
        inputs = programs(folder, args.amd64)
        if args.images:
            args.images.mkdir(parents=True, exist_ok=True)
        for name in names:
            path = (args.images or folder) / (name + '.ram')
            path.write_bytes(image(kernel, inputs, name))
            if args.monitor:
                cmd = [args.monitor.resolve(), path, '--capture', '20']
                if args.no_avx:
                    cmd.append('--no-avx')
                run = subprocess.run(cmd, capture_output=True, timeout=25, check=True)
                print(name, verify(run.stdout, args.amd64, name, args.cpus), flush=True)


if __name__ == '__main__':
    main()
