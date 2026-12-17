#!/usr/bin/env python3
# SPDX-License-Identifier: GPL-3.0-or-later
"""Generate a native file manifest for legacy browser and forwarding fixtures."""
import argparse
from pathlib import Path
import re
import subprocess
import tarfile
import tempfile

from arm_alpine import ENV, MAX_VOLUME, bundle
from arm_debian import LD, LIB, userspace

LIBS = (LD, 'libc.so.6', 'libm.so.6', 'libgcc_s.so.1', 'libstdc++.so.6',
        'libdl.so.2', 'libpthread.so.0')

VERSION = b'4.141.0 8b41915d25547e2edd553bab03ea4cbd621f98c5 with Code 1.141.0\n'
CONFIG = b'{}\n'
PREFIX = 'usr/bin/code-server'


def trace(package, manifest, folder):
    # Collect successful opens, including the native argon2 module. The full
    # release would exceed the boot archive grant. Never rewrite JS or ELF.
    with tarfile.open(package) as archive:
        archive.extractall(folder, filter='data')
    root, = folder.iterdir()
    config = folder / 'config.yaml'
    config.write_bytes(CONFIG)
    # Per-thread traces avoid interleaved unfinished/resumed syscalls.
    log = folder / 'opens'
    result = subprocess.run(['strace', '-ff', '-s', '512', '-e', 'trace=openat', '-o', log,
                             root / 'lib/node', root, '--version', '--config', config],
                            env=dict(ENV, HOME=str(folder), PWD=str(folder)), cwd=folder,
                            capture_output=True, timeout=30, check=True)
    if (result.stdout, result.stderr) != (VERSION, b''):
        raise ValueError(result)
    paths = opened(root, folder)
    manifest.write_text(''.join(f'{p}\n' for p in sorted(paths)))
    print('native', VERSION, len(paths), flush=True)


def opened(root, folder):
    paths = {'lib/node'}
    pattern = re.compile(r'openat\([^,]+, "(' + re.escape(str(root)) + r'/[^"]+)".*\)\s+= \d+')
    for line in (line for part in folder.glob('opens.*') for line in part.read_text().splitlines()):
        match = pattern.search(line)
        if match:
            path = Path(match[1])
            if path.is_file():
                paths.add(str(path.relative_to(root)))
    if not {'package.json', 'out/node/entry.js', 'lib/vscode/package.json'} <= paths:
        raise ValueError('incomplete code-server trace')
    return paths


def volume(package, manifest, root, extra=(), directories=(), *, support=None, suffixes=()):
    wanted = set(manifest.read_text().splitlines()).union(extra)
    files = {'etc/config.yaml': CONFIG, **(support or {})}
    with tarfile.open(package) as archive:
        entry, = [e for e in archive if e.isfile() and e.name.endswith('/lib/node')]
        base = entry.name[:-len('lib/node')]
        size = 0
        for item in archive:
            if not item.isfile() or not item.name.startswith(base):
                continue
            path = item.name[len(base):]
            if path not in wanted and not path.startswith(directories) and not path.endswith(suffixes):
                continue
            size += item.size
            if size > MAX_VOLUME or any(p in ('', '.', '..') for p in path.split('/')):
                raise ValueError(f'invalid archive entry {path}')
            files[f'{PREFIX}/{path}'] = archive.extractfile(item).read()
            wanted.discard(path)
    if wanted:
        raise ValueError(f'missing package files {sorted(wanted)}')
    dirs = sorted({str(d) for f in files for d in Path(f).parents if len(d.parts) >= 3 and str(d) != LIB})
    return userspace(root, (), LIBS, files, directories=dirs)

def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument('package', type=Path)
    parser.add_argument('manifest', type=Path)
    args = parser.parse_args()
    with tempfile.TemporaryDirectory() as tmp:
        trace(args.package, args.manifest, Path(tmp).resolve())


if __name__ == '__main__':
    main()
