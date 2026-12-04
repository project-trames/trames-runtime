#!/usr/bin/env python3
# SPDX-License-Identifier: GPL-3.0-or-later
"""Build the ALSA guest plugin for an explicit ISA and matching libc toolchain."""
import argparse
import hashlib
import json
import os
from pathlib import Path
import shlex
import shutil
import subprocess

root = Path(__file__).resolve().parents[1]
parser = argparse.ArgumentParser(description=__doc__)
parser.add_argument('--arch', choices=['aarch64', 'amd64'], default='aarch64')
parser.add_argument('--out', type=Path, required=True)
parser.add_argument('--cc', default=os.environ.get('CC', 'cc'), help='compiler command, including cross target/sysroot if needed')
parser.add_argument('--cflags', help='ALSA include flags; defaults to pkg-config --cflags alsa')
parser.add_argument('--ldflags', help='target linker flags; defaults to pkg-config --libs alsa')
args = parser.parse_args()
def flags(value, option):
    if value is None:
        value = subprocess.check_output([os.environ.get('PKG_CONFIG', 'pkg-config'), option, 'alsa'], text=True)
    return shlex.split(value)

guest = root / 'crates/trames-audio/guest'
stub = guest / ('calls-amd64.S' if args.arch == 'amd64' else 'calls.S')
out = args.out.resolve()
out.mkdir(parents=True, exist_ok=True)
plugin = out / 'libasound_module_pcm_trames.so'
command = [*shlex.split(args.cc), '-O2', '-fPIC', '-DPIC', '-shared',
           '-Wall', '-Wextra', '-Werror', *flags(args.cflags, '--cflags'),
           str(guest / 'alsa.c'), str(stub), *flags(args.ldflags, '--libs'),
           '-Wl,-z,noexecstack', '-o', str(plugin)]
subprocess.run(command, check=True)
data = plugin.read_bytes()
machine = 62 if args.arch == 'amd64' else 183
if (data[:7] != b'\x7fELF\x02\x01\x01' or
        int.from_bytes(data[16:18], 'little') != 3 or
        int.from_bytes(data[18:20], 'little') != machine):
    plugin.unlink()
    parser.error('compiler produced a library for the wrong guest ABI')
shutil.copy2(guest / 'asound.conf', out / 'asound.conf')
(out / 'asound-system.conf').write_text(''.join(
    line for line in (guest / 'asound.conf').read_text().splitlines(keepends=True)
    if line.strip() != '</usr/share/alsa/alsa.conf>'))
shutil.copy2(root / 'LICENSE', out / 'GPL-3.0.txt')
def digest(path):
    return hashlib.sha256(path.read_bytes()).hexdigest()
(out / 'manifest.json').write_text(json.dumps({
    'arch': args.arch, 'elf_machine': machine, 'profile': 0x10008,
    'auxv_key': '0x5452000a', 'caps_auxv_key': '0x5452000b', 'record_bytes': 128,
    'compiler': subprocess.check_output([*shlex.split(args.cc), '--version'], text=True).splitlines()[0],
    'command': command,
    'source_sha256': {str(p.relative_to(root)): digest(p) for p in
                      [guest / 'alsa.c', stub, guest / 'asound.conf', Path(__file__).resolve()]},
    'sha256': {p.name: digest(p) for p in [plugin, out / 'asound.conf', out / 'asound-system.conf']},
}, indent=2) + '\n')
print('Built', plugin)
