#!/usr/bin/env python3
# SPDX-License-Identifier: GPL-3.0-or-later
"""Alternate two stopped, disposable desktop environments on the same machine."""
import argparse
import hashlib
import json
import os
from pathlib import Path
import secrets
import subprocess
import threading
import time
import traceback
from types import SimpleNamespace

import session_product_firefox as firefox


# Use one exec stream. A fresh 'exec' after a crash can boot a replacement VM
# with the same PID. Avoid even a fork when collecting pressure after a failure.
SHELL = r'''
snapshot() {
    for path in /proc/vmstat /proc/pressure/memory /proc/meminfo; do
        echo "$path"
        if test -r "$path"; then
            while IFS= read -r line; do echo "$line"; done < "$path"
        fi
    done
}
echo "begin $1 $$"
snapshot
echo "ready $1 $$"
IFS= read -r reply || exit 1
snapshot
echo "end $reply $$"
'''


def observed(live, output, work, status):
    """Record application and original-session outcomes independently."""
    hello, challenge = secrets.token_hex(12), secrets.token_hex(12)
    status.update(application=False, survived=False)
    with (output / 'observer.err').open('wb') as errors, subprocess.Popen(
            live + ['/bin/sh', '-c', SHELL, 'observer', hello],
            stdin=subprocess.PIPE, stdout=subprocess.PIPE, stderr=errors) as peer:
        watchdog = threading.Timer(30, peer.kill)
        watchdog.start()
        try:
            first = peer.stdout.readline().strip().split()
            if len(first) != 3 or first[:2] != [b'begin', hello.encode()] or not first[2].isdigit():
                raise RuntimeError(('observer failed to start', first))
            pid = first[2]
            status['pid'] = int(pid)
            with (output / 'before.txt').open('wb') as data:
                for line in peer.stdout:
                    if line.strip() == b'ready ' + hello.encode() + b' ' + pid:
                        break
                    data.write(line)
                else:
                    raise RuntimeError('observer disconnected before workload')
            watchdog.cancel()
            print('observer ready', int(pid), flush=True)
            try:
                work()
                status['application'] = True
            finally:
                try:
                    # Drain the same BufferedReader that consumed the start marker.
                    tail, _ = peer.communicate((challenge + '\n').encode(), timeout=30)
                    (output / 'after.txt').write_bytes(tail)
                    lines = tail.splitlines()
                    status['survived'] = (peer.returncode == 0 and bool(lines) and
                                          lines[-1] == b'end ' + challenge.encode() + b' ' + pid)
                    status['observer_exit'] = peer.returncode
                except (OSError, subprocess.TimeoutExpired) as error:
                    status['observer_error'] = str(error)
            if not status['survived']:
                raise RuntimeError('original session did not answer on its open stream')
        finally:
            watchdog.cancel()
            if peer.poll() is None:
                peer.kill()


def run(args):
    args.output.mkdir(parents=True)
    modes = {'guest': args.guest, 'hosted': args.hosted}
    order = [m for m, name in modes.items() if name]
    if args.hosted_first:
        order.reverse()
    report = dict(cpus=args.cpus, memory_mib=args.memory_mib, rounds=args.rounds,
                  runner=args.runner.name, order=order, trials=[])
    digest = hashlib.sha256()
    with args.runner.open('rb') as runner:
        for chunk in iter(lambda: runner.read(1 << 20), b''):
            digest.update(chunk)
    report['runner_sha256'] = digest.hexdigest()
    if args.phases:
        source = Path(__file__).with_name('arm_interactive.js').read_text()
        report['phase_server_sha256'] = hashlib.sha256(source.encode()).hexdigest()
    (args.output / 'runs.json').write_text(json.dumps(report, indent=2))
    for i in range(args.rounds):
        for mode in (order if i % 2 == 0 else order[::-1]):
            output = args.output / f'{i+1:02}-{mode}'
            output.mkdir()
            options = SimpleNamespace(runner=args.runner, environment=modes[mode],
                                      cpus=args.cpus, memory_mib=args.memory_mib,
                                      hosted=mode == 'hosted', output=output, timeout=args.timeout,
                                      phases=args.phases)
            status = dict(mode=mode, pair=i+1, directory=output.name, complete=False)
            report['trials'].append(status)
            print('starting', output.name, flush=True)
            began = time.monotonic()
            try:
                with firefox.running(options) as live:
                    status['start_s'] = time.monotonic() - began
                    observed(live, output, lambda: firefox.interactive(options, live), status)
                    stopping = time.monotonic()
                status['stop_s'] = time.monotonic() - stopping
                status['complete'] = True
            except Exception:
                status['error'] = traceback.format_exc()
                traceback.print_exc()
            finally:
                status['elapsed_s'] = round(time.monotonic() - began, 3)
                temporary = args.output / 'runs.tmp'
                temporary.write_text(json.dumps(report, indent=2))
                temporary.replace(args.output / 'runs.json')
                print('trial', status, flush=True)
            # A disconnected owner or failed stop needs investigation. Do
            # not implicitly reboot or reuse a possibly running environment.
            if not status['complete']:
                return 1
    return 0


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument('runner', type=Path)
    parser.add_argument('output', type=Path, help='new output directory')
    parser.add_argument('--hosted', help='stopped Hosted test environment, preconfigured resources')
    parser.add_argument('--guest', help='stopped Guest test environment with the same fixture')
    parser.add_argument('--hosted-first', action='store_true')
    parser.add_argument('--phases', action='store_true',
                        help='diagnostic run with Node and Marionette timing on both ends')
    parser.add_argument('--rounds', type=int, default=5)
    parser.add_argument('--cpus', type=int, default=4)
    parser.add_argument('--memory-mib', type=int, default=2048)
    parser.add_argument('--timeout', type=int, default=190)
    args = parser.parse_args()
    if not (args.hosted or args.guest) or args.hosted == args.guest:
        parser.error('specify one test environment or two distinct environments')
    if min(args.cpus, args.memory_mib, args.rounds, args.timeout) <= 0:
        parser.error('counts and timeout must be positive')
    if os.getenv('TRAMES_WHPX_SAMPLE_FILE') and (args.hosted or args.rounds != 1):
        parser.error('use a separate single Guest run for WHPX sampling')
    return run(args)


if __name__ == '__main__':
    raise SystemExit(main())
