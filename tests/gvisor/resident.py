#!/usr/bin/env python3
# SPDX-License-Identifier: GPL-3.0-or-later
"""Run a hash-checked gVisor plan in fresh resident Session VMs."""
import argparse
from collections import Counter
from concurrent.futures import ThreadPoolExecutor
import hashlib
import json
import math
from pathlib import Path
import re
import signal
import socket
import struct
import subprocess
import sys
import tempfile
import time

from run import (PEER_SUITES, SINGLE_CASE_SUITES, TRACEE_WAIT, UPSTREAM_WAIT_TIMEOUTS,
                 digest, guest_binary, guest_terminal, guest_wrapper, reference_nofile, save, suite_flags, watchdog)
from chunks import xml_rows

HERE = Path(__file__).resolve().parent
sys.path.insert(0, str(HERE.parent / 'abi/guest'))
from arm_session import filesystem, launch, pack, sized
from arm_session_check import capture


def executable(path, data):
    return sized(path.encode()) + struct.pack('<QQQqQ', 0o755, 0, 0, 0, 1) + sized(data)


def record(name, data):
    return executable('opt/gvisor/' + name, data)


def add_executables(root, files):
    hashes = {}
    for entry in files:
        guest, sep, host = entry.partition('=')
        if (not sep or not host or not guest.startswith('/') or guest in hashes or
                any(part in ('', '.', '..') for part in guest[1:].split('/')) or
                guest.startswith('/opt/gvisor/')):
            raise ValueError(f'invalid or duplicate fixture path {guest!r}')
        data = Path(host).read_bytes()
        hashes[guest] = hashlib.sha256(data).hexdigest()
        root += executable(guest[1:], data)
    return root, hashes


def command(suite, cases, nofile, *, test_on_gvisor=False):
    # Export actual GTest XML after the child has closed the file. Keep the
    # child's status and output separate, including binary stdout and stderr.
    work = '/tmp/gvisor'
    xml = work + '/result.xml'
    wrapper = 'rc=0; ' + guest_wrapper(
        suite, pid2=True, nofile=nofile, mount_fusectl=True, test_on_gvisor=test_on_gvisor)
    if suite == 'host_pty':
        _, wrapper = guest_terminal(suite, wrapper)
    wrapper += (' || rc=$?; if [ -f ' + xml + ' ]; then '
                'n=$(wc -c < ' + xml + '); cat ' + xml + '; '
                'printf "\\nTRAMES-XML %s\\n" "$n"; fi; exit "$rc"')
    return ['/bin/sh', '-ec', wrapper, 'trames-gvisor', work, *guest_binary(suite),
            *suite_flags(suite), '--gtest_color=no', '--gtest_filter=' + ':'.join(cases),
            '--gtest_output=xml:' + xml]


def split_xml(stdout):
    trailer = re.search(rb'\nTRAMES-XML [ \t]*(\d+)\n\Z', stdout)
    xml = None
    if trailer:
        start = trailer.start() - int(trailer[1])
        if start < 0:
            raise ValueError('truncated XML')
        xml = stdout[start:trailer.start()]
        stdout = stdout[:start]
    return stdout, xml


def groups(suite, cases, size):
    group = []
    for case in cases:
        if suite in SINGLE_CASE_SUITES or case == TRACEE_WAIT:
            if group:
                yield group
                group = []
            yield [case]
        else:
            group.append(case)
            if len(group) == size:
                yield group
                group = []
    if group:
        yield group


def select(reference, requested, binaries, machine):
    selected = []
    seen = set()
    for suite in reference['suites']:
        name = suite['name']
        if requested and name not in requested:
            continue
        if not re.fullmatch(r'[A-Za-z0-9_.+-]+', name) or name in seen:
            raise ValueError(f'invalid or duplicate suite {name}')
        seen.add(name)
        binary = binaries / (name + '_test')
        if digest(binary) != suite['sha256']:
            raise ValueError(f'ELF digest mismatch for {name}')
        with binary.open('rb') as stream:
            if stream.read(20)[18:] != machine:
                raise ValueError(f'wrong ABI for {name}')
        if len(set(suite['cases'])) != len(suite['cases']):
            raise ValueError(f'duplicate cases in {name}')
        selected.append(suite)
    if set(requested or ()) - seen or not any(s['cases'] for s in selected):
        raise ValueError('unknown suite or empty selection')
    return selected


def group_timeout(args, name, cases):
    # The monitor has no visibility into GTest progress. Bound a group by
    # the sum of the original per-case budgets, including deliberate waits.
    return sum(watchdog(args, name, case) for case in cases)


def monitor_run(args, ram, stem, name, timeout):
    cmd = [args.monitor.resolve(), ram, '--capture', str(math.ceil(timeout) + 5)]
    tty = name == 'host_pty' and args.console_pty
    if not tty and not args.isolated_ethernet:
        return subprocess.run(cmd, capture_output=True, timeout=timeout), None

    # Use the same board endpoints as the device tests. The Ethernet segment
    # has no peer or uplink. Never forward Ethernet traffic to the host stack.
    def drain(link):
        data = bytearray()
        while block := link.recv(65536):
            if tty:
                data.extend(block)
        return bytes(data)

    with socket.socket() as listener:
        listener.bind(('127.0.0.1', 0))
        listener.listen(1)
        listener.settimeout(min(10, timeout))
        port = str(listener.getsockname()[1])
        cmd.extend(['--console', port, '24', '80', '4096'] if tty else
                   ['--net-stream', port, '256'])
        start = time.monotonic()
        with subprocess.Popen(cmd, stdout=subprocess.PIPE, stderr=subprocess.PIPE) as process:
            try:
                link, _ = listener.accept()
                with link, ThreadPoolExecutor(1) as io:
                    link.settimeout(timeout)
                    reader = io.submit(drain, link)
                    try:
                        out, err = process.communicate(timeout=max(0, timeout - (time.monotonic() - start)))
                    except BaseException:
                        process.kill()
                        raise
                    data = reader.result()
            except OSError as exc:
                raise ValueError(f'board connection failed: {exc}') from exc
            finally:
                if process.poll() is None:
                    process.kill()
                    process.communicate()
            result = subprocess.CompletedProcess(cmd, process.returncode, out, err)
            if tty:
                stem.with_suffix('.console').write_bytes(data)
                # A Linux PTY applies ONLCR after wc measured the original XML.
                return result, data.replace(b'\r\n', b'\n')
            return result, None


def run_group(args, ram, stem, image, name, cases):
    ram.write_bytes(pack(args.kernel, image, args.memory_mib << 20))
    timeout = group_timeout(args, name, cases)
    started = time.monotonic()
    code = None
    monitor_code = None
    rows = None
    try:
        # Keep an independent fallback in the monitor, past our deadline.
        result, terminal = monitor_run(args, ram, stem, name, timeout)
        monitor_code = result.returncode
        stem.with_suffix('.monitor-stderr').write_bytes(result.stderr)
        if result.returncode:
            stem.with_suffix('.monitor').write_bytes(result.stdout)
            timed_out = monitor_code == 124 or (hasattr(signal, 'SIGALRM') and
                                               monitor_code == -signal.SIGALRM)
            status = 'timeout' if timed_out else 'crashed'
        else:
            header, code, out, err = capture(result.stdout)
            out, xml = split_xml(out if terminal is None else terminal)
            stem.with_suffix('.monitor').write_bytes(header)
            stem.with_suffix('.stdout').write_bytes(out)
            stderr = stem.with_suffix('.stderr')
            stderr.write_bytes(err)
            status = 'no_result' if code in (0, 1) else 'crashed'
            if xml is not None:
                path = stem.with_suffix('.xml')
                path.write_bytes(xml)
                rows = xml_rows(path, code, cases, stderr)
                status = 'invalid_result'
    except subprocess.TimeoutExpired as exc:
        stem.with_suffix('.monitor').write_bytes(exc.stdout or b'')
        stem.with_suffix('.monitor-stderr').write_bytes(exc.stderr or b'')
        status = 'timeout'
    except ValueError as exc:
        stem.with_suffix('.error').write_text(str(exc))
        status = 'invalid_result'
    seconds = time.monotonic() - started
    if rows is None:
        rows = [dict(case=case, status=status if len(cases) == 1 else 'incomplete_chunk',
                     messages=[status], seconds=seconds) for case in cases]
    return [dict(row, suite=name, code=code, monitor_code=monitor_code, timeout=timeout,
                 log_stem=stem.name, process_seconds=seconds,
                 chunk_cases=len(cases)) for row in rows]


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    for key in ('reference', 'binaries', 'kernel', 'monitor', 'rootfs', 'output'):
        parser.add_argument('--' + key, type=Path, required=True)
    parser.add_argument('--backend', choices=['hvf', 'kvm', 'whpx'], required=True)
    parser.add_argument('--suite', action='append')
    parser.add_argument('--isolated-ethernet', action='store_true',
                        help='Attach a local Ethernet segment without external connectivity')
    parser.add_argument('--console-pty', action='store_true',
                        help='Attach the board console and use the Session PTY for host_pty')
    parser.add_argument('--test-on-gvisor', action='store_true',
                        help='Run a separate diagnostic in the upstream userspace-kernel ABI mode')
    parser.add_argument('--exec-file', action='append', default=[], metavar='/GUEST=HOST')
    parser.add_argument('--suite-timeout', action='append', default=[], metavar='SUITE=SECONDS')
    parser.add_argument('--chunk-size', type=int, default=1)
    parser.add_argument('--timeout', type=int, default=30, help='base wall seconds per case')
    parser.add_argument('--memory-mib', type=int, required=True)
    args = parser.parse_args()
    if min(args.chunk_size, args.timeout, args.memory_mib) < 1:
        parser.error('provide positive chunk size, timeout and memory')
    if args.backend == 'kvm' and (args.isolated_ethernet or args.console_pty):
        parser.error('KVM uses different board endpoints')
    reference = json.loads(args.reference.read_text())
    # The native harness sets both limits to 2**20. Apply the same soft
    # limit inside the test process, without changing the system default.
    try:
        nofile = reference_nofile(reference)
    except ValueError as error:
        parser.error(str(error))
    pinned = json.loads((HERE / 'upstream.json').read_text())['gvisor']
    if reference.get('upstream', pinned).get('revision') != pinned['revision']:
        parser.error('reference uses a different upstream revision')
    with args.kernel.open('rb') as stream:
        machine = stream.read(20)[18:]
    suites = select(reference, args.suite, args.binaries, machine)
    args.suite_timeouts = {}
    for entry in args.suite_timeout:
        name, _, value = entry.partition('=')
        if (name not in {s['name'] for s in suites} or name in args.suite_timeouts or
                not value.isdecimal() or int(value) < 1):
            parser.error('provide one positive timeout per selected suite')
        args.suite_timeouts[name] = int(value)
    root, extra = add_executables(filesystem(args.rootfs), args.exec_file)
    helpers = sorted(p for p in (args.binaries / 'runfiles').rglob('*') if p.is_file())
    if any(s['name'] in PEER_SUITES for s in suites):
        helpers.append(args.binaries / 'peer-fixture')
    hashes = {}
    for helper in helpers:
        name = helper.relative_to(args.binaries).as_posix()
        data = helper.read_bytes()
        hashes[name] = hashlib.sha256(data).hexdigest()
        root += record(name, data)
    expected = reference.get('runfiles_sha256')
    if expected is not None and expected != {n: h for n, h in hashes.items() if n.startswith('runfiles/')}:
        parser.error('reference runfiles do not match')
    sample = pack(args.kernel, b'', args.memory_mib << 20)
    cpus, = struct.unpack_from('<Q', sample, 0x100000 + 128)
    del sample
    logs = args.output / 'logs'
    logs.mkdir(parents=True, exist_ok=False)
    save(args.output / 'plan.json', dict(
        nofile_soft=nofile, platform='resident', backend=args.backend, suites=suites, cpus=cpus,
        upstream=reference.get('upstream'), reference_sha256=digest(args.reference),
        runtime_sha256=digest(args.kernel), runner_sha256=digest(args.monitor),
        harness_sha256=digest(Path(__file__)),
        rootfs_sha256=digest(args.rootfs), helper_sha256=hashes, extra_files_sha256=extra,
        suite_timeouts=args.suite_timeouts, upstream_wait_timeouts=UPSTREAM_WAIT_TIMEOUTS,
        memory_mib=args.memory_mib, timeout=args.timeout, chunk_size=args.chunk_size,
        test_on_gvisor=args.test_on_gvisor, process_context='pid2', fresh_vm=True,
        isolated_ethernet=args.isolated_ethernet, console_pty=args.console_pty,
        fixture_limits=['no external uplink'] + ([] if args.console_pty else ['no board PTY'])))
    rows = []
    with tempfile.TemporaryDirectory() as tmp:
        ram = Path(tmp) / 'session.ram'
        for suite in suites:
            name = suite['name']
            filename = name + '_test'
            data = (args.binaries / filename).read_bytes()
            if hashlib.sha256(data).hexdigest() != suite['sha256']:
                raise ValueError('ELF changed after preflight')
            files = root + record(filename, data)
            for cases in groups(name, suite['cases'], args.chunk_size):
                stem = logs / f'chunk-{len(rows):06d}'
                if name == 'host_pty' and not args.console_pty:
                    group = [dict(suite=name, case=c, status='fixture_failed',
                                  messages=['no host PTY'], code=None, seconds=0) for c in cases]
                else:
                    argv = command(name, cases, nofile, test_on_gvisor=args.test_on_gvisor)
                    image = launch(files, argv, ['PATH=/bin:/usr/bin', 'HOME=/'], b'')
                    group = run_group(args, ram, stem, image, name, cases)
                rows.extend(group)
                print(name, len(rows), dict(Counter(r['status'] for r in group)), flush=True)
                save(args.output / 'results.json', rows)
    counts = Counter(r['status'] for r in rows)
    save(args.output / 'summary.json', dict(counts=counts, total=len(rows)))
    return int(set(counts) != {'passed'})


if __name__ == '__main__':
    sys.exit(main())
