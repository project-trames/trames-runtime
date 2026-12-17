#!/usr/bin/env python3
# SPDX-License-Identifier: GPL-3.0-or-later
"""Native Linux reference for the Node, SQLite and PTY cases in session_code.py."""
import argparse
from pathlib import Path
import subprocess
import tarfile
import tempfile

from session_code import CONFIG, HOME, cases


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument('package', type=Path, help='trusted standalone release matching the native ISA')
    parser.add_argument('--amd64', action='store_true')
    args = parser.parse_args()
    with tempfile.TemporaryDirectory() as tmp:
        folder = Path(tmp).resolve()
        with tarfile.open(args.package) as package:
            package.extractall(folder, filter='data')
        root, = folder.iterdir()
        (folder / 'config.yaml').write_bytes(CONFIG)
        (folder / 'workspace').mkdir()
        for name, argv, env, stdin, expected in cases(args.amd64):
            if expected is None:
                continue  # Only start listeners inside the isolated VM.
            env.update(HOME=str(folder), TMPDIR=str(folder), PWD=str(folder))
            paths = {'/' + root.name: root, HOME + '/workspace': folder / 'workspace',
                     '/etc/config.yaml': folder / 'config.yaml'}
            for i, value in enumerate(argv):
                for prefix, path in paths.items():
                    if value == prefix or value.startswith(prefix + '/'):
                        argv[i] = str(path) + value[len(prefix):]
                        break
            run = subprocess.run(argv, env=env, cwd=folder, input=stdin, timeout=30,
                                 capture_output=True)
            if (run.returncode, run.stdout, run.stderr) != (0, expected, b''):
                raise ValueError((name, run.returncode, run.stdout[-512:], run.stderr[-512:]))
            print('native', name, expected, flush=True)


if __name__ == '__main__':
    main()
