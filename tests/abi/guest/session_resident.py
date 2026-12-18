#!/usr/bin/env python3
# SPDX-License-Identifier: GPL-3.0-or-later
"""Count monitor returns for resident private files with SESSION_DISK_STATS."""
import argparse
from pathlib import Path
import re
import struct
import subprocess
import tempfile

from arm_session import launch, pack, sized
from arm_session_check import capture
from session_probes import build_probes
from session_writes import monitor_returns


CASES = ('init', *(mode + n for mode in 'orwesm' for n in ('1', '128')))


def prepare(folder, kernel, amd64):
    def entry(name, payload):
        return sized(name) + struct.pack('<QQQqQ', 0o755, 0, 0, 0, 1) + sized(payload)

    probe, = build_probes(folder, amd64, ['session_resident'])
    root = entry(b'probe', probe.read_bytes()) + entry(b'data', b'O' * 4096)
    for name in CASES:
        init = name == 'init'
        args = ['/probe'] if init else ['/probe', name[0]]
        if name.endswith('128'):
            args.append('many')
        boot = launch(root if init else b'', args, [], b'', reopen=not init)
        yield name, pack(kernel, boot)


def account(name, report, cpus):
    header, code, out, err = capture(report.replace(b'\r\n', b'\n'))
    if (code, out, err) != (0, b'', b''):
        raise ValueError((name, code, out[:160], err[:160]))
    rows = re.findall(rb'^DISK op=(\d+) calls=(\d+) requested=(\d+) errors=(\d+)$',
                      header, re.M)
    counts = {int(op): (int(n), int(size), int(errors)) for op, n, size, errors in rows}
    returns = sum(monitor_returns(header, cpus)) - cpus
    if not rows or len(rows) != len(counts) or sum(v[0] for v in counts.values()) != returns:
        raise ValueError(('unaccounted returns', name, returns, counts))
    if any(v[2] for v in counts.values()):
        raise ValueError(('disk error', name, counts))
    return returns, counts


def verify(results, cpus, *, streamed=False, ordered=False):
    totals = {}
    for name in CASES:
        returns, counts = account(name, results[name], cpus)
        # A fixed cost on both sides would escape the repetition check.
        # RECORD, RENAME, WRITE, SET_LEN, SYNC, WRITE_AT and the one-shot
        # write/sync calls have no place in a clean read-only reboot.
        if name != 'init' and counts.keys() & {7, 10, 14, 16, 17, 19, 30, 31}:
            raise ValueError(('unexpected clean-volume writeback', name, counts))
        # Both files and the directory fit in single windows. STREAM_IO
        # must not create a cursor or query EOF via an independent call.
        if (streamed or ordered) and name != 'init':
            if counts.keys() & {3, 5, 13, 18, 23, 27}:
                raise ValueError(('unexpected handle or discovery', name, counts))
            for op, maximum in ((1, 1), (2, 1), (6, 2), (20, int(name.startswith('s'))),
                                (24, 1), (28, 1), (29, 2)):
                if counts.get(op, (0,))[0] > maximum:
                    raise ValueError(('redundant disk request', name, op, counts))
            if ordered:
                # One acknowledged request covers both directory syncs
                # and validation/removal of the temporary manifest.
                if counts.get(12) != (1, 0, 0) or counts.keys() & {1, 8}:
                    raise ValueError(('unexpected mount barrier', name, counts))
        # Compare operation vectors too, so an extra OPEN cannot hide behind
        # a missing SYNC or a short transfer. Never assume a fixed boot cost.
        totals[name] = counts
        print(name, 'disk returns', returns)
        if name.endswith('128') and counts != totals[name[0] + '1']:
            raise ValueError(('resident file crossed the boundary', name, counts, totals[name[0] + '1']))


def recovery_cases(volume):
    """Inject only into the probe's private volume, with the monitor stopped."""
    pending = volume / 'manifest.new'
    orphan = volume / 'objects' / '0000000000000001.abcdef1234567890.old'
    log = volume / 'manifest.wal'
    for name in ('discard', 'torn', 'clean'):
        if name != 'clean':
            for path in (pending, orphan):
                with path.open('xb') as stream:
                    stream.write(b'interrupted')
        if name == 'torn':
            with log.open('ab') as stream:
                stream.write(b'TRMWAL02')
        yield name
        if pending.exists() or orphan.exists() or log.stat().st_size:
            raise ValueError(('incomplete recovery', name))


def verify_recovery(results, cpus):
    for name in ('discard', 'torn', 'clean'):
        returns, counts = account(name, results[name], cpus)
        if name == 'torn':
            # Keep the object barrier separate from manifest publication.
            # The current provider also syncs the root after opening the log.
            if (not {7, 10, 14, 16, 17} <= counts.keys() or counts.get(8) != (2, 0, 0)
                    or counts.get(12) != (3, 0, 0)):
                raise ValueError(('missing recovery publication', counts))
        elif (counts.get(12) != (1, 0, 0)
              or counts.get(8, (0,))[0] != int(name == 'discard')
              or counts.keys() & {1, 7, 10, 14, 16, 17}):
            raise ValueError(('unexpected recovery requests', name, counts))
        print(name, 'disk returns', returns)


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument('--kernel', type=Path, required=True)
    parser.add_argument('--monitor', type=Path, required=True)
    parser.add_argument('--cpus', type=int, required=True)
    parser.add_argument('--amd64', action='store_true')
    parser.add_argument('--streamed', action='store_true', help='require single-window volume reads')
    parser.add_argument('--ordered', action='store_true',
                        help='also require a single ordered mount barrier')
    args = parser.parse_args()
    with tempfile.TemporaryDirectory() as tmp:
        folder = Path(tmp)
        image = folder / 'boot.ram'
        results = {}
        for name, data in prepare(folder, args.kernel, args.amd64):
            image.write_bytes(data)
            flag = '--init-disk' if name == 'init' else '--disk'
            results[name] = subprocess.check_output(
                [args.monitor, image, '--capture', '20', flag, folder / 'disk'], timeout=30)
        verify(results, args.cpus, streamed=args.streamed, ordered=args.ordered)
        if args.ordered:
            # Reuse the last (m128) boot, including its mapped data checks.
            for name in recovery_cases(folder / 'disk'):
                results[name] = subprocess.check_output(
                    [args.monitor, image, '--capture', '20', '--disk', folder / 'disk'], timeout=30)
            verify_recovery(results, args.cpus)


if __name__ == '__main__':
    main()
