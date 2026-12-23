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
    cli.add_argument('--require-queue-events', action='store_true',
                     help='require the external event owner to accept all compute submissions')
    mode = cli.add_mutually_exclusive_group()
    mode.add_argument('--entry', action='store_true',
                      help='exercise concurrent executable reads, split stubs and SIGILL')
    mode.add_argument('--wayland', choices=('shm', 'vulkan'),
                      help='exercise an XDG window with the monitor display grant')
    cli.add_argument('--memory-mib', type=int, default=512)
    args = cli.parse_args()
    with args.kernel.open('rb') as f:
        machine = int.from_bytes(f.read(20)[18:20], 'little')
    if machine not in (62, 183):
        cli.error('expected an amd64 or AArch64 Session kernel')
    name = {None: 'session_gpu', 'shm': 'session_wayland',
            'vulkan': 'session_wayland_gpu'}[args.wayland]
    if args.entry:
        name = 'session_gpu_entry'
    with tempfile.TemporaryDirectory() as tmp:
        probe, = build_probes(Path(tmp), machine == 62, [name])
        image = pack(args.kernel, probe.read_bytes(), args.memory_mib << 20)
        args.image.write_bytes(image)
    if args.require_queue_events and (not args.monitor or args.entry or args.wayland):
        cli.error('--require-queue-events needs the compute probe and a monitor')
    if not args.monitor:
        return
    env = dict(os.environ, TRAMES_SESSION_GPU='1',
               TRAMES_SESSION_DISPLAY='1' if args.wayland else '0')
    if args.wayland:
        env['TRAMES_SESSION_DISPLAY_VERIFY'] = '1'
    result = subprocess.run([args.monitor.resolve(), args.image, '--capture', '25'],
                            env=env,
                            stdout=subprocess.PIPE, stderr=subprocess.STDOUT,
                            timeout=35, text=True)
    print(result.stdout, end='')
    result.check_returncode()
    if not re.search(r'^CAPTURE 0 0 0$', result.stdout, re.M):
        raise SystemExit('Guest GPU verification failed')
    gpu = int(args.wayland == 'vulkan')
    if args.wayland:
        checksum = sum(0xff112233 + i + j for i in range(3) for j in range(2048))
        expected = f'DISPLAY frames=3 first=ff112233 last=ff112235 gpu={gpu} checksum={checksum}'
        if expected not in result.stdout.splitlines():
            raise SystemExit('incomplete Wayland scene or wrong SHM pixels')
    elif 'DISPLAY frames=' in result.stdout:
        raise SystemExit('unexpected display grant')
    count = gpu if args.wayland or args.entry else 8
    if not re.search(rf'^GPU exits=\d+ submit={count} tapes={count} polls=\d+ upload=\d+ download=\d+ lost=0$',
                     result.stdout, re.M):
        raise SystemExit('incomplete device report')
    if args.require_queue_events and f'GPU queued={count}' not in result.stdout.splitlines():
        raise SystemExit('missing asynchronous queue submissions')


if __name__ == '__main__':
    main()
