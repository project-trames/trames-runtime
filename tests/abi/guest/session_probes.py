# SPDX-License-Identifier: GPL-3.0-or-later
"""Build freestanding Linux probes for either Session ABI."""
from pathlib import Path
import subprocess

from arm_session import HERE


def build_probes(folder, amd64, names, *, assembly=(), strip=False):
    target, emulation = ('x86_64', 'elf_x86_64') if amd64 else ('aarch64', 'aarch64elf')
    tools = Path(subprocess.check_output(['rustc', '--print', 'target-libdir'],
                                         text=True).strip()).parent / 'bin'
    linker = folder / 'ld.lld'
    if not linker.exists():
        linker.symlink_to(tools / 'rust-lld')
    images = tuple(folder / name for name in names)
    for image in images:
        sources = ([HERE / (image.name + '.S')] if image.name in assembly else
                   [HERE / (image.name + '.c'), HERE / 'arm_probe_start.S'])
        subprocess.run(['clang', f'--target={target}-linux-gnu', '-O2', '-ffreestanding',
                        f'-ffile-prefix-map={HERE}=.', '-fno-stack-protector',
                        '-Wall', '-Wextra', '-Werror', '-Wno-unused-function',
                        f'--ld-path={linker}', f'-Wl,-m,{emulation}', '-nostdlib', '-static',
                        *(['-Wl,-s'] if strip else []), *sources, '-o', image],
                       check=True)
    return images
