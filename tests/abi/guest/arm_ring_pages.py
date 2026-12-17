#!/usr/bin/env python3
# SPDX-License-Identifier: GPL-3.0-or-later
"""Run the Linux io_uring ABI and cold disk exercises on a production Session."""
import argparse
from pathlib import Path
import struct
import subprocess
import tempfile

from arm_session import HERE, launch, pack, sized
from arm_session_check import capture


def build(folder, amd64):
    target, emulation = ('x86_64', 'elf_x86_64') if amd64 else ('aarch64', 'aarch64elf')
    tools = Path(subprocess.check_output(['rustc', '--print', 'target-libdir'],
                                         text=True).strip()).parent / 'bin'
    linker = folder / 'ld.lld'
    linker.symlink_to(tools / 'rust-lld')
    images = (folder / 'arm_ring_pages', folder / 'arm_uring')
    for image in images:
        subprocess.run(['clang', f'--target={target}-linux-gnu', '-O2', '-ffreestanding',
                        f'-ffile-prefix-map={HERE}=.', '-fno-stack-protector',
                        '-Wall', '-Wextra', '-Werror', '-Wno-unused-function',
                        f'--ld-path={linker}', f'-Wl,-m,{emulation}', '-nostdlib', '-static',
                        HERE / (image.name + '.c'), HERE / 'arm_probe_start.S', '-o', image],
                       check=True)
    return images


def cases(probe, abi):
    root = sized(b'tmp') + struct.pack('<QQQqQ', 0o1777, 0, 0, 0, 0)
    root += sized(b'probe') + struct.pack('<QQQqQ', 0o755, 0, 0, 0, 1) + sized(probe.read_bytes())
    yield 'abi', abi.read_bytes(), None
    yield 'inherit', launch(root, ['/probe'], [], b''), None
    for case in ('write', 'pairs', 'read', 'create', 'open', 'names', 'socket', 'verify', 'args', 'enter',
                 'hold', 'grow', 'truncate', 'finish'):
        create = case == 'write'
        data = launch(root if create else b'', ['/probe', case], [], b'', reopen=not create)
        yield case, data, '--init-disk' if create else '--disk'


def exercise(args, folder):
    with args.kernel.open('rb') as file:
        amd64 = struct.unpack_from('<H', file.read(20), 18)[0] == 62
    probe, abi = (args.probe, args.abi) if args.probe else build(folder, amd64)
    if args.images:
        args.images.mkdir(exist_ok=True, parents=True)
    failed = []
    for name, payload, mode in cases(probe, abi):
        image = pack(args.kernel, payload, 512 << 20)
        if args.images:
            (args.images / (name + '.ram')).write_bytes(image)
            continue
        ram = folder / 'probe.ram'
        ram.write_bytes(image)
        disk = [mode, folder / 'disk'] if mode else []
        result = subprocess.run([args.monitor.resolve(), ram, '--capture', '60', *disk],
                                capture_output=True, timeout=65)
        if result.returncode:
            raise RuntimeError((name, result.returncode, result.stdout[-500:], result.stderr[-500:]))
        header, code, out, err = capture(result.stdout)
        print(name, header.splitlines()[-1].decode(), flush=True)
        if name == 'write' and code == 95 and not out and not err:
            print('KEEP_SIZE unsupported in both paths, cancellation and retry passed', flush=True)
        if code or out or err:
            print('FAIL', code, out[:500], err[:500], flush=True)
            failed.append(name)

    if failed:
        raise RuntimeError(failed)


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument('--kernel', type=Path, required=True)
    output = parser.add_mutually_exclusive_group(required=True)
    output.add_argument('--monitor', type=Path)
    output.add_argument('--images', type=Path, help='pack images for a remote monitor instead')
    parser.add_argument('--probe', type=Path, help='prebuilt arm_ring_pages ELF')
    parser.add_argument('--abi', type=Path, help='prebuilt arm_uring ELF')
    args = parser.parse_args()
    if bool(args.probe) != bool(args.abi):
        parser.error('supply both prebuilt ELFs or neither')
    with tempfile.TemporaryDirectory() as tmp:
        exercise(args, Path(tmp))


if __name__ == '__main__':
    main()
