#!/usr/bin/env python3
# SPDX-License-Identifier: GPL-3.0-or-later
"""Run the code-server terminal addon and a file watcher on Linux and in Guest."""
import argparse
from pathlib import Path
import re
import subprocess
import tarfile
import tempfile

from arm_debian import LIB
from arm_code_server import ENV, LIBS, PREFIX, bundle, run, userspace


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument('--native', action='store_true')
    for name in ('package', 'root', 'debian', 'runner', 'init'):
        parser.add_argument(name, type=Path)
    parser.add_argument('images', type=Path, nargs='+')
    args = parser.parse_args()
    js = Path(__file__).with_suffix('.js').read_text()
    expected = b'terminal and watch ok\n'
    files = {}
    with tarfile.open(args.package) as archive:
        node, = [m for m in archive if m.isfile() and m.name.endswith('/lib/node')]
        base = node.name[:-len('lib/node')]
        for m in archive:
            if not m.isfile() or not m.name.startswith(base):
                continue
            name = m.name[len(base):]
            if name != 'lib/node' and not name.startswith('lib/vscode/node_modules/node-pty/'):
                continue
            if name.endswith(('.node', '.js', '/package.json', '/node')):
                if any(p in ('', '.', '..') for p in name.split('/')):
                    raise ValueError(name)
                files[name] = archive.extractfile(m).read()
    if args.native:
        with tempfile.TemporaryDirectory() as tmp:
            folder = Path(tmp).resolve()
            for name, data in files.items():
                entry = folder / name
                entry.parent.mkdir(parents=True, exist_ok=True)
                entry.write_bytes(data)
            binary = folder / 'lib/node'
            binary.chmod(0o700)
            result = subprocess.run([binary, '-e', js, folder, folder], env=ENV,
                                    cwd=folder, capture_output=True, timeout=10)
            if (result.returncode, result.stdout, result.stderr) != (0, expected, b''):
                raise ValueError(result)
            print('native terminal and watch ok', flush=True)
    data = {f'{PREFIX}/{name}': payload for name, payload in files.items()}
    data['usr/bin/init'] = args.init.read_bytes()
    for path in ('usr/bin/dash', LIB + '/libutil.so.1'):
        data[path] = (args.debian / path).read_bytes()
    dirs = sorted({str(d) for f in data for d in Path(f).parents if len(d.parts) >= 3 and str(d) != LIB})
    volume = userspace(args.root, (), LIBS, data, directories=dirs)
    argv = ['/usr/bin/init', f'/{PREFIX}/lib/node', '-e', js, '/' + PREFIX, '/tmp']
    for image in args.images:
        print(image, flush=True)
        with tempfile.TemporaryDirectory() as tmp:
            folder = Path(tmp)
            ram = bundle(image, volume, argv, b'')
            try:
                result = run(args.runner, folder / 'boot.ram', ram, expected, 0x4d350000,
                             (folder / 'disk', '65536'), expected_missing=(425,))
            except ValueError as error:
                out = re.sub(r'OUTPUT ([0-9a-f]+)', lambda m: bytes.fromhex(
                    m[1]).decode(errors='replace'), str(error))
                raise RuntimeError(out) from None
            print('terminal and watch ok', *result, flush=True)


if __name__ == '__main__':
    main()
