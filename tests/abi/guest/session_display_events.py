#!/usr/bin/env python3
# SPDX-License-Identifier: GPL-3.0-or-later
"""Count returns for 64 Wayland connections and two rounds of sync."""
import argparse
import os
from pathlib import Path
import re
import subprocess
import tempfile

from arm_session import pack
from arm_session_check import capture
from session_probes import build_probes
from session_writes import monitor_returns


def verify(report, cpus):
    header, code, out, err = capture(report.replace(b'\r\n', b'\n'))
    if (code, out, err) != (0, b'', b''):
        raise ValueError(('display sync failed', code, out[:160], err[:160]))
    total = sum(monitor_returns(header, cpus)) - cpus
    calls, = re.findall(rb'^GPU exits=(\d+) .* lost=0$', header, re.M)
    # The test compositor flushes callback.done and delete_id together.
    # One connection, two sends, two replies and one close per client.
    if total != int(calls) or total != 64 * 6:
        raise ValueError(('inspect extra returns or fragmented replies', total, calls))
    print('Wayland clients=64 sync=128 nonterminal=', total, sep='')


def main():
    cli = argparse.ArgumentParser(description=__doc__)
    cli.add_argument('--kernel', required=True, type=Path)
    cli.add_argument('--monitor', required=True, type=Path)
    cli.add_argument('--cpus', required=True, type=int)
    args = cli.parse_args()
    with args.kernel.open('rb') as f:
        machine = int.from_bytes(f.read(20)[18:20], 'little')
    if machine not in (62, 183):
        cli.error('expected an amd64 or AArch64 Session kernel')
    with tempfile.TemporaryDirectory() as tmp:
        folder = Path(tmp)
        probe, = build_probes(folder, machine == 62, ['session_display_events'])
        image = folder / 'display.ram'
        image.write_bytes(pack(args.kernel, probe.read_bytes(), 512 << 20))
        result = subprocess.run([args.monitor.resolve(), image, '--capture', '25'],
                                env=dict(os.environ, TRAMES_SESSION_GPU='1',
                                         TRAMES_SESSION_DISPLAY='1'),
                                stdout=subprocess.PIPE, stderr=subprocess.STDOUT,
                                timeout=35, check=True)
        verify(result.stdout, args.cpus)


if __name__ == '__main__':
    main()
