#!/usr/bin/env python3
# SPDX-License-Identifier: GPL-3.0-or-later
"""Run a hash-checked gVisor plan in fresh resident Session VMs."""
import argparse
from collections import Counter
import hashlib
import json
from pathlib import Path
import re
import struct
import subprocess
import sys
import tempfile
import time

from run import (PEER_SUITES, SINGLE_CASE_SUITES, TRACEE_WAIT, digest, guest_binary,
                 guest_wrapper, save, suite_flags)
from chunks import xml_rows

HERE = Path(__file__).resolve().parent
sys.path.insert(0, str(HERE.parent / 'abi/guest'))
from arm_session import filesystem, launch, pack, sized
from arm_session_check import capture


def record(name, data):
    return sized(('opt/gvisor/' + name).encode()) + struct.pack('<QQQqQ', 0o755, 0, 0, 0, 1) + sized(data)


def command(suite, cases, nofile):
    # Export actual GTest XML after the child has closed the file. Keep the
    # child's status and output separate, including binary stdout and stderr.
    work = '/tmp/gvisor'
    xml = work + '/result.xml'
    wrapper = f'ulimit -Sn {nofile}; rc=0; ' + guest_wrapper(suite, pid2=True, mount_fusectl=True)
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


def run_group(args, ram, stem, image, name, cases):
    ram.write_bytes(pack(args.kernel, image, args.memory_mib << 20))
    started = time.monotonic()
    code = None
    rows = None
    try:
        result = subprocess.run([args.monitor.resolve(), ram, '--capture'],
                                capture_output=True, timeout=args.timeout)
        stem.with_suffix('.monitor-stderr').write_bytes(result.stderr)
        if result.returncode:
            stem.with_suffix('.monitor').write_bytes(result.stdout)
            status = 'crashed'
        else:
            header, code, out, err = capture(result.stdout)
            out, xml = split_xml(out)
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
    return [dict(row, suite=name, code=code, log_stem=stem.name, process_seconds=seconds,
                 chunk_cases=len(cases)) for row in rows]


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    for key in ('reference', 'binaries', 'kernel', 'monitor', 'rootfs', 'output'):
        parser.add_argument('--' + key, type=Path, required=True)
    parser.add_argument('--backend', choices=['hvf', 'kvm', 'whpx'], required=True)
    parser.add_argument('--suite', action='append')
    parser.add_argument('--chunk-size', type=int, default=1)
    parser.add_argument('--timeout', type=int, default=30, help='wall seconds per VM')
    parser.add_argument('--memory-mib', type=int, required=True)
    args = parser.parse_args()
    if min(args.chunk_size, args.timeout, args.memory_mib) < 1:
        parser.error('provide positive chunk size, timeout and memory')
    reference = json.loads(args.reference.read_text())
    # The native harness sets both limits to 2**20. Apply the same soft
    # limit inside the test process, without changing the system default.
    nofile = reference.get('nofile', [1 << 20])[0]
    if type(nofile) is not int or nofile <= 0:
        parser.error('invalid reference RLIMIT_NOFILE')
    pinned = json.loads((HERE / 'upstream.json').read_text())['gvisor']
    if reference.get('upstream', pinned).get('revision') != pinned['revision']:
        parser.error('reference uses a different upstream revision')
    with args.kernel.open('rb') as stream:
        machine = stream.read(20)[18:]
    suites = select(reference, args.suite, args.binaries, machine)
    root = filesystem(args.rootfs)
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
        rootfs_sha256=digest(args.rootfs), helper_sha256=hashes,
        memory_mib=args.memory_mib, timeout=args.timeout, chunk_size=args.chunk_size,
        test_on_gvisor=False, process_context='pid2', fresh_vm=True,
        fixture_limits=['no host PTY or external networking fixture']))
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
                if name == 'host_pty':
                    group = [dict(suite=name, case=c, status='fixture_failed',
                                  messages=['no host PTY'], code=None, seconds=0) for c in cases]
                else:
                    image = launch(files, command(name, cases, nofile), ['PATH=/bin:/usr/bin', 'HOME=/'], b'')
                    group = run_group(args, ram, stem, image, name, cases)
                rows.extend(group)
                print(name, len(rows), dict(Counter(r['status'] for r in group)), flush=True)
                save(args.output / 'results.json', rows)
    counts = Counter(r['status'] for r in rows)
    save(args.output / 'summary.json', dict(counts=counts, total=len(rows)))
    return int(set(counts) != {'passed'})


if __name__ == '__main__':
    sys.exit(main())
