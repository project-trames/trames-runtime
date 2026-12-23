#!/usr/bin/env python3
# SPDX-License-Identifier: GPL-3.0-or-later
"""Require internal Session work to stay in Guest even with idle devices attached."""
import argparse
from contextlib import ExitStack
import os
from pathlib import Path
import re
import socket
import struct
import subprocess
import tempfile

from arm_session import launch, pack, payload, sized
from arm_session_check import capture
from arm_session_smp import CASES
from session_probes import build_probes
from session_resident import disk_requests, entry
from session_returns import verify as verify_returns
from session_writes import verify_monitor_returns


def programs(directory, amd64, *, short_timeout=False, with_affinity=False):
    names = ('session_entropy', 'session_rights', 'session_returns', 'session_uaccess', 'session_futex')
    if with_affinity:
        names += ('session_affinity',)
    for probe in build_probes(directory, amd64, names):
        yield probe.name.removeprefix('session_'), probe.read_bytes(), 0
    threads = bytearray(payload(directory, amd64, threads=True).read_bytes())
    fields = threads.index(b'M5thread') + 8
    for name in ('threads', 'timeout', 'unmap'):
        mode, waves, rounds, code = CASES[name]
        struct.pack_into('<III', threads, fields, waves, rounds, mode)
        yield name, bytes(threads), code
        if short_timeout and name == 'timeout':
            struct.pack_into('<I', threads, fields, 1)
            yield 'timeout1', bytes(threads), code


def persistent_images(directory, kernel, amd64):
    # Install and reopen the same program. The control volume also
    # contains a data file. No host bind mounts.
    journal, = build_probes(directory, amd64, ['session_journal'])
    probes = programs(directory, amd64, short_timeout=True)
    for name, user, status in (*probes, ('journal', journal.read_bytes(), 0)):
        root = entry(b'probe', user)
        args = ['/probe']
        if name == 'journal':
            # Positive control. Two rename/checkpoint cycles must be visible
            # between the same measurement points as internal tasks.
            root += entry(b'data', b'O' * 4096)
            args.append('write')
        yield name, status, pack(kernel, launch(root, ['/probe'], [], b'')), pack(
            kernel, launch(b'', args, [], b'', reopen=True))


def shell_image(kernel, name):
    # Match the foreground shell's runtime mounts. The first boot can
    # create /dev/shm in a minimal image. Reopen after it has settled.
    login = b'TRAMESD3' + struct.pack('<3Q', 0, 0, 0) + sized(b'/')
    args = ['/probe', 'write'] if name == 'journal' else ['/probe']
    return pack(kernel, login + launch(b'', args, [], b'', reopen=True)[8:])


def run(monitor, image, config, *, disk=None, initialize=False):
    args = [monitor, image, '--capture', '25']
    env = dict(os.environ, TRAMES_SESSION_GPU='1',
               TRAMES_SESSION_DISPLAY='0' if config == 'gpu' else '1')
    env.pop('TRAMES_SESSION_DISPLAY_VERIFY', None)
    with ExitStack() as stack:
        listeners = []
        kwargs = {}
        if 'vhost' in config:
            from session_taps import isolated_pair
            vm, peer = stack.enter_context(isolated_pair())
            args.extend(['--tap-fd', str(vm), '256'])
            kwargs['pass_fds'] = (vm,)

        def listen(option, *params):
            listener = stack.enter_context(socket.socket())
            listener.bind(('127.0.0.1', 0))
            listener.listen(1)
            args.extend([option, str(listener.getsockname()[1]), *params])
            listeners.append(listener)

        if 'net' in config:
            listen('--net-stream', '256')
        if disk is not None:
            args.extend(['--init-disk' if initialize else '--disk', disk])
        if 'tty' in config:
            listen('--console', '24', '80', '65536')
        # No input is sent. Keep the sockets open through monitor shutdown.
        result = subprocess.run(args, capture_output=True, env=env, timeout=30, **kwargs)
        if result.returncode:
            raise ValueError((config, result.returncode, result.stdout[-480:], result.stderr[-480:]))
        if 'vhost' in config:
            import select
            if select.select([peer], [], [], 0)[0]:
                raise ValueError('unexpected frame on isolated TAP')
        for listener in listeners:
            listener.settimeout(2)
            conn, _ = listener.accept()
            with conn:
                conn.settimeout(2)
                if conn.recv(1):
                    raise ValueError('unexpected external output')
        return result.stdout, result.stderr


def verify(config, name, expected, cpus, data, report, *, stage=None, amd64=False):
    data = data.replace(b'\r\n', b'\n')
    header, code, out, err = capture(data)
    if code != expected or err or (out and name != 'returns'):
        raise ValueError((config, name, code, len(out), err[:120]))
    if stage is None:
        verify_monitor_returns(header, cpus)
    if name == 'returns':
        verify_returns(data, require_reuse=True)
    # Missing evidence of a requested grant is not a successful idle run.
    for prefix, enabled in ((b'GPU exits=0 ', True), (b'DISPLAY frames=0 ', config != 'gpu'),
                            (b'Ethernet rx=0 tx=0', 'net' in config)):
        field = prefix.split(b'=')[0] + b'='
        records = [line for line in report.splitlines() if line.startswith(field)]
        if len(records) != int(enabled) or (enabled and not records[0].startswith(prefix)):
            raise ValueError((config, name, prefix, records))
    if stage is not None:
        return verify_disk(name, header, cpus, stage, amd64)


def verify_disk(name, header, cpus, stage, amd64):
    total, counts = disk_requests(name, header, cpus)
    phases, = re.findall(rb'^DISK_PHASE startup=(\d+) running=(\d+) shutdown=(\d+)$', header, re.M)
    start, running, stop = map(int, phases)
    if not start or start + running + stop != total:
        raise ValueError(('disk phases', name, phases, total))
    if name == 'journal':
        # Reading /data is physical I/O. Subsequent boots also persist two
        # checkpoints. Neither may disappear from phase accounting.
        if not running or (stage != 'init' and
                           (counts.get(16) != (2, 0, 0) or counts.get(32, (0,))[0] != 2)):
            raise ValueError(('missing journal writes', stage, phases, counts))
        return
    # arm_threads.S race_parent/race_peer are in the second executable
    # page. Its cold demand read is the only I/O inside this workload.
    fault = name in ('timeout', 'timeout1') and not amd64
    if running != int(fault) or (fault and counts.get(29) != (1, 4096, 0)):
        raise ValueError(('unexpected internal request', name, stage, phases, counts))
    # Bound lifecycle work separately. A direct archive launch has live
    # socket entries on disk. A shell uses tmpfs and may create /dev/shm
    # once. After that no file can be dirtied by the device grants.
    split = name in ('threads', 'unmap', 'timeout', 'timeout1')
    limit, closes = {'init': (25, 1), 'boot': (12, 3), 'first': (9, 3), 'shell': (7, 0)}[stage]
    if start > limit + 3 * split or stop > closes:
        raise ValueError(('extra lifecycle work', name, stage, phases, counts))
    if stage == 'shell':
        # Smaller programs use READ_ONCE. The assembly ELF instead has
        # separate code and writable segments, sharing one open handle.
        expected = {2: 1, 6: 2, 12: 1, 24: 1, 28: 1}
        expected.update({5: 1, 18: 2, 23: 1} if split else {29: 1})
        if fault:
            expected[29] = 1
        if {op: v[0] for op, v in counts.items()} != expected:
            raise ValueError(('unexpected shell requests', name, counts))
    return (start, running, stop), counts


def persistent_cases(directory, kernel, amd64):
    for name, status, init, boot in persistent_images(directory, kernel, amd64):
        shell = shell_image(kernel, name)
        for stage, ram in (('init', init), ('boot', boot), ('first', shell), ('shell', shell)):
            yield name, status, stage, ram


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument('kernel', type=Path, help='Session kernel built with write_probe=True')
    parser.add_argument('--monitor', type=Path, required=True,
                        help='Session monitor with GPU, network and console support')
    parser.add_argument('--persistent', action='store_true', help='attach a private disk and check each phase')
    parser.add_argument('--vhost', action='store_true', help='use isolated Linux TAP instead of Ethernet stream')
    options = parser.parse_args()
    with options.kernel.open('rb') as f:
        f.seek(18)
        amd64 = struct.unpack('<H', f.read(2))[0] == 62
    with tempfile.TemporaryDirectory() as tmp:
        directory = Path(tmp)
        image = directory / 'internal.ram'
        if options.persistent:
            samples = {}
            for name, status, stage, ram in persistent_cases(directory, options.kernel, amd64):
                cpus, = struct.unpack_from('<Q', ram, 0x100000 + 16 * 8)
                config = 'vhost' if options.vhost else 'net'
                if name != 'returns':
                    config += '-tty'
                image.write_bytes(ram)
                data, report = run(options.monitor.resolve(), image, config,
                                   disk=directory / name, initialize=stage == 'init')
                sample = verify(config, name, status, cpus, data, report, stage=stage, amd64=amd64)
                if name == 'timeout':
                    samples[stage] = sample
                elif name == 'timeout1' and sample != samples[stage]:
                    raise ValueError(('disk requests changed with futex count', stage))
                print(name, config, stage, 'ok', flush=True)
            return
        for name, user, expected in programs(directory, amd64, with_affinity=True):
            ram = pack(options.kernel, user)
            cpus, = struct.unpack_from('<Q', ram, 0x100000 + 16 * 8)
            if name == 'affinity' and cpus < 2:
                continue
            image.write_bytes(ram)
            for config in ('gpu', 'display', 'tty', 'net', 'net-tty'):
                # The returns probe writes its result to stdout, which a
                # connected PTY would legitimately send to an external peer.
                if name == 'returns' and 'tty' in config:
                    continue
                if options.vhost:
                    config = config.replace('net', 'vhost')
                data, report = run(options.monitor.resolve(), image, config)
                verify(config, name, expected, cpus, data, report)
                print(name, config, 'ok', flush=True)


if __name__ == '__main__':
    main()
