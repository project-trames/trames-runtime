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


def entry(name, payload):
    return sized(name) + struct.pack('<QQQqQ', 0o755, 0, 0, 0, 1) + sized(payload)


def prepare(folder, kernel, amd64):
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
    return disk_requests(name, header, cpus)


def disk_requests(name, header, cpus):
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
        if name != 'init' and counts.keys() & {7, 10, 14, 16, 17, 19, 30, 31, 32}:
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


def verify_recovery(results, cpus, *, journal=False, manifest=False):
    for name in ('discard', 'torn', 'clean'):
        returns, counts = account(name, results[name], cpus)
        if name == 'torn':
            # An ordered publication contains the root sync. The isolated
            # object cleanup must still have a separate pre-publication sync.
            if counts.get(8) != (2, 0, 0):
                raise ValueError(('missing recovery cleanup', counts))
            if 32 in counts:
                if (counts[32][0] != 1 or counts.get(12) != (1, 0, 0)
                        or counts.keys() & {10, 14, 15, 16, 17}):
                    raise ValueError(('redundant recovery operations', counts))
            elif (manifest or not {7, 10, 14, 17} <= counts.keys()
                  or counts.get(12, (0,))[0] not in (2, 3)):
                raise ValueError(('missing recovery publication', counts))
            elif journal and (counts.keys() & {15, 16} or counts[12][0] != 2):
                raise ValueError(('redundant journal reset', counts))
        elif (counts.get(12) != (1, 0, 0)
              or counts.get(8, (0,))[0] != int(name == 'discard')
              or counts.keys() & {1, 7, 10, 14, 16, 17, 32}):
            raise ValueError(('unexpected recovery requests', name, counts))
        print(name, 'disk returns', returns)


JOURNAL_CASES = ('jinit', 'existing', 'missing', 'reopen', 'reread')


def journal_images(folder, kernel, amd64, *, wide=False):
    probe, = build_probes(folder, amd64, ['session_journal'])
    root = entry(b'probe', probe.read_bytes()) + entry(b'data', b'O' * 4096)
    if wide:
        # Directories enlarge the manifest without extra object-file traffic.
        directory = struct.pack('<QQQqQ', 0o755, 0, 0, 0, 0)
        root += b''.join(sized(f'd{i:048d}'.encode()) + directory for i in range(1536))
    for name in JOURNAL_CASES:
        init = name == 'jinit'
        args = ['/probe'] if init else ['/probe', 'read' if name in ('reopen', 'reread') else 'write']
        boot = launch(root if init else b'', args, [], b'', reopen=not init)
        yield name, pack(kernel, boot)


def verify_journal(results, cpus, *, manifest=False, wide=False):
    samples = {}
    for name in JOURNAL_CASES:
        returns, counts = account(name, results[name], cpus)
        if 15 in counts or (manifest and 10 in counts):
            raise ValueError(('standalone seek or rename', name, counts))
        if name == 'jinit' and (16 in counts or (manifest and 32 not in counts)):
            raise ValueError(('standalone initial reset', counts))
        if name in ('existing', 'missing'):
            if counts.get(16) != (2, 0, 0):
                raise ValueError(('expected two journal resets', name, counts))
            if 32 in counts:
                calls, size, _ = counts[32]
                # Two snapshots of equal length. A full window uses a 17-page
                # stride and a 16-word Packet on both Session ABIs.
                window = 17 * 4096 - 16 * 8
                chunks = (size // 2 + window - 1) // window
                if (size % 2 or calls != 2 * chunks or (chunks > 1) != wide
                        or counts.get(7) != (1, 0, 0) or 10 in counts):
                    raise ValueError(('unexpected manifest windows', name, counts))
            elif manifest or counts.get(10) != (2, 0, 0):
                raise ValueError(('expected two checkpoints', name, counts))
            samples[name] = counts
        # Rename changes ctime, so the first read can persist atime.
        # The identical next boot has no reason to republish.
        if name == 'reread' and counts.keys() & {7, 10, 14, 16, 17, 32}:
            raise ValueError(('unexpected clean restart write', counts))
        print(name, 'disk returns', returns)
    existing = samples['existing'].copy()
    missing = samples['missing'].copy()
    # The compound operation includes both publication barriers.
    separate = 1 if 32 in existing else 3
    if (existing.pop(12, None) != (separate, 0, 0)
            or missing.pop(12, None) != (separate + 1, 0, 0)
            or missing != existing):
        raise ValueError(('journal creation should add one directory sync', samples))


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument('--kernel', type=Path, required=True)
    parser.add_argument('--monitor', type=Path, required=True)
    parser.add_argument('--cpus', type=int, required=True)
    parser.add_argument('--amd64', action='store_true')
    parser.add_argument('--streamed', action='store_true', help='require single-window volume reads')
    parser.add_argument('--ordered', action='store_true',
                        help='also require a single ordered mount barrier')
    parser.add_argument('--journal', action='store_true',
                        help='also require positioned journal I/O and test checkpoints')
    parser.add_argument('--manifest', action='store_true',
                        help='require ordered single- and multi-window manifest writes')
    args = parser.parse_args()
    args.journal |= args.manifest
    args.ordered |= args.journal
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
            verify_recovery(results, args.cpus, journal=args.journal, manifest=args.manifest)
        if not args.journal:
            return
        for wide in ((False, True) if args.manifest else (False,)):
            disk = folder / ('wide' if wide else 'journal')
            for name, data in journal_images(folder, args.kernel, args.amd64, wide=wide):
                image.write_bytes(data)
                flag = '--init-disk' if name == 'jinit' else '--disk'
                if name == 'missing':
                    (disk / 'manifest.wal').unlink()
                results[name] = subprocess.check_output(
                    [args.monitor, image, '--capture', '20', flag, disk], timeout=30)
                if (disk / 'manifest.wal').stat().st_size:
                    raise ValueError(('uncleared journal', name))
            verify_journal(results, args.cpus, manifest=args.manifest, wide=wide)


if __name__ == '__main__':
    main()
