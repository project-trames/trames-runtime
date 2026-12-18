#!/usr/bin/env python3
# SPDX-License-Identifier: GPL-3.0-or-later
"""Pack a GPU probe with an existing Session kernel and optionally run the monitor."""
import argparse
import os
from pathlib import Path
import re
import subprocess
import tempfile

from arm_session import pack
from session_probes import build_probes


def main():
    cli = argparse.ArgumentParser(description=__doc__)
    cli.add_argument('kernel', type=Path)
    cli.add_argument('image', type=Path)
    cli.add_argument('--monitor', type=Path)
    cli.add_argument('--memory-mib', type=int, default=512)
    args = cli.parse_args()
    with args.kernel.open('rb') as f:
        machine = int.from_bytes(f.read(20)[18:20], 'little')
    if machine not in (62, 183):
        cli.error('expected an amd64 or AArch64 Session kernel')
    with tempfile.TemporaryDirectory() as tmp:
        probe, = build_probes(Path(tmp), machine == 62, ['session_gpu'])
        image = pack(args.kernel, probe.read_bytes(), args.memory_mib << 20)
        args.image.write_bytes(image)
    if not args.monitor:
        return
    result = subprocess.run([args.monitor.resolve(), args.image, '--capture', '25'],
                            env=dict(os.environ, TRAMES_SESSION_GPU='1'),
                            stdout=subprocess.PIPE, stderr=subprocess.STDOUT,
                            timeout=35, text=True)
    print(result.stdout, end='')
    result.check_returncode()
    if not re.search(r'^CAPTURE 0 0 0$', result.stdout, re.M):
        raise SystemExit('Guest GPU verification failed')
    if not re.search(r'^GPU exits=\d+ submit=8 tapes=8 polls=\d+ upload=\d+ download=\d+ lost=0$',
                     result.stdout, re.M):
        raise SystemExit('incomplete device report')


if __name__ == '__main__':
    main()
